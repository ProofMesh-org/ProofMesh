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
    bearer_token, credentials, now_seconds, session_cookie, valid_session_cookie,
};
use crate::routes::{endpoint_directory, json_response};
use crate::{AppState, RouteGroup, RuntimeFlags};

fn enabled_capabilities(
    routes: &BTreeSet<RouteGroup>,
    flags: &RuntimeFlags,
    planner_flow_wired: bool,
) -> Vec<&'static str> {
    let mut capabilities: Vec<&'static str> = routes.iter().map(|group| group.as_str()).collect();
    if flags.verifier_pool_enabled && !capabilities.contains(&"verifiers") {
        capabilities.push("verifiers");
    }
    if planner_flow_wired {
        if routes.contains(&RouteGroup::ProverAgents) {
            capabilities.push("planner_flow");
        }
        if routes.contains(&RouteGroup::AdminControl) {
            capabilities.push("planner_flow_admin");
        }
    }
    capabilities.sort_unstable();
    capabilities
}

// Derive discovery from exactly the same installed service and route gate.
fn attach_profiles(state: &AppState, payload: &mut Value) {
    if state.profiles().is_some() {
        if let Some(caps) = payload["capabilities"].as_array_mut() {
            caps.push(json!("profiles"));
            caps.sort_unstable_by(|a, b| a.as_str().cmp(&b.as_str()));
        }
    }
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
    planner_flow_wired: bool,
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
        "capabilities": enabled_capabilities(routes, flags, planner_flow_wired),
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
    planner_flow_wired: bool,
) -> Value {
    let capabilities = enabled_capabilities(routes, flags, planner_flow_wired);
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
        "task_catalog_scope": routes.contains(&RouteGroup::Tasks),
        "task_editor_index": routes.contains(&RouteGroup::Tasks),
        "live_task_status_counts": routes.contains(&RouteGroup::ClusterLive),
        "live_task_pages": routes.contains(&RouteGroup::ClusterLive),
        "live_task_other_status": routes.contains(&RouteGroup::ClusterLive),
        "public_dashboard": runtime.public_dashboard,
        "open_registration": flags.open_registration.unwrap_or(false),
        "planner_flow": capabilities.contains(&"planner_flow"),
        "capabilities": capabilities,
    })
}

async fn resolve_points_fields(state: &AppState) -> (Value, Option<Value>) {
    let Some(points) = state.points() else {
        return (json!("legacy"), None);
    };
    let mode = points.mode().await;
    let highlights = if mode == pm_service::points::ScoringMode::Microservice {
        match points.client() {
            Some(client) => client
                .incentive_policy()
                .await
                .map(|policy| policy["highlights"].clone()),
            None => None,
        }
    } else {
        None
    };
    (json!(mode), highlights)
}

fn apply_points_fields(payload: &mut Value, fields: (Value, Option<Value>)) {
    let (scoring_mode, highlights) = fields;
    payload["scoring_mode"] = scoring_mode;
    if let Some(highlights) = highlights {
        payload["reward_highlights"] = highlights;
    }
}

async fn attach_points(state: &AppState, payload: &mut Value) {
    let fields = resolve_points_fields(state).await;
    apply_points_fields(payload, fields);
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
    let mut payload = runtime_payload(
        runtime,
        state.runtime_flags(),
        state.routes(),
        state.planner_flow.is_some(),
    );
    attach_profiles(&state, &mut payload);
    attach_points(&state, &mut payload).await;
    super::validated_json_response(&payload, request.headers())
}

pub async fn web_bootstrap(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let runtime = match state.service().runtime() {
        Ok(runtime) => runtime,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let credential = credentials(request.headers());
    let session_token = web_session_token(request.headers()).map(str::to_owned);
    let github_login = runtime.github_login;
    let web_flow = state.web.as_deref();
    let session_fut = async move {
        match (github_login, web_flow, session_token.as_deref()) {
            (true, Some(flow), Some(token)) => flow.session(token, now).await,
            _ => Ok(None),
        }
    };
    let health_fut = async {
        if !state.routes().contains(&RouteGroup::Health)
            || matches!(credential, Credentials::Anonymous)
        {
            return None;
        }
        let auth = state
            .service()
            .authorize(credential, ReadRoute::Health, now)
            .await
            .ok()?;
        state.service().health(&auth).await.ok()
    };
    let (session_res, points_fields, health_payload) =
        tokio::join!(session_fut, resolve_points_fields(&state), health_fut);
    let (github_username, github_bound) = match session_res {
        Ok(Some((login, bound))) => (Some(login), bound),
        Ok(None) => (None, false),
        Err(error) => return ApiError::from(error).into_response(),
    };
    let mut payload = bootstrap_payload(
        &runtime,
        state.runtime_flags(),
        state.routes(),
        github_username.as_deref(),
        github_bound,
        state.planner_flow.is_some(),
    );
    attach_profiles(&state, &mut payload);
    apply_points_fields(&mut payload, points_fields);
    if let Some(health) = health_payload {
        payload["health"] = health;
    }
    let mut response = json_response(&payload);
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Authorization, Cookie"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_discovery_requires_both_wiring_and_each_route_group() {
        for (wired, members, admin) in [
            (false, true, true),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let mut routes = BTreeSet::from([RouteGroup::Runtime]);
            if members {
                routes.insert(RouteGroup::ProverAgents);
            }
            if admin {
                routes.insert(RouteGroup::AdminControl);
            }
            let caps = enabled_capabilities(&routes, &RuntimeFlags::default(), wired);
            assert_eq!(caps.contains(&"planner_flow"), wired && members);
            assert_eq!(caps.contains(&"planner_flow_admin"), wired && admin);
            assert!(caps.is_sorted());
        }
    }
}
