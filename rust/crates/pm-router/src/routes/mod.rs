//! Phase 1 route handlers the Rust Host takes over from the Python `server.py`.
//!
//! Each handler answers from the service layer only; it never touches storage
//! or the upstream Host directly.

pub mod health;
pub mod live;
pub mod runtime;
pub mod tasks;

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::extract::{etag_matches, if_none_match};

/// Complete public endpoint directory, mirrored from `proofmesh/server.py`.
///
/// Kept in the router layer so the wire shape can track the Python Host while
/// the domain model stays minimal.
pub fn endpoint_directory() -> &'static Value {
    static ENDPOINTS: OnceLock<Value> = OnceLock::new();
    ENDPOINTS.get_or_init(|| {
        json!({
            "runtime": "/api/runtime",
            "health": "/api/health",
            "live": "/api/cluster/live",
            "leaderboard": "/api/leaderboard",
            "tasks": "/api/tasks",
            "dispatch_queue": "/api/dispatch/queue",
            "models_tiers": "/api/models/tiers",
            "site_notices": "/api/site-notices",
            "notices": "/api/notices",
            "toolkit_search": "/api/toolkit/search",
            "invites_redeem": "/api/invites/redeem",
            "me_agents": "/api/me/agents",
            "verifiers": "/api/verifiers",
            "verification_jobs": "/api/verification-jobs",
            "admin_overview": "/api/admin/overview",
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
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Serializes `payload` with a validator and answers `304` on a matching
/// `If-None-Match`, mirroring `reply_snapshot` in the Python Host.
pub(crate) fn conditional_response(payload: &Value, etag: &str, headers: &HeaderMap) -> Response {
    if etag_matches(if_none_match(headers), etag) {
        return not_modified(etag);
    }
    let body = match serde_json::to_vec(payload) {
        Ok(body) => body,
        Err(error) => {
            return crate::error::ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    insert_validator_headers(&mut response, etag);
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
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    // Anonymous and authenticated readers see different snapshots.
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Authorization, Cookie"),
    );
}
