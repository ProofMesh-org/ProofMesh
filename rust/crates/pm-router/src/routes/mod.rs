//! Phase 1 handlers the Rust Host takes over from the Python `server.py`.
//!
//! Each handler answers from the service layer only; it never touches storage
//! or the upstream Host directly.

use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::RuntimeInfo;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::{etag_matches, if_none_match, weak_etag};
use crate::{AppState, RuntimeFlags};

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

/// Builds the `GET /api/runtime` payload with every field the Python Host
/// exposes, so a takeover does not drop keys the web client reads.
pub fn runtime_payload(runtime: RuntimeInfo, flags: RuntimeFlags) -> Value {
    json!({
        "service": runtime.service,
        "version": runtime.version,
        "api_mode": runtime.api_mode,
        "database_backend": runtime.database_backend,
        "backend": runtime.backend,
        "verifier_mode": runtime.verifier_mode,
        "metacognition": flags.metacognition,
        "public_dashboard": runtime.public_dashboard,
        "auth_required": runtime.auth_required,
        "github_login": runtime.github_login,
        "client_artifacts_hosted": flags.client_artifacts_hosted,
        "endpoints": endpoint_directory(),
    })
}

/// `GET /api/runtime`, with a deterministic `ETag` and `304` support.
pub async fn runtime(State(state): State<AppState>, request: Request) -> Response {
    let runtime = match state.host().runtime() {
        Ok(runtime) => runtime,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let payload = runtime_payload(runtime, *state.runtime_flags());
    let body = match serde_json::to_vec(&payload) {
        Ok(body) => body,
        Err(error) => {
            return ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    let etag = weak_etag(&body);
    if etag_matches(if_none_match(request.headers()), &etag) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(header::ETAG, value);
        }
        return response;
    }
    let etag = HeaderValue::from_str(&etag).ok();
    response_with_body(StatusCode::OK, body, etag)
}

/// Answers routes declared as taken over without a wired handler.
pub async fn not_implemented(request: Request) -> Response {
    let path = request.uri().path();
    ApiError::not_implemented("route_group_not_wired")
        .with_message(format!(
            "{path} is declared taken over but no service handler is wired yet"
        ))
        .into_response()
}

fn response_with_body(status: StatusCode, body: Vec<u8>, etag: Option<HeaderValue>) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // `no-cache` keeps the ETag usable for revalidation, unlike `no-store`.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Some(etag) = etag {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}
