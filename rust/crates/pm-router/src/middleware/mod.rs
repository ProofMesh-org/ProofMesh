//! Request IDs, structured access logging, timeouts and shared response behavior.

use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::Value;

static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

pub(crate) fn new_request_id() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("pm-{timestamp:032x}-{sequence:016x}")
}

pub(crate) async fn with_timeout<F, T>(
    duration: Duration,
    future: F,
) -> Result<T, tokio::time::error::Elapsed>
where
    F: Future<Output = T>,
{
    tokio::time::timeout(duration, future).await
}

pub(crate) fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

pub(crate) fn snapshot_response(body: Value, etag: String, headers: &HeaderMap) -> Response {
    let mut response = if matches_etag(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        json_response(StatusCode::OK, body)
    };
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
}

fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    let opaque = etag.strip_prefix("W/").unwrap_or(etag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .any(|header| {
            header.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == opaque
            })
        })
}

pub(crate) fn attach_request_id(headers: &mut HeaderMap, request_id: &str) {
    // This value is generated locally from a timestamp and monotonic sequence.
    headers.insert(
        REQUEST_ID_HEADER.clone(),
        HeaderValue::from_str(request_id).expect("generated request id is a valid header value"),
    );
}

pub(crate) fn secure_headers(headers: &mut HeaderMap, request_id: &str) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    append_vary(headers, "Authorization, Cookie");
    attach_request_id(headers, request_id);
}

fn append_vary(headers: &mut HeaderMap, value: &'static str) {
    if let Some(existing) = headers.get(header::VARY).and_then(|v| v.to_str().ok()) {
        let merged = format!("{existing}, {value}");
        if let Ok(merged) = HeaderValue::from_str(&merged) {
            headers.insert(header::VARY, merged);
        }
    } else {
        headers.insert(header::VARY, HeaderValue::from_static(value));
    }
}

pub(crate) fn set_no_store(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

pub(crate) fn log_request(
    request_id: &str,
    method: &str,
    path: &str,
    status: StatusCode,
    started_at: Instant,
) {
    tracing::info!(
        target: "pm_router::http",
        request_id,
        method,
        path,
        status = status.as_u16(),
        elapsed_ms = started_at.elapsed().as_secs_f64() * 1000.0,
        "HTTP request"
    );
}
