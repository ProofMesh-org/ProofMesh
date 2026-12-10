//! Request credential and query-string extraction.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{header, HeaderMap};
use pm_domain::DomainError;

use crate::ApiError;

pub(crate) fn parse_query(raw: &str) -> Result<Vec<(String, Vec<String>)>, ApiError> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for pair in raw.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(key)?;
        let value = decode(value)?;
        if let Some((_, values)) = out.iter_mut().find(|(existing, _)| existing == &key) {
            values.push(value);
        } else {
            out.push((key, vec![value]));
        }
    }
    Ok(out)
}

fn decode(input: &str) -> Result<String, ApiError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                let (Some(hi), Some(lo)) = (hi, lo) else {
                    return Err(DomainError::BadRequest("invalid query encoding".into()).into());
                };
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'%' => return Err(DomainError::BadRequest("invalid query encoding".into()).into()),
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| DomainError::BadRequest("invalid query encoding".into()).into())
}

pub(crate) fn ensure_only(
    params: &[(String, Vec<String>)],
    allowed: &[&str],
) -> Result<(), ApiError> {
    if params
        .iter()
        .any(|(key, _)| !allowed.contains(&key.as_str()))
    {
        return Err(DomainError::BadRequest("invalid query".into()).into());
    }
    Ok(())
}

pub(crate) fn one<'a>(
    params: &'a [(String, Vec<String>)],
    key: &str,
) -> Result<Option<&'a str>, ApiError> {
    let Some((_, values)) = params.iter().find(|(name, _)| name == key) else {
        return Ok(None);
    };
    if values.len() != 1 {
        return Err(DomainError::BadRequest(format!("{key} must appear once")).into());
    }
    Ok(Some(&values[0]))
}

pub(crate) fn raw_public_zero(raw: &str) -> bool {
    raw.split('&').filter(|s| !s.is_empty()).any(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        decode(key).ok().as_deref() == Some("public") && decode(value).ok().as_deref() == Some("0")
    })
}

pub(crate) fn credentials(headers: &HeaderMap, github_cookie_auth: bool) -> Option<String> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let raw = value.to_str().ok()?.trim();
        let (scheme, token) = raw.split_once(char::is_whitespace)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        let token = token.trim();
        return (!token.is_empty()).then(|| token.to_owned());
    }
    if !github_cookie_auth {
        return None;
    }
    for header in headers.get_all(header::COOKIE) {
        let Ok(cookie) = header.to_str() else {
            continue;
        };
        for item in cookie.split(';') {
            if let Some((name, value)) = item.trim().split_once('=') {
                let value = value.trim();
                if name.trim() == "__Host-proofmesh_session" && valid_web_token(value) {
                    return Some(value.to_owned());
                }
            }
        }
    }
    None
}

fn valid_web_token(value: &str) -> bool {
    value.strip_prefix("pm_web_").is_some_and(|token| {
        token.len() == 43
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
