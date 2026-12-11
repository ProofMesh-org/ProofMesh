//! Request tracing, deadline and response hardening middleware.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{header, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use tracing::Instrument;

use crate::error::ApiError;
use crate::AppState;

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

const REQUEST_ID: &str = "x-request-id";
const REQUEST_ID_MAX_LEN: usize = 64;

/// Lock-free atomic HTTP request counter and duration accumulator for `/metrics`.
#[derive(Debug, Default)]
pub struct RouterTelemetry {
    requests_total: AtomicU64,
    duration_micros_total: AtomicU64,
    duration_count: AtomicU64,
}

impl RouterTelemetry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, elapsed: Duration) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.duration_micros_total
            .fetch_add(micros, Ordering::Relaxed);
        self.duration_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns `(requests_total, duration_seconds_sum, duration_count)`.
    pub fn snapshot(&self) -> (u64, f64, u64) {
        let requests = self.requests_total.load(Ordering::Relaxed);
        let micros = self.duration_micros_total.load(Ordering::Relaxed);
        let count = self.duration_count.load(Ordering::Relaxed);
        (requests, (micros as f64) / 1_000_000.0, count)
    }
}

/// Adds a request id, security headers and a hard deadline to every response.
pub async fn request_context(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let request_id = request
        .headers()
        .get(REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_safe_request_id(value))
        .map(str::to_owned)
        .unwrap_or_else(generate_request_id);
    if let Ok(header_val) = HeaderValue::from_str(&request_id) {
        request
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID), header_val);
    }
    let started = Instant::now();

    // Native handlers keep the short deadline; forwarded requests and `POST /mcp`
    // (which may transparently fall back to Python for cold/analytical tools or
    // `pmx_*` delegation) use the fallback deadline so long calls are not cut off
    // mid-flight.
    let native = state.serves_natively(request.method(), &path);
    let may_proxy_long = state.fallback().is_some()
        && request.method() == axum::http::Method::POST
        && path == "/mcp";
    let deadline = if native && !may_proxy_long {
        Some(state.timeout())
    } else {
        state.fallback_timeout()
    };

    let req_span = tracing::info_span!(
        "pm_req",
        request_id = %request_id,
        method = %method,
        path = %path
    );
    let mut timed_out = false;
    let response = match deadline {
        Some(limit) => {
            match tokio::time::timeout(limit, next.run(request).instrument(req_span)).await {
                Ok(response) => response,
                Err(_) if native => {
                    timed_out = true;
                    ApiError::service_unavailable("request_timeout").into_response()
                }
                Err(_) => {
                    timed_out = true;
                    ApiError::bad_gateway("upstream_timeout").into_response()
                }
            }
        }
        None => next.run(request).instrument(req_span).await,
    };

    let elapsed = started.elapsed();
    let status_code = response.status().as_u16();
    state.telemetry().record(elapsed);

    tracing::debug!(
        request_id = %request_id,
        path = %path,
        status = status_code,
        elapsed_ms = elapsed.as_millis() as u64,
        "request completed"
    );

    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let outcome = if timed_out {
            CheckpointOutcome::Timeout
        } else if status_code >= 500 {
            CheckpointOutcome::Error
        } else if status_code == 409 {
            CheckpointOutcome::Conflict
        } else if !native && status_code == 404 {
            CheckpointOutcome::Fallback
        } else {
            CheckpointOutcome::Ok
        };
        let ev = CheckpointEvent::new("router", "http", "http.request.done")
            .outcome(outcome)
            .elapsed_ms(elapsed.as_secs_f64() * 1000.0)
            .request_id(request_id.clone())
            .anomaly_if(timed_out && native, "request_timeout")
            .anomaly_if(timed_out && !native, "upstream_timeout")
            .anomaly_if(status_code >= 500, "http_5xx")
            .anomaly_if(!native && status_code == 404, "fallback_404")
            .detail_kv("method", serde_json::json!(method))
            .detail_kv("path", serde_json::json!(path))
            .detail_kv("status", serde_json::json!(status_code))
            .detail_kv("native", serde_json::json!(native));
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    }

    decorate(response, &request_id)
}

fn decorate(mut response: Response, request_id: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID), value);
    }
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    // The Python Host sends this on every reply; keep it while routes migrate.
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn is_safe_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= REQUEST_ID_MAX_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn generate_request_id() -> String {
    let counter = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    format!("pm-{millis:x}-{counter:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_ids_allow_common_proxy_formats() {
        assert!(is_safe_request_id("abc-123_def.4"));
        assert!(!is_safe_request_id(""));
        assert!(!is_safe_request_id("bad value"));
        assert!(!is_safe_request_id("crlf\r\ninjection"));
        assert!(!is_safe_request_id(&"x".repeat(REQUEST_ID_MAX_LEN + 1)));
    }

    #[test]
    fn generated_request_ids_are_unique_and_safe() {
        let first = generate_request_id();
        let second = generate_request_id();
        assert_ne!(first, second);
        assert!(is_safe_request_id(&first));
    }
}
