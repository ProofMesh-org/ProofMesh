//! Authentication, conditional-request and query-parameter extraction helpers.
//!
//! The router only parses credentials; validating them is the service layer's job.

use axum::http::{header, uri::Uri, HeaderMap};

use crate::error::ApiError;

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

/// Reads the `If-None-Match` conditional-request validator.
pub fn if_none_match(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::IF_NONE_MATCH)?.to_str().ok()
}

/// Rejects query strings on endpoints that accept no parameters.
pub fn reject_query(uri: &Uri) -> Result<(), ApiError> {
    match uri.query() {
        None | Some("") => Ok(()),
        Some(_) => Err(ApiError::bad_request("unexpected_query_parameter")),
    }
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
    let target = etag.trim_start_matches("W/");
    raw.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate == etag || candidate.trim_start_matches("W/") == target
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
            HeaderValue::from_static("theme=dark; __Host-proofmesh=session-value; lang=zh"),
        );
        assert_eq!(
            cookie_value(&headers, "__Host-proofmesh"),
            Some("session-value")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn query_parameters_are_rejected_only_when_present() {
        assert!(reject_query(&"/api/runtime".parse().unwrap()).is_ok());
        assert!(reject_query(&"/api/runtime?".parse().unwrap()).is_ok());
        let error = reject_query(&"/api/runtime?verbose=1".parse().unwrap()).unwrap_err();
        assert_eq!(error.status(), axum::http::StatusCode::BAD_REQUEST);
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
}
