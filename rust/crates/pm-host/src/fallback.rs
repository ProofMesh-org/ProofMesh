//! Transparent HTTP proxy to the Python Host during phased Rust migration.
use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderMap, HeaderName, Request, Response, StatusCode},
};
use reqwest::redirect::Policy;
use std::{collections::HashSet, sync::Arc, time::Duration};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Proxy that forwards requests to the Python Host without following redirects.
#[derive(Clone)]
pub struct PythonFallback {
    client: reqwest::Client,
    upstream: reqwest::Url,
}

impl PythonFallback {
    pub fn new(upstream: &str) -> Result<Self, String> {
        let upstream = reqwest::Url::parse(upstream)
            .map_err(|_| "PROOFMESH_PYTHON_UPSTREAM must be an absolute HTTP(S) URL".to_owned())?;
        if !matches!(upstream.scheme(), "http" | "https")
            || upstream.host().is_none()
            || !upstream.username().is_empty()
            || upstream.password().is_some()
            || upstream.query().is_some()
            || upstream.fragment().is_some()
        {
            return Err("PROOFMESH_PYTHON_UPSTREAM must be an absolute HTTP(S) URL without credentials, query, or fragment".into());
        }
        if !is_loopback_host(upstream.host_str().unwrap_or_default()) {
            return Err("PROOFMESH_PYTHON_UPSTREAM must point at a loopback Host address".into());
        }
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "failed to initialize Python Host proxy".to_owned())?;
        Ok(Self { client, upstream })
    }

    async fn forward(&self, request: Request<Body>) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let body = match to_bytes(body, MAX_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(_) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"),
        };
        let base = self.upstream.as_str().trim_end_matches('/');
        let prefix = self.upstream.path().trim_end_matches('/');
        let incoming_path = parts
            .uri
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let suffix = if prefix.is_empty() {
            incoming_path.to_owned()
        } else {
            let (path, query) = incoming_path
                .split_once('?')
                .map_or((incoming_path, None), |(p, q)| (p, Some(q)));
            format!(
                "{}{}{}",
                prefix,
                path,
                query.map_or(String::new(), |q| format!("?{q}"))
            )
        };
        let origin_len = base.len().saturating_sub(prefix.len());
        let url = match reqwest::Url::parse(&format!("{}{}", &base[..origin_len], suffix)) {
            Ok(url) => url,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_request_target"),
        };
        let (expected_path, expected_query) = suffix
            .split_once('?')
            .map_or((suffix.as_str(), None), |(path, query)| (path, Some(query)));
        if url.path() != expected_path
            || url.query() != expected_query
            || url.scheme() != self.upstream.scheme()
            || url.host_str() != self.upstream.host_str()
            || url.port_or_known_default() != self.upstream.port_or_known_default()
        {
            return json_error(StatusCode::BAD_REQUEST, "invalid_request_target");
        }

        let mut builder = self.client.request(parts.method, url);
        let request_connection_tokens = connection_tokens(&parts.headers);
        for (name, value) in &parts.headers {
            if !is_hop_by_hop(name, &request_connection_tokens) && !is_request_body_header(name) {
                builder = builder.header(name, value);
            }
        }
        let response = match builder.body(body).send().await {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return json_error(StatusCode::SERVICE_UNAVAILABLE, "upstream_timeout");
            }
            Err(_) => return json_error(StatusCode::BAD_GATEWAY, "upstream_unavailable"),
        };

        let status = response.status();
        let upstream_headers = response.headers().clone();
        let mut result = Response::builder().status(status);
        if let Some(headers) = result.headers_mut() {
            let response_connection_tokens = connection_tokens(&upstream_headers);
            for (name, value) in &upstream_headers {
                if !is_hop_by_hop(name, &response_connection_tokens)
                    && !is_response_length_header(name)
                {
                    headers.append(name.clone(), value.clone());
                }
            }
        }
        result
            .body(Body::from_stream(response.bytes_stream()))
            .unwrap_or_else(|_| json_error(StatusCode::BAD_GATEWAY, "upstream_unavailable"))
    }
}

#[async_trait::async_trait]
impl pm_router::Fallback for PythonFallback {
    async fn call(&self, request: Request<Body>) -> Response<Body> {
        self.forward(request).await
    }
}

fn json_error(status: StatusCode, code: &'static str) -> Response<Body> {
    let body = serde_json::json!({"error": code}).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("fixed error response is valid")
}

fn connection_tokens(headers: &HeaderMap) -> HashSet<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect()
}

fn is_hop_by_hop(name: &HeaderName, connection_tokens: &HashSet<HeaderName>) -> bool {
    connection_tokens.contains(name)
        || matches!(
            name.as_str(),
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "proxy-connection"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        )
}

/// Request framing headers are recomputed by the proxy from the buffered body.
fn is_request_body_header(name: &HeaderName) -> bool {
    matches!(name.as_str(), "host" | "content-length" | "expect")
}

/// The proxy streams the upstream response, so the upstream's length is not authoritative.
fn is_response_length_header(name: &HeaderName) -> bool {
    matches!(name.as_str(), "content-length")
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Return `None` for an explicitly disabled Python upstream; otherwise use the configured URL.
pub fn configured_fallback(
    value: Option<&str>,
) -> Result<Option<Arc<dyn pm_router::Fallback>>, String> {
    let upstream = value.unwrap_or("http://127.0.0.1:8765").trim();
    if upstream.is_empty()
        || upstream.eq_ignore_ascii_case("none")
        || upstream.eq_ignore_ascii_case("off")
    {
        return Ok(None);
    }
    Ok(Some(Arc::new(PythonFallback::new(upstream)?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderValue, routing::any, Router};
    use http_body_util::BodyExt;
    use pm_router::Fallback;
    use serde_json::Value;
    use tokio::net::TcpListener;

    async fn upstream(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn forwards_method_query_body_and_allowed_headers_and_preserves_response_headers() {
        let app = Router::new().route(
            "/mcp",
            any(|request: Request<Body>| async move {
                assert_eq!(request.method(), "POST");
                assert_eq!(
                    request.uri().path_and_query().unwrap().as_str(),
                    "/mcp?mode=live"
                );
                let headers = request.headers().clone();
                let bytes = to_bytes(request.into_body(), MAX_BODY_BYTES).await.unwrap();
                assert_eq!(headers[header::AUTHORIZATION], "Bearer test-token");
                assert_eq!(headers[header::CONTENT_TYPE], "application/json");
                assert_eq!(headers[header::COOKIE], "sid=abc");
                assert!(!headers.contains_key("connection"));
                assert!(!headers.contains_key("x-internal-hop"));
                assert_eq!(headers["if-none-match"], "\"v1\"");
                assert_eq!(headers["x-forwarded-for"], "192.0.2.4");
                assert_eq!(bytes.as_ref(), b"payload");
                let mut response = Response::builder()
                    .status(StatusCode::CREATED)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ETAG, "\"response\"")
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::LOCATION, "/next")
                    .header(header::CONNECTION, "x-response-hop")
                    .header("x-response-hop", "internal")
                    .body(Body::from("ok"))
                    .unwrap();
                response
                    .headers_mut()
                    .append(header::SET_COOKIE, HeaderValue::from_static("a=1; Path=/"));
                response
                    .headers_mut()
                    .append(header::SET_COOKIE, HeaderValue::from_static("b=2; Path=/"));
                response
            }),
        );
        let base = upstream(app).await;
        let proxy = PythonFallback::new(&base).unwrap();
        let response = proxy
            .call(
                Request::builder()
                    .method("POST")
                    .uri("/mcp?mode=live")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, "sid=abc")
                    .header(header::CONNECTION, "x-internal-hop")
                    .header("x-internal-hop", "internal")
                    .header("if-none-match", "\"v1\"")
                    .header("x-forwarded-for", "192.0.2.4")
                    .body(Body::from("payload"))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()[header::LOCATION], "/next");
        assert_eq!(response.headers()[header::ETAG], "\"response\"");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert!(!response.headers().contains_key(header::CONNECTION));
        assert!(!response.headers().contains_key("x-response-hop"));
        assert_eq!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count(),
            2
        );
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "ok"
        );
    }

    #[tokio::test]
    async fn redirect_is_returned_without_following() {
        let app = Router::new().route(
            "/from",
            any(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/to")
                    .body(Body::empty())
                    .unwrap()
            }),
        );
        let base = upstream(app).await;
        let proxy = PythonFallback::new(&base).unwrap();
        let response = proxy
            .call(Request::builder().uri("/from").body(Body::empty()).unwrap())
            .await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/to");
    }

    #[tokio::test]
    async fn encoded_dot_segments_are_forwarded_exactly_or_rejected_without_rerouting() {
        let app = Router::new().fallback(any(|request: Request<Body>| async move {
            request.uri().path_and_query().unwrap().as_str().to_owned()
        }));
        let base = upstream(app).await;
        let proxy = PythonFallback::new(&base).unwrap();
        let raw_target = "/a/%2e%2e/mcp?x=a%2fb+z";
        let response = proxy
            .call(
                Request::builder()
                    .method("POST")
                    .uri(raw_target)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        if response.status() == StatusCode::BAD_REQUEST {
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["error"],
                "invalid_request_target"
            );
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), raw_target.as_bytes());
        }
    }

    #[test]
    fn upstream_rejects_credentials_query_fragment_and_non_loopback_hosts() {
        for url in [
            "http://user:pass@127.0.0.1:8765",
            "http://127.0.0.1:8765/?mode=live",
            "http://127.0.0.1:8765/#section",
            "http://example.com:8765",
            "https://10.0.0.1:8765",
        ] {
            assert!(PythonFallback::new(url).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn strips_client_framing_headers_and_streams_full_upstream_body() {
        let app = Router::new().route(
            "/mcp",
            any(|request: Request<Body>| async move {
                let headers = request.headers().clone();
                assert!(!headers.contains_key("expect"));
                let host = headers["host"].to_str().unwrap();
                assert!(host.starts_with("127.0.0.1:"), "unexpected host {host}");
                let bytes = to_bytes(request.into_body(), MAX_BODY_BYTES).await.unwrap();
                assert_eq!(bytes.as_ref(), b"payload");
                let body = vec![b'x'; 200_000];
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(body))
                    .unwrap()
            }),
        );
        let base = upstream(app).await;
        let proxy = PythonFallback::new(&base).unwrap();
        let response = proxy
            .call(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "evil.example:9999")
                    .header(header::CONTENT_LENGTH, "7")
                    .header(header::EXPECT, "100-continue")
                    .body(Body::from("payload"))
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len(), 200_000);
    }

    #[tokio::test]
    async fn preserves_configured_upstream_path_prefix() {
        let app = Router::new().route("/prefix/mcp", any(|| async { StatusCode::NO_CONTENT }));
        let base = format!("{}/prefix", upstream(app).await);
        let proxy = PythonFallback::new(&base).unwrap();
        let response = proxy
            .call(
                Request::builder()
                    .uri("/mcp?x=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    fn disabled_upstream_has_no_proxy_client() {
        assert!(configured_fallback(Some("off")).unwrap().is_none());
        assert!(configured_fallback(Some("none")).unwrap().is_none());
        assert!(configured_fallback(None).unwrap().is_some());
    }

    #[tokio::test]
    async fn unreachable_upstream_returns_sanitized_json() {
        let proxy = PythonFallback::new("http://127.0.0.1:1").unwrap();
        let response = proxy
            .call(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await;
        assert!(matches!(
            response.status(),
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE
        ));
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(body["error"].as_str().unwrap().starts_with("upstream_"));
    }
}
