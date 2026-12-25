//! HTTP route handlers for the ProofMesh Rust Host.
//!
//! Each handler answers from the service layer only; it never touches storage
//! directly.

pub mod account;
pub mod dispatch;
pub mod github;
pub mod health;
pub mod live;
pub mod mcp;
pub mod metrics;
pub mod planner;
pub mod projects;
pub mod proposals;
pub mod reflux;
pub mod runtime;
pub mod sync;
pub mod task_breaker;
pub mod tasks;

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::extract::etag_matches_headers;

/// A notice read must not fail or stall an already committed MCP or Worker reply.
async fn pending_broadcasts(
    state: &crate::AppState,
    recipient: Option<&str>,
    now: f64,
) -> Option<Value> {
    let feed = state.service().worker_broadcasts(recipient, now);
    let feed = match tokio::time::timeout(std::time::Duration::from_millis(100), feed).await {
        Ok(Ok(Some(feed))) => feed,
        Ok(Ok(None)) => return None,
        Err(_) => {
            tracing::warn!("agent broadcast time budget elapsed");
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

/// Complete public endpoint directory exposed by `GET /api/runtime`.
pub fn endpoint_directory() -> &'static Value {
    static ENDPOINTS: OnceLock<Value> = OnceLock::new();
    ENDPOINTS.get_or_init(|| {
        json!({
            "runtime": "/api/runtime",
            "web_bootstrap": "/api/web/bootstrap",
            "health": "/api/health",
            "live": "/api/cluster/live",
            "leaderboard": "/api/leaderboard",
            "tasks": "/api/tasks",
            "dispatch_queue": "/api/dispatch/queue",
            "sync_health": "/api/goldbach/sync-health",
            "reflux_congestion": "/api/goldbach/reflux-congestion",
            "task_breaker": "/api/goldbach/task-breaker",
            "models_tiers": "/api/models/tiers",
            "site_notices": "/api/site-notices",
            "notices": "/api/notices",
            "verifiers": "/api/verifiers",
            "me_agents": "/api/me/agents",
            "me_tokens": "/api/me/tokens",
            "verification_jobs": "/api/verification-jobs",
            "admin_overview": "/api/admin/overview",
            "admin_settings": "/api/admin/settings",
            "admin_node": "/api/admin/nodes/{node_id}",
            "admin_node_contributor": "/api/admin/nodes/{node_id}/contributor",
            "mcp": "/mcp",
            "metrics": "/metrics",
            "auth_github_session": "/auth/github/session",
            "auth_github_device_start": "/auth/github/device/start",
            "auth_github_device_poll": "/auth/github/device/poll",
            "auth_github_start": "/auth/github/start",
            "auth_github_callback": "/auth/github/callback",
            "auth_github_account": "/auth/github/account",
            "auth_github_logout": "/auth/github/logout",
        })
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

fn json_bytes(body: impl Into<Body>) -> Response {
    let mut response = Response::new(body.into());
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

/// Serializes `payload` with a validator and answers `304` on a matching
/// `If-None-Match`, mirroring `reply_snapshot` in the Python Host.
pub(crate) fn conditional_response(payload: &Value, etag: &str, headers: &HeaderMap) -> Response {
    conditional_body(etag, headers, || json_response(payload))
}

fn conditional_body(
    etag: &str,
    headers: &HeaderMap,
    render: impl FnOnce() -> Response,
) -> Response {
    if etag_matches_headers(headers, etag) {
        return not_modified(etag);
    }
    let mut response = render();
    if response.status().is_success() {
        insert_validator_headers(&mut response, etag);
    }
    response
}

/// Compute the validator over the exact bytes that will go on the wire.
/// Called only after authorization and view selection.
fn validated_json_response(payload: &Value, headers: &HeaderMap) -> Response {
    validated_json_response_ignoring_fields(payload, &[], headers)
}

/// Like [`validated_json_response`], but excludes specified volatile top-level
/// fields (such as `server_time`) from weak ETag computation so `304 Not
/// Modified` caching stays intact while the response body still includes them.
pub(crate) fn validated_json_response_ignoring_fields(
    payload: &Value,
    ignored_top_keys: &[&str],
    headers: &HeaderMap,
) -> Response {
    if !ignored_top_keys.is_empty() {
        if let Value::Object(map) = payload {
            let mut filtered = map.clone();
            for key in ignored_top_keys {
                filtered.remove(*key);
            }
            let etag_bytes = match serde_json::to_vec(&Value::Object(filtered)) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return crate::error::ApiError::internal("serialize_payload")
                        .with_message(error.to_string())
                        .into_response()
                }
            };
            let etag = crate::weak_etag(&etag_bytes);
            if etag_matches_headers(headers, &etag) {
                return not_modified(&etag);
            }
            let body_bytes = match serde_json::to_vec(payload) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return crate::error::ApiError::internal("serialize_payload")
                        .with_message(error.to_string())
                        .into_response()
                }
            };
            let mut response = json_bytes(body_bytes);
            insert_validator_headers(&mut response, &etag);
            return response;
        }
    }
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
        return not_modified(&etag);
    }
    let mut response = json_bytes(bytes);
    insert_validator_headers(&mut response, &etag);
    response
}

fn not_modified(etag: &str) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    insert_validator_headers(&mut response, etag);
    response
}

fn insert_validator_headers(response: &mut Response, etag: &str) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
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
