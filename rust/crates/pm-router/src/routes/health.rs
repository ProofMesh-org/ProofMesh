//! `GET /api/health`.
//!
//! Mirrors the Python Host: anonymous readers get a `401` even when the public
//! dashboard is enabled, because the health payload carries member roles.

use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_service::auth::{Credentials, ReadRoute};
use serde_json::Value;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::{AppState, FallbackHandler};

/// Only the compatibility Host knows the live approval settings. Ask it with
/// the same credential, without forwarding unrelated cookies or client headers.
async fn policy_health(
    upstream: &dyn FallbackHandler,
    token: &str,
    native: &Value,
) -> Option<Value> {
    let request = Request::get("/api/health")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .ok()?;
    let response = upstream.forward(request).await;
    if response.status() != StatusCode::OK {
        return None;
    }
    let body = to_bytes(response.into_body(), 64 * 1024).await.ok()?;
    let policy: Value = serde_json::from_slice(&body).ok()?;
    if policy["ok"] != true
        || policy.get("member_id") != native.get("member_id")
        || policy.get("role") != native.get("role")
    {
        return None;
    }
    Some(policy)
}

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Health, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let mut payload = match state.service().health(&auth).await {
        Ok(payload) => payload,
        Err(error) => return ApiError::from(error).into_response(),
    };

    // Bound the optional lookup, including the streamed body. Native health
    // and identity stay authoritative even when the fallback is unavailable.
    let (Some(upstream), Credentials::Bearer(token)) =
        (state.fallback(), credentials(request.headers()))
    else {
        return json_response(&payload);
    };
    let lookup = policy_health(upstream, token, &payload);
    if let Ok(Some(policy)) = tokio::time::timeout(Duration::from_secs(1), lookup).await {
        for flag in [
            "planner_configures_exploration",
            "allow_planner_adopt",
            "allow_agent_approve_replan",
        ] {
            if policy[flag] == true {
                payload[flag] = Value::Bool(true);
            }
        }
    }
    json_response(&payload)
}
