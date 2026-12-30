//! Request tracing, deadline and response hardening middleware.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{header, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use tracing::Instrument;

use crate::error::ApiError;
use crate::AppState;

/// How long a probed `host_maintenance` value may be reused by the gate (#806).
const MAINTENANCE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Short-TTL process cache for the persisted `host_maintenance` switch.
///
/// A `generation` counter separates authoritative writes (admin toggle) from
/// in-flight database probes: a probe that started before an admin write can
/// never overwrite the newer value or refresh its TTL (#806 review). Probe
/// failures keep a previously confirmed `enabled=true` in force so a database
/// outage during an emergency stop never reopens the station.
#[derive(Debug)]
pub(crate) struct MaintenanceGate {
    ttl: Duration,
    state: Mutex<GateState>,
    /// Coalesces concurrent cache-miss probes: only the holder queries the
    /// database; waiters re-check the cache after acquiring it (#806 review).
    refresh: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct GateState {
    entry: Option<(bool, Instant)>,
    retry_after: Option<Instant>,
    generation: u64,
}

impl Default for MaintenanceGate {
    fn default() -> Self {
        Self::new()
    }
}

impl MaintenanceGate {
    pub(crate) fn new() -> Self {
        Self::with_ttl(MAINTENANCE_CACHE_TTL)
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::new(GateState::default()),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    /// Serializes database refreshes for concurrent cache misses.
    pub(crate) async fn refresh_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.refresh.lock().await
    }

    /// Upper bound for a maintenance probe regardless of the route's handler
    /// timeout, preventing a stalled DB query from head-of-line blocking the
    /// process behind `refresh`.
    pub(crate) const PROBE_LIMIT: Duration = Duration::from_secs(2);

    /// Short negative backoff after a failed probe when `enabled=true` was not
    /// confirmed, preventing request stampedes against an unavailable database.
    const FAILURE_BACKOFF: Duration = Duration::from_millis(250);

    /// Fresh cached value, if within the TTL (or active negative backoff).
    pub(crate) fn cached(&self) -> Option<bool> {
        let guard = self.state.lock().ok()?;
        if let Some((enabled, at)) = guard.entry {
            if at.elapsed() < self.ttl {
                return Some(enabled);
            }
        }
        if guard
            .retry_after
            .is_some_and(|until| Instant::now() < until)
        {
            return Some(guard.entry.map(|(value, _)| value).unwrap_or(false));
        }
        None
    }

    /// Last confirmed value without mutating cache timestamps (used when a
    /// waiter runs out of request budget before acquiring the refresh lock).
    pub(crate) fn fallback_value(&self) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.entry.map(|(value, _)| value))
            .unwrap_or(false)
    }

    /// Generation token captured before starting a database probe.
    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().map(|guard| guard.generation).unwrap_or(0)
    }

    /// Authoritative write (admin toggle): bump the generation and refresh.
    pub(crate) fn store(&self, enabled: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.wrapping_add(1);
            guard.entry = Some((enabled, Instant::now()));
            guard.retry_after = None;
        }
    }

    /// Record a probe result only if no authoritative write happened since
    /// `generation`. Returns the value the gate must use now; a stale probe
    /// gets the current entry (or its own result when the cache is empty).
    pub(crate) fn store_probe(&self, generation: u64, enabled: bool) -> bool {
        match self.state.lock() {
            Ok(mut guard) => {
                if guard.generation == generation {
                    guard.entry = Some((enabled, Instant::now()));
                    guard.retry_after = None;
                    enabled
                } else {
                    guard.entry.map(|(value, _)| value).unwrap_or(enabled)
                }
            }
            Err(_) => enabled,
        }
    }

    /// A probe failed. A previously confirmed `enabled=true` stays in force
    /// (TTL refreshed so the next probe is bounded) until a successful read
    /// reports `false` or an admin toggles it explicitly. Otherwise, install a
    /// short negative backoff so failing DB probes do not stampede.
    pub(crate) fn probe_failed(&self, generation: u64) -> Option<bool> {
        if let Ok(mut guard) = self.state.lock() {
            if guard.generation != generation {
                return guard.entry.map(|(value, _)| value);
            }
            if let Some((true, _)) = guard.entry {
                guard.entry = Some((true, Instant::now()));
                guard.retry_after = None;
                return Some(true);
            }
            let backoff = self.ttl.min(Self::FAILURE_BACKOFF);
            if !backoff.is_zero() {
                guard.retry_after = Some(Instant::now() + backoff);
            }
            return guard.entry.map(|(value, _)| value);
        }
        None
    }
}

fn is_valid_route_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

fn is_dispatch_guard_force_release_path(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ),
        (
            Some(""),
            Some("api"),
            Some("v4"),
            Some("projects"),
            Some(project),
            Some("work"),
            Some(work),
            Some("dispatch-guard"),
            Some("force-release"),
            None,
        ) if is_valid_route_segment(project) && is_valid_route_segment(work)
    )
}

/// Requests that stay reachable while `host_maintenance` is enabled so an
/// administrator can turn the switch back off, verifier negative-canary
/// quarantines still demote compromised PATs, and host admins can force-release
/// a stuck v4 project dispatch guard. Everything else — including `/mcp`,
/// `/api/*` and `/api/health` — returns 503 `host_maintenance`.
fn maintenance_exempt(method: &str, path: &str) -> bool {
    method == "POST"
        && (path == "/api/admin/maintenance"
            || path == "/internal/verifiers/quarantine"
            || is_dispatch_guard_force_release_path(path))
}

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

const REQUEST_ID: &str = "x-request-id";
const REQUEST_ID_MAX_LEN: usize = 64;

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
    // Prevent browsers from embedding any response in a frame.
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

    #[test]
    fn maintenance_exempt_matches_only_the_three_recovery_routes() {
        assert!(maintenance_exempt("POST", "/api/admin/maintenance"));
        assert!(maintenance_exempt("POST", "/internal/verifiers/quarantine"));
        assert!(maintenance_exempt(
            "POST",
            "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release"
        ));

        for (method, path) in [
            ("GET", "/api/admin/maintenance"),
            ("GET", "/internal/verifiers/quarantine"),
            (
                "GET",
                "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release",
            ),
            (
                "POST",
                "/api/v4/projects/alpha/work/w1/dispatch-guard/release",
            ),
            (
                "POST",
                "/api/v4/projects//work/w1/dispatch-guard/force-release",
            ),
            (
                "POST",
                "/api/v4/projects/../work/w1/dispatch-guard/force-release",
            ),
            (
                "POST",
                "/api/v4/projects/a/b/work/w1/dispatch-guard/force-release",
            ),
            (
                "POST",
                "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release/",
            ),
            ("POST", "/api/tasks"),
        ] {
            assert!(
                !maintenance_exempt(method, path),
                "unexpected maintenance exemption for {method} {path}"
            );
        }
    }
}
