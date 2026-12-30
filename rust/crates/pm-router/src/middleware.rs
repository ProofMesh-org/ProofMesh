//! Request tracing, deadline and response hardening middleware.

mod headers;
mod maintenance;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use tracing::Instrument;

use self::headers::{decorate, generate_request_id, is_safe_request_id, REQUEST_ID};
use self::maintenance::maintenance_exempt;
pub(crate) use self::maintenance::MaintenanceGate;
use crate::error::ApiError;
use crate::AppState;

/// Distinguish a caller's correlation ID from one generated at the origin.
#[derive(Clone, Copy)]
pub(crate) struct ClientRequestId;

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
    if request.headers().contains_key(REQUEST_ID) {
        request.extensions_mut().insert(ClientRequestId);
    }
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

    let limit = if method == "POST"
        && path.starts_with("/internal/multi-merge/tasks/")
        && path.ends_with("/settle")
    {
        state.timeout().max(Duration::from_secs(300))
    } else {
        state.timeout()
    };
    // #806 review: the maintenance probe is charged against the request
    // deadline AND clamped to PROBE_LIMIT so long route deadlines cannot hold
    // the refresh lock and head-of-line block the host.
    let probe_deadline = started + limit.min(MaintenanceGate::PROBE_LIMIT);

    // #806: emergency maintenance gate. Runs before routing/timeout so every
    // endpoint (including /mcp, /api/* and /api/health) answers 503
    // host_maintenance; only the admin toggle is exempt.
    if !maintenance_exempt(&method, &path) && state.host_maintenance_enabled(probe_deadline).await {
        state.telemetry().record(started.elapsed());
        return decorate(
            ApiError::service_unavailable("host_maintenance").into_response(),
            &request_id,
        );
    }

    let req_span = tracing::info_span!(
        "pm_req",
        request_id = %request_id,
        method = %method,
        path = %path
    );
    let mut timed_out = false;
    // Handler only gets what is left after the maintenance probe.
    let remaining = limit.saturating_sub(started.elapsed());
    let response = if remaining.is_zero() {
        timed_out = true;
        ApiError::service_unavailable("request_timeout").into_response()
    } else {
        match tokio::time::timeout(remaining, next.run(request).instrument(req_span)).await {
            Ok(response) => response,
            Err(_) => {
                timed_out = true;
                ApiError::service_unavailable("request_timeout").into_response()
            }
        }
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
        } else {
            CheckpointOutcome::Ok
        };
        let ev = CheckpointEvent::new("router", "http", "http.request.done")
            .outcome(outcome)
            .elapsed_ms(elapsed.as_secs_f64() * 1000.0)
            .request_id(request_id.clone())
            .anomaly_if(timed_out, "request_timeout")
            .anomaly_if(status_code >= 500, "http_5xx")
            .detail_kv("method", serde_json::json!(method))
            .detail_kv("path", serde_json::json!(path))
            .detail_kv("status", serde_json::json!(status_code))
            .detail_kv("native", serde_json::json!(true));
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    }

    decorate(response, &request_id)
}

#[cfg(test)]
mod tests;
