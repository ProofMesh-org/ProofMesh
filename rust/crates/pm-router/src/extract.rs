//! Authentication, conditional-request and query-parameter extraction helpers.
//!
//! The router only parses credentials; validating them is the service layer's job.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{header, uri::Uri, HeaderMap};
use pm_service::auth::Credentials;

use crate::error::ApiError;

/// GitHub web-session cookie name, mirroring `proofmesh/github_auth.py`.
pub const SESSION_COOKIE: &str = "__Host-proofmesh_session";

/// Extracts a `Authorization: Bearer <token>` credential.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// Reads a named cookie from any `Cookie` header.
pub fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((key, value)) = part.trim().split_once('=') {
                if key.trim() == name {
                    return Some(value.trim());
                }
            }
        }
    }
    None
}

/// Reads the GitHub web session cookie, which the Python Host also accepts as a bearer.
pub fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    let value = cookie_value(headers, SESSION_COOKIE)?;
    valid_session_cookie(value).then_some(value)
}

pub(crate) fn valid_session_cookie(value: &str) -> bool {
    value.strip_prefix("pm_web_").is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

/// Resolves the request credential exactly like the Python Host: an
/// `Authorization` header suppresses the cookie fallback, then the web session
/// cookie.
pub fn credentials(headers: &HeaderMap) -> Credentials<'_> {
    if headers.contains_key(header::AUTHORIZATION) {
        // Python ignores the session cookie whenever Authorization is present,
        // even when its scheme is not Bearer.
        return match bearer_token(headers) {
            Some(token) => Credentials::Bearer(token),
            None => Credentials::Anonymous,
        };
    }
    match session_cookie(headers) {
        Some(cookie) => Credentials::Bearer(cookie),
        None => Credentials::Anonymous,
    }
}

/// Current Unix time in seconds, matching the Python Host's `time.time()`.
pub fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
}

/// Decodes the query string into ordered key/value pairs.
///
/// Values are percent-decoded; a malformed escape answers `400` instead of
/// being silently dropped.
pub fn parse_pairs(uri: &Uri) -> Result<Vec<(String, String)>, ApiError> {
    let mut pairs = Vec::new();
    let Some(query) = uri.query() else {
        return Ok(pairs);
    };
    for part in query.split('&').filter(|part| !part.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let key =
            percent_decode(key).ok_or_else(|| ApiError::bad_request("invalid_query_parameter"))?;
        let value = percent_decode(value)
            .ok_or_else(|| ApiError::bad_request("invalid_query_parameter"))?;
        pairs.push((key, value));
    }
    Ok(pairs)
}

/// Returns the last value for `key`, mirroring Python's `query.get(key, ["x"])[-1]`.
pub fn query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// Returns the first value for `key`. Python reads `model_id` with `[0]` and
/// passes an empty value through, so the service rejects it with `400`.
pub fn query_value_first<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = bytes.get(index + 1..index + 3)?;
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                let text = std::str::from_utf8(hex).ok()?;
                out.push(u8::from_str_radix(text, 16).ok()?);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Reads the `If-None-Match` conditional-request validator.
pub fn if_none_match(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::IF_NONE_MATCH)?.to_str().ok()
}

/// Matches every `If-None-Match` header value against the resource `ETag`.
pub fn etag_matches_headers(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|raw| etag_matches(Some(raw), etag))
}

/// Builds a deterministic weak `ETag` over the serialized payload.
///
/// Uses FNV-1a rather than `DefaultHasher`, whose algorithm may change between
/// Rust releases; ETags must stay stable across restarts and upgrades.
pub fn weak_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("W/\"{hash:016x}\"")
}

/// Matches an `If-None-Match` header against the resource `ETag`.
///
/// Handles the `*` wildcard, comma-separated lists and weak/strong prefixes.
pub fn etag_matches(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(raw) = if_none_match else {
        return false;
    };
    let target = etag.strip_prefix("W/").unwrap_or(etag);
    raw.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*"
            || candidate == etag
            || candidate.strip_prefix("W/").unwrap_or(candidate) == target
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn bearer_tokens_are_parsed_case_insensitively() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer abc123"),
        );
        assert_eq!(bearer_token(&headers), Some("abc123"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic abc123"),
        );
        assert_eq!(bearer_token(&headers), None);

        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer   "));
        assert_eq!(bearer_token(&headers), None);
    }

    #[test]
    fn cookies_are_found_between_other_pairs() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; __Host-proofmesh_session=session-value; lang=zh"),
        );
        assert_eq!(
            cookie_value(&headers, "__Host-proofmesh_session"),
            Some("session-value")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn session_cookies_require_the_python_shaped_value() {
        let mut headers = HeaderMap::new();
        let secret = format!("pm_web_{}", "a".repeat(43));
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("__Host-proofmesh_session={secret}")).expect("cookie"),
        );
        assert_eq!(session_cookie(&headers), Some(secret.as_str()));
        assert!(matches!(credentials(&headers), Credentials::Bearer(_)));

        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-proofmesh_session=pm_web_short"),
        );
        assert_eq!(session_cookie(&headers), None);

        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-proofmesh_session=pm_web_bad value"),
        );
        assert_eq!(session_cookie(&headers), None);
    }

    #[test]
    fn an_authorization_header_wins_over_the_session_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer header-token"),
        );
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-proofmesh_session=pm_web_cookie"),
        );
        assert!(matches!(
            credentials(&headers),
            Credentials::Bearer("header-token")
        ));

        assert!(matches!(
            credentials(&HeaderMap::new()),
            Credentials::Anonymous
        ));
    }

    #[test]
    fn query_strings_are_decoded_and_malformed_escapes_are_rejected() {
        let uri: Uri = "/api/tasks?ready_only=true&model_id=a%2Bb+c"
            .parse()
            .expect("uri");
        let pairs = parse_pairs(&uri).expect("pairs");
        assert_eq!(
            pairs,
            vec![
                ("ready_only".to_string(), "true".to_string()),
                ("model_id".to_string(), "a+b c".to_string()),
            ]
        );
        assert_eq!(query_value(&pairs, "ready_only"), Some("true"));
        assert_eq!(query_value(&pairs, "missing"), None);

        let broken: Uri = "/api/tasks?x=%zz".parse().expect("uri");
        assert!(parse_pairs(&broken).is_err());

        let none: Uri = "/api/tasks".parse().expect("uri");
        assert!(parse_pairs(&none).expect("pairs").is_empty());
    }

    #[test]
    fn the_last_query_value_wins_like_python() {
        let uri: Uri = "/api/cluster/live?public=0&public=1".parse().expect("uri");
        let pairs = parse_pairs(&uri).expect("pairs");
        assert_eq!(query_value(&pairs, "public"), Some("1"));
    }

    #[test]
    fn weak_etags_are_deterministic_and_stable() {
        let first = weak_etag(b"payload");
        assert_eq!(first, weak_etag(b"payload"));
        assert_ne!(first, weak_etag(b"other"));
        assert!(first.starts_with("W/\""));
        // Hard-coded vector: guards against switching to an unstable hasher.
        assert_eq!(weak_etag(b"payload"), "W/\"cfb8a9d063b5e9e5\"");
    }

    #[test]
    fn etag_matching_handles_lists_and_weak_prefixes() {
        let etag = weak_etag(b"payload");
        assert!(etag_matches(Some(&etag), &etag));
        assert!(etag_matches(Some("*"), &etag));
        assert!(etag_matches(Some(&format!("W/\"nope\", {etag}")), &etag));
        assert!(!etag_matches(Some("W/\"nope\""), &etag));
        assert!(!etag_matches(None, &etag));
    }

    #[test]
    fn strong_validators_match_the_weak_etag() {
        let etag = weak_etag(b"payload");
        let strong = etag.trim_start_matches("W/").to_string();
        assert!(etag_matches(Some(&strong), &etag));
        assert!(etag_matches(Some(&format!("{strong}, W/\"nope\"")), &etag));
    }

    #[test]
    fn now_seconds_matches_the_unix_epoch() {
        let now = now_seconds();
        assert!(now > 1_700_000_000.0, "unexpected clock: {now}");
    }

    #[test]
    fn percent_decode_rejects_signed_hex_escapes() {
        assert_eq!(percent_decode("%20"), Some(" ".to_string()));
        assert_eq!(percent_decode("%+1"), None);
        assert_eq!(percent_decode("%-1"), None);
    }
}
