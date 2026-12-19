//! Phase 1 route handlers the Rust Host takes over from the Python `server.py`.
//!
//! Each handler answers from the service layer only; it never touches storage
//! or the upstream Host directly.

pub mod account;
pub mod auth;
pub mod dispatch;
pub mod github;
pub mod health;
pub mod live;
pub mod mcp;
pub mod metrics;
pub mod oauth;
pub mod patrol;
pub mod planner;
pub mod projects;
pub mod reflux;
pub mod research_closeout;
pub mod research_closeout_ext;
pub mod runtime;
pub mod sync;
pub mod task_breaker;
pub mod tasks;
pub mod verifiers;

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::extract::etag_matches_headers;

/// Bound optional broadcast lookups (including first-delivery receipt inserts)
/// so a slow database cannot stall an already committed MCP or Worker reply.
const PENDING_BROADCAST_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// A notice read must not fail or stall an already committed MCP or Worker reply.
async fn pending_broadcasts(
    state: &crate::AppState,
    recipient: Option<&str>,
    now: f64,
) -> Option<Value> {
    let feed = state.service().worker_broadcasts(recipient, now);
    let feed = match tokio::time::timeout(PENDING_BROADCAST_BUDGET, feed).await {
        Ok(Ok(Some(feed))) => feed,
        Ok(Ok(None)) => return None,
        Err(_) => {
            tracing::warn!(
                budget_ms = PENDING_BROADCAST_BUDGET.as_millis() as u64,
                "agent broadcast time budget elapsed"
            );
            return None;
        }
        Ok(Err(error)) => {
            let error = crate::error::ApiError::from(error);
            tracing::warn!(
                error_code = error.code(),
                status = %error.status(),
                "agent broadcasts unavailable after committed reply"
            );
            return None;
        }
    };
    let has_notices = feed["notices"]
        .as_array()
        .is_some_and(|notices| !notices.is_empty());
    let has_schedule = feed["schedule"]["generation"]
        .as_i64()
        .is_some_and(|generation| generation != 0);
    (has_notices || has_schedule).then_some(feed)
}

/// Complete public endpoint directory, mirrored from `proofmesh/server.py`.
///
/// Kept in the router layer so the wire shape can track the Python Host while
/// the domain model stays minimal.
pub fn endpoint_directory() -> &'static Value {
    static ENDPOINTS: OnceLock<Value> = OnceLock::new();
    ENDPOINTS.get_or_init(|| {
        let mut map = json!({
            "runtime": "/api/runtime",
            "health": "/api/health",
            "live": "/api/cluster/live",
            "leaderboard": "/api/leaderboard",
            "tasks": "/api/tasks",
            "dispatch_queue": "/api/dispatch/queue",
            "patrol_candidates": "/api/patrol/candidates",
            "patrol_digest": "/api/patrol/digest",
            "patrol_review": "/api/patrol/candidates/review",
            "patrol_run": "/api/patrol/run",
            "sync_health": "/api/goldbach/sync-health",
            "reflux_congestion": "/api/goldbach/reflux-congestion",
            "task_breaker": "/api/goldbach/task-breaker",
            "research_closeout_deliveries": "/api/research/closeout/deliveries",
            "research_closeout_delivery_decision": "/api/research/closeout/deliveries/decision",
            "research_closeout_delivery_blocker": "/api/research/closeout/delivery-blocker",
            "models_tiers": "/api/models/tiers",
            "site_notices": "/api/site-notices",
            "notices": "/api/notices",
            "toolkit_search": "/api/toolkit/search",
            "invites_redeem": "/api/invites/redeem",
            "me_agents": "/api/me/agents",
            "verifiers": "/api/verifiers",
            "verification_jobs": "/api/verification-jobs",
            "admin_overview": "/api/admin/overview",
            "admin_settings": "/api/admin/settings",
            "mcp": "/mcp",
            "metrics": "/metrics",
            "auth_github_session": "/auth/github/session",
            "auth_github_start": "/auth/github/start",
            "auth_github_callback": "/auth/github/callback",
            "auth_github_account": "/auth/github/account",
            "auth_github_logout": "/auth/github/logout",
            "auth_github_device_start": "/auth/github/device/start",
            "auth_github_device_poll": "/auth/github/device/poll",
            "auth_github_device_activate": "/auth/github/device/activate",
        });
        if let Some(obj) = map.as_object_mut() {
            for (k, v) in [
                (
                    "research_closeout_review_assign",
                    "/api/research/closeout/reviews/assign",
                ),
                (
                    "research_closeout_review_release",
                    "/api/research/closeout/reviews/release",
                ),
                (
                    "research_closeout_review_queue",
                    "/api/research/closeout/reviews/queue",
                ),
                (
                    "research_closeout_receipts",
                    "/api/research/closeout/receipts",
                ),
                (
                    "research_closeout_receipt_reverse",
                    "/api/research/closeout/receipts/reverse",
                ),
                ("research_closeout_aux", "/api/research/closeout/aux"),
                (
                    "research_closeout_aux_claim",
                    "/api/research/closeout/aux/claim",
                ),
                (
                    "research_closeout_aux_renew",
                    "/api/research/closeout/aux/renew",
                ),
                (
                    "research_closeout_aux_handoff",
                    "/api/research/closeout/aux/handoff",
                ),
                (
                    "research_closeout_aux_submit",
                    "/api/research/closeout/aux/submit",
                ),
                (
                    "research_closeout_aux_cancel",
                    "/api/research/closeout/aux/cancel",
                ),
                (
                    "research_closeout_aux_accept",
                    "/api/research/closeout/aux/accept",
                ),
                (
                    "research_closeout_subscriptions",
                    "/api/research/closeout/subscriptions",
                ),
                (
                    "research_closeout_subscriptions_unsubscribe",
                    "/api/research/closeout/subscriptions/unsubscribe",
                ),
                ("research_closeout_inbox", "/api/research/closeout/inbox"),
                (
                    "research_closeout_inbox_ingest",
                    "/api/research/closeout/inbox/ingest",
                ),
                (
                    "research_closeout_inbox_ack",
                    "/api/research/closeout/inbox/ack",
                ),
                (
                    "research_closeout_inbox_escalate",
                    "/api/research/closeout/inbox/escalate",
                ),
                (
                    "research_closeout_reactivations",
                    "/api/research/closeout/reactivations",
                ),
                (
                    "research_closeout_summary",
                    "/api/research/closeout/summary",
                ),
            ] {
                obj.insert(k.to_string(), Value::String(v.to_string()));
            }
        }
        map
    })
}

/// Serializes `payload` into a JSON body with the Python Host's cache policy.
pub(crate) fn json_response(payload: &Value) -> Response {
    let body = match serde_json::to_vec(payload) {
        Ok(body) => body,
        Err(error) => {
            return crate::error::ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    json_bytes(body)
}

fn json_bytes(body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

const PRIVATE_CACHE_CONTROL: &str = "private, no-cache";
const PUBLIC_LIVE_CACHE_CONTROL: &str = "public, max-age=3, stale-while-revalidate=10";

/// Serializes `payload` with a validator and answers `304` on a matching
/// `If-None-Match`, mirroring `reply_snapshot` in the Python Host.
pub(crate) fn conditional_response(payload: &Value, etag: &str, headers: &HeaderMap) -> Response {
    conditional_response_with_cache(payload, etag, headers, PRIVATE_CACHE_CONTROL)
}

/// Like [`conditional_response`], but permits brief shared caching for
/// strictly anonymous, redacted snapshots.
pub(crate) fn public_conditional_response(
    payload: &Value,
    etag: &str,
    headers: &HeaderMap,
) -> Response {
    conditional_response_with_cache(payload, etag, headers, PUBLIC_LIVE_CACHE_CONTROL)
}

fn conditional_response_with_cache(
    payload: &Value,
    etag: &str,
    headers: &HeaderMap,
    cache_control: &'static str,
) -> Response {
    if etag_matches_headers(headers, etag) {
        return not_modified(etag, cache_control);
    }
    let mut response = json_response(payload);
    if response.status().is_success() {
        insert_validator_headers(&mut response, etag, cache_control);
    }
    response
}

/// Compute the validator over the exact bytes that will go on the wire.
/// Called only after authorization and view selection.
fn validated_json_response(payload: &Value, headers: &HeaderMap) -> Response {
    let bytes = match serde_json::to_vec(payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            return crate::error::ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    let etag = crate::weak_etag(&bytes);
    if etag_matches_headers(headers, &etag) {
        return not_modified(&etag, PRIVATE_CACHE_CONTROL);
    }
    let mut response = json_bytes(bytes);
    insert_validator_headers(&mut response, &etag, PRIVATE_CACHE_CONTROL);
    response
}

fn not_modified(etag: &str, cache_control: &'static str) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    insert_validator_headers(&mut response, etag, cache_control);
    response
}

fn insert_validator_headers(response: &mut Response, etag: &str, cache_control: &'static str) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    // ETags are generated by `weak_etag`, so an invalid value is a bug rather
    // than user input; never silently drop the validator while still answering 304.
    let value = HeaderValue::from_str(etag).expect("weak etags are always valid header values");
    response.headers_mut().insert(header::ETAG, value);
    // Anonymous and authenticated readers see different snapshots.
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Authorization, Cookie"),
    );
}
