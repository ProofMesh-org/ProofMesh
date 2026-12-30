//! `GET /api/runtime` and `GET /api/web/bootstrap` — public runtime metadata
//! and browser bootstrap discovery.
//!
//! `/api/runtime` mirrors the conditional-GET validator contract: anonymous
//! access is allowed while the public dashboard is enabled, and verifier
//! credentials are rejected by the worker route rule.
//!
//! `/api/web/bootstrap` is always anonymous-readable (`Cache-Control: no-store`,
//! `Vary: Authorization, Cookie`) so `proofmesh-web` can resolve deployment
//! facts and any active GitHub browser session in a single round-trip without
//! probing 404s.

use std::collections::BTreeSet;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use pm_domain::{sanitize_build_commit, sanitize_deployed_at, sanitize_origin, RuntimeInfo};
use pm_service::auth::{Credentials, ReadRoute};
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::{
    bearer_token, credentials, now_seconds, session_cookie, valid_session_cookie, weak_etag,
};
use crate::routes::{conditional_response, endpoint_directory, json_response};
use crate::{AppState, RouteGroup, RuntimeFlags};

fn enabled_capabilities(routes: &BTreeSet<RouteGroup>, flags: &RuntimeFlags) -> Vec<&'static str> {
    let mut capabilities: Vec<&'static str> = routes.iter().map(|group| group.as_str()).collect();
    if flags.verifier_pool_enabled && !capabilities.contains(&"verifiers") {
        capabilities.push("verifiers");
    }
    capabilities.sort_unstable();
    capabilities
}

fn web_session_token(headers: &HeaderMap) -> Option<&str> {
    bearer_token(headers)
        .filter(|token| valid_session_cookie(token))
        .or_else(|| session_cookie(headers))
}

/// Builds the `GET /api/runtime` payload with verifiable version metadata
/// (`commit`, `deployed_at`, `capabilities`) alongside the existing discovery
/// contract.
pub fn runtime_payload(
    runtime: RuntimeInfo,
    flags: &RuntimeFlags,
    routes: &BTreeSet<RouteGroup>,
) -> Value {
    let commit = flags
        .build_commit
        .as_deref()
        .and_then(sanitize_build_commit);
    let deployed_at = flags.deployed_at.as_deref().and_then(sanitize_deployed_at);
    json!({
        "service": runtime.service,
        "version": runtime.version,
        "recommended_client_version": pm_domain::RECOMMENDED_CLIENT_VERSION,
        "commit": commit,
        "deployed_at": deployed_at,
        "capabilities": enabled_capabilities(routes, flags),
        "api_mode": runtime.api_mode,
        "database_backend": runtime.database_backend,
        "backend": runtime.backend,
        "verifier_mode": runtime.verifier_mode,
        "metacognition": flags.metacognition,
        "public_dashboard": runtime.public_dashboard,
        "auth_required": runtime.auth_required,
        "github_login": runtime.github_login,
        "client_artifacts_hosted": flags.client_artifacts_hosted,
        "installer_origin": flags.installer_origin.as_deref().and_then(sanitize_origin),
        "installer_channel": flags.installer_channel.as_deref().filter(|v| matches!(*v, "dev" | "stable")),
        "endpoints": endpoint_directory(),
    })
}

/// Builds the `GET /api/web/bootstrap` payload matching `proofmesh-web`'s
/// `BootstrapResponse` contract from the same runtime state.
pub fn bootstrap_payload(
    runtime: &RuntimeInfo,
    flags: &RuntimeFlags,
    routes: &BTreeSet<RouteGroup>,
    github_username: Option<&str>,
    github_bound: bool,
) -> Value {
    let commit = flags
        .build_commit
        .as_deref()
        .and_then(sanitize_build_commit);
    let deployed_at = flags.deployed_at.as_deref().and_then(sanitize_deployed_at);
    let installer_origin = flags.installer_origin.as_deref().and_then(sanitize_origin);
    let project_api = if routes.contains(&RouteGroup::Projects) {
        "v4"
    } else {
        "legacy"
    };
    json!({
        "github_enabled": runtime.github_login,
        "github_device_pat": runtime.github_login,
        "github_username": github_username,
        "github_bound": github_bound,
        "installer_origin": installer_origin,
        "installer_channel": flags.installer_channel.as_deref().filter(|v| matches!(*v, "dev" | "stable")),
        "version": runtime.version,
        "commit": commit,
        "deployed_at": deployed_at,
        "remote_verifier": runtime.verifier_mode == "remote",
        "tokenless_workbench": !runtime.auth_required,
        "metacognition": flags.metacognition,
        "project_api": project_api,
        "task_tree_pages": routes.contains(&RouteGroup::Tasks),
        "task_switcher": routes.contains(&RouteGroup::Tasks),
        "task_catalog_pages": routes.contains(&RouteGroup::Tasks),
        "task_editor_index": routes.contains(&RouteGroup::Tasks),
        "live_task_status_counts": routes.contains(&RouteGroup::ClusterLive),
        "public_dashboard": runtime.public_dashboard,
        "open_registration": flags.open_registration.unwrap_or(false),
        "capabilities": enabled_capabilities(routes, flags),
    })
}

async fn attach_points(state: &AppState, payload: &mut Value) {
    let Some(points) = state.points() else {
        payload["scoring_mode"] = json!("legacy");
        return;
    };
    let mode = points.mode().await;
    payload["scoring_mode"] = json!(mode);
    if mode == pm_service::points::ScoringMode::Microservice {
        if let Some(client) = points.client() {
            if let Some(policy) = client.incentive_policy().await {
                payload["reward_highlights"] = policy["highlights"].clone();
            }
        }
    }
}

pub async fn incentive_policy(State(state): State<AppState>, _request: Request) -> Response {
    if let Some(points) = state.points() {
        if let Some(policy) = points.incentive_policy().await {
            return json_response(&policy);
        }
    }
    ApiError::service_unavailable("points_incentive_policy_unavailable").into_response()
}

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let runtime = match state.service().runtime() {
        Ok(runtime) => runtime,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let anonymous_allowed =
        runtime.public_dashboard && matches!(&credential, Credentials::Anonymous);
    if !anonymous_allowed {
        if let Err(error) = state
            .service()
            .authorize(credential, ReadRoute::Runtime, now)
            .await
        {
            return ApiError::from(error).into_response();
        }
    }
    let mut payload = runtime_payload(runtime, state.runtime_flags(), state.routes());
    attach_points(&state, &mut payload).await;
    let body = match serde_json::to_vec(&payload) {
        Ok(body) => body,
        Err(error) => {
            return ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    conditional_response(&payload, &weak_etag(&body), request.headers())
}

pub async fn web_bootstrap(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let runtime = match state.service().runtime() {
        Ok(runtime) => runtime,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let (github_username, github_bound) = if runtime.github_login {
        match (state.web.as_deref(), web_session_token(request.headers())) {
            (Some(flow), Some(token)) => match flow.session(token, now).await {
                Ok(Some((login, bound))) => (Some(login), bound),
                Ok(None) => (None, false),
                Err(error) => return ApiError::from(error).into_response(),
            },
            _ => (None, false),
        }
    } else {
        (None, false)
    };
    let mut payload = bootstrap_payload(
        &runtime,
        state.runtime_flags(),
        state.routes(),
        github_username.as_deref(),
        github_bound,
    );
    attach_points(&state, &mut payload).await;
    let mut response = json_response(&payload);
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Authorization, Cookie"),
    );
    response
}
