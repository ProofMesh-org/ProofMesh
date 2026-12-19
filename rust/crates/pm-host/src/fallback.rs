//! Transparent upstream proxy to the Python Host.
//!
//! `pm-host` is the only crate allowed to depend on an HTTP client; `pm-router`
//! only sees the [`FallbackHandler`] boundary.
//!
//! Requests and responses keep their method, query string, status code and
//! body; hop-by-hop headers are dropped and redirects are not followed so 3xx
//! semantics survive the extra hop.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_router::{ApiError, FallbackHandler};

/// Largest request body forwarded, aligned with `deploy/Caddyfile.example`.
pub const MAX_REQUEST_BODY: usize = 16 * 1024 * 1024;

const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Upstream Python Host the router forwards un-migrated routes to.
#[derive(Debug, Clone)]
pub struct Upstream {
    base: reqwest::Url,
    client: reqwest::Client,
}

impl Upstream {
    /// Parses an upstream base URL and builds the forwarding client.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let base = Self::validate(raw)?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // No client-wide deadline: the router middleware owns the single
            // request deadline, and streaming responses must not be truncated.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("failed to build upstream client: {error}"))?;
        Ok(Self { base, client })
    }

    /// Validates an upstream base URL without building a client.
    ///
    /// The returned URL always ends with `/` so relative paths append to the
    /// configured prefix instead of replacing its last segment.
    pub fn validate(raw: &str) -> Result<reqwest::Url, String> {
        let mut base =
            reqwest::Url::parse(raw).map_err(|error| format!("invalid upstream URL: {error}"))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err("upstream URL must use http or https".into());
        }
        if base.host_str().is_none() {
            return Err("upstream URL must include a host".into());
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err("upstream URL must not embed credentials".into());
        }
        if base.query().is_some() || base.fragment().is_some() {
            return Err("upstream URL must not include a query or fragment".into());
        }
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        Ok(base)
    }

    /// Resolves an incoming path/query onto the upstream base URL.
    ///
    /// The path is appended to the configured prefix instead of resolved with
    /// `Url::join`: an absolute or protocol-relative request target would
    /// replace the upstream origin and leak member credentials. Encoded
    /// `%2e%2e`, `..?x=1` and backslash escapes are rejected, and the resolved
    /// URL must stay on the configured origin and prefix.
    pub fn target(&self, path_and_query: &str) -> Result<reqwest::Url, String> {
        let (raw_path, query) = match path_and_query.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path_and_query, None),
        };
        if !raw_path.starts_with('/') {
            return Err("upstream path must be absolute".into());
        }
        // `//host/path` is a protocol-relative reference: an upstream is free to
        // read the first segment as an authority. Reject it instead of silently
        // collapsing the doubled slash.
        if raw_path.starts_with("//") {
            return Err("upstream path must not start with '//'".into());
        }
        let decoded = percent_decode_path(raw_path);
        if decoded.contains('\\') {
            return Err("upstream path must not contain backslashes".into());
        }
        if decoded
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
        {
            return Err("upstream path must not contain '.' or '..' segments".into());
        }
        let origin = self.base.origin().ascii_serialization();
        let base_path = self.base.path().trim_end_matches('/');
        let trimmed = raw_path.trim_start_matches('/');
        let mut raw_target = format!("{origin}{base_path}/{trimmed}");
        if let Some(query) = query {
            raw_target.push('?');
            raw_target.push_str(query);
        }
        let target = reqwest::Url::parse(&raw_target)
            .map_err(|error| format!("invalid upstream path {path_and_query:?}: {error}"))?;
        if target.scheme() != self.base.scheme()
            || target.host_str() != self.base.host_str()
            || target.port_or_known_default() != self.base.port_or_known_default()
            || !target.path().starts_with(self.base.path())
        {
            return Err("upstream path escaped the configured prefix".into());
        }
        Ok(target)
    }
}

/// Decodes `%XX` escapes so segment checks see the real path.
fn percent_decode_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let pair = &bytes[index + 1..index + 3];
            let hex = pair
                .iter()
                .all(u8::is_ascii_hexdigit)
                .then(|| std::str::from_utf8(pair).ok())
                .flatten();
            if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// [`FallbackHandler`] implementation backed by the Python Host.
pub struct ProxyFallback {
    upstream: Upstream,
}

impl ProxyFallback {
    pub fn new(upstream: Upstream) -> Self {
        Self { upstream }
    }
}

#[async_trait]
impl FallbackHandler for ProxyFallback {
    async fn forward(&self, request: Request) -> Response {
        forward(&self.upstream, request).await
    }
}

async fn forward(upstream: &Upstream, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let target = match upstream.target(path_and_query) {
        Ok(url) => url,
        Err(error) => {
            return ApiError::bad_request("upstream_target_invalid")
                .with_message(error)
                .into_response()
        }
    };

    let bytes = match to_bytes(body, MAX_REQUEST_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::payload_too_large("request_body_too_large").into_response(),
    };

    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(method) => method,
        Err(_) => return ApiError::bad_request("invalid_method").into_response(),
    };

    let request_drop = connection_drop_list(&parts.headers);
    let mut headers = HeaderMap::new();
    for (name, value) in parts.headers.iter() {
        if forwardable_request_header_except(name, &request_drop) {
            headers.append(name.clone(), value.clone());
        }
    }

    let mut builder = upstream.client.request(method, target).headers(headers);
    let has_body_method = parts.method == Method::POST
        || parts.method == Method::PUT
        || parts.method == Method::PATCH;
    if !bytes.is_empty() || has_body_method {
        builder = builder.body(bytes.to_vec());
    }

    let response = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            // Do not echo the upstream URL/port back to callers.
            tracing::warn!(%error, "fallback upstream request failed");
            return ApiError::bad_gateway("upstream_unreachable").into_response();
        }
    };

    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let response_drop = connection_drop_list(response.headers());
    let mut out_headers = HeaderMap::new();
    for (name, value) in response.headers().iter() {
        if forwardable_response_header_except(name, &response_drop) {
            out_headers.append(name.clone(), value.clone());
        }
    }

    // Stream the body instead of buffering: `/mcp` and other long responses
    // must pass through without an arbitrary size cap or a truncated stream.
    let mut forwarded = Response::new(Body::from_stream(response.bytes_stream()));
    *forwarded.status_mut() = status;
    *forwarded.headers_mut() = out_headers;
    forwarded
}

/// Header names listed by a `Connection` header for this hop (RFC 9110 §7.6.1).
///
/// [`HOP_BY_HOP`] is only the default set; a peer may declare additional
/// per-hop fields that must not survive the extra hop.
fn connection_drop_list(headers: &HeaderMap) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for value in headers.get_all(header::CONNECTION) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for token in text.split(',') {
            let token = token.trim();
            if !token.is_empty() {
                names.insert(token.to_ascii_lowercase());
            }
        }
    }
    names
}

#[cfg(test)]
fn forwardable_request_header(name: &HeaderName) -> bool {
    forwardable_request_header_except(name, &BTreeSet::new())
}

fn forwardable_request_header_except(name: &HeaderName, drop: &BTreeSet<String>) -> bool {
    let name = name.as_str();
    !HOP_BY_HOP.contains(&name)
        && !drop.contains(name)
        && !matches!(name, "host" | "content-length" | "expect")
}

/// `HeaderValue` already rejects CR/LF, so only framing headers need filtering.
#[cfg(test)]
fn forwardable_response_header(name: &HeaderName) -> bool {
    forwardable_response_header_except(name, &BTreeSet::new())
}

fn forwardable_response_header_except(name: &HeaderName, drop: &BTreeSet<String>) -> bool {
    let name = name.as_str();
    !HOP_BY_HOP.contains(&name) && !drop.contains(name) && name != "content-length"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fallback_reports_unreachable_upstreams() {
        // A released port can be reused or yield an intermediary's HTTP 502.
        // Refuse the connection inside reqwest before any socket is opened.
        let client = reqwest::Client::builder()
            .connector_layer(tower::layer::layer_fn(|_| {
                tower::service_fn(|_| async {
                    Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into())
                })
            }))
            .build()
            .unwrap();
        let upstream = Upstream {
            base: Upstream::validate("http://127.0.0.1:8080").unwrap(),
            client,
        };
        let request = Request::builder()
            .uri("/api/tasks")
            .body(Body::empty())
            .unwrap();
        let response = ProxyFallback::new(upstream).forward(request).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_unreachable");
    }

    #[test]
    fn upstream_urls_are_validated() {
        let rejected = [
            "ftp://example.test",
            "http://user:pass@example.test",
            "http://example.test?x=1",
            "http://example.test/#frag",
            "not a url",
            "",
        ];
        for raw in rejected {
            assert!(
                Upstream::validate(raw).is_err(),
                "{raw:?} should be rejected"
            );
        }
        assert!(Upstream::validate("http://127.0.0.1:8080").is_ok());
        assert!(Upstream::validate("https://example.test/base").is_ok());
    }

    #[test]
    fn base_paths_are_normalized_to_a_directory() {
        let base = Upstream::validate("http://127.0.0.1:8080/base").expect("base");
        assert_eq!(base.as_str(), "http://127.0.0.1:8080/base/");
        let root = Upstream::validate("http://127.0.0.1:8080").expect("root");
        assert_eq!(root.as_str(), "http://127.0.0.1:8080/");
    }

    #[test]
    fn targets_keep_the_base_path_and_query() {
        let upstream = Upstream::parse("http://127.0.0.1:8080/base").expect("upstream");
        assert_eq!(
            upstream
                .target("/api/tasks?ready=1")
                .expect("target")
                .as_str(),
            "http://127.0.0.1:8080/base/api/tasks?ready=1"
        );
    }

    #[test]
    fn targets_reject_parent_directory_escapes() {
        let upstream = Upstream::parse("http://127.0.0.1:8080/base").expect("upstream");
        for escaped in [
            "/../admin",
            "/api/../../admin",
            "/..?x=1",
            "/%2e%2e/admin",
            "/.%2e/admin",
            "/api\\..\\..\\admin",
            "http://attacker.example/x",
            "api/tasks",
        ] {
            assert!(
                upstream.target(escaped).is_err(),
                "{escaped:?} must not escape the configured prefix"
            );
        }
        // Protocol-relative references are rejected instead of being folded
        // into a path segment.
        assert!(upstream.target("//attacker.example/x").is_err());
        assert!(upstream.target("/api/tasks").is_ok());
    }

    #[test]
    fn connection_header_adds_per_hop_drop_list() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            axum::http::HeaderValue::from_static("X-Trace, x-internal"),
        );
        let drop = connection_drop_list(&headers);
        assert!(drop.contains("x-trace"));
        assert!(drop.contains("x-internal"));
        let trace = HeaderName::from_static("x-trace");
        assert!(!forwardable_request_header_except(&trace, &drop));
        assert!(!forwardable_response_header_except(&trace, &drop));
        // Credential-bearing headers survive an unrelated drop list.
        let cookie = HeaderName::from_static("cookie");
        assert!(forwardable_request_header_except(&cookie, &drop));
    }

    #[test]
    fn every_hop_by_hop_header_is_dropped() {
        for header in HOP_BY_HOP {
            let name = HeaderName::from_static(header);
            assert!(
                !forwardable_request_header(&name),
                "request header {header} must not be forwarded"
            );
            assert!(
                !forwardable_response_header(&name),
                "response header {header} must not be forwarded"
            );
        }
        for header in ["host", "content-length", "expect"] {
            let name = HeaderName::from_static(header);
            assert!(!forwardable_request_header(&name));
        }
        for header in [
            "authorization",
            "cookie",
            "accept",
            "if-none-match",
            "content-type",
            "x-forwarded-for",
        ] {
            let name = HeaderName::from_static(header);
            assert!(
                forwardable_request_header(&name),
                "{header} should be forwarded"
            );
        }
    }

    #[test]
    fn response_framing_headers_are_dropped_but_cookies_are_kept() {
        let content_length = HeaderName::from_static("content-length");
        assert!(!forwardable_response_header(&content_length));
        let set_cookie = HeaderName::from_static("set-cookie");
        assert!(forwardable_response_header(&set_cookie));
        let etag = HeaderName::from_static("etag");
        assert!(forwardable_response_header(&etag));
        let location = HeaderName::from_static("location");
        assert!(forwardable_response_header(&location));
    }

    #[test]
    fn percent_decode_path_ignores_signed_hex_escapes() {
        assert_eq!(percent_decode_path("/a%2Fb"), "/a/b");
        assert_eq!(percent_decode_path("/a%+1b"), "/a%+1b");
        assert_eq!(percent_decode_path("/a%-1b"), "/a%-1b");
    }
}
