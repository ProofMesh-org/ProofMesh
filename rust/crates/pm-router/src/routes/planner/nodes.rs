//! Planner node-level control routes:
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/guidance` (`200 OK`)
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/routing` (`200 OK`)
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/release` (`200 OK`)

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::SetNodeRoutingInput;
use serde_json::{json, Map, Value};

use super::{
    optional_string, read_buffered_object, reject_unknown_keys, require_planner_service,
    required_string,
};
use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::{github, json_response};
use crate::AppState;

/// `POST /api/tasks/{task_id}/nodes/{node_id}/guidance` -> `200 OK`.
pub async fn set_node_guidance(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err(err) = github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let actor = match auth.to_planner_actor() {
        Ok(actor) => actor,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, &["guidance", "expected"]) {
        return err.into_response();
    }
    let guidance = match required_string(&map, "guidance") {
        Ok(g) => g,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    let expected = match map
        .get("expected")
        .cloned()
        .map(serde_json::from_value::<pm_domain::GuidanceBaseline>)
        .transpose()
    {
        Ok(value) => value,
        Err(_) => return ApiError::bad_request("invalid guidance baseline").into_response(),
    };
    match planner
        .set_node_guidance(&actor, &node_id, &guidance, expected.as_ref())
        .await
    {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}

fn parse_optional_tier_patch(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, ApiError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.is_empty() => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(ApiError::bad_request(format!(
            "{key} must be a string or null"
        ))),
    }
}

/// `POST /api/tasks/{task_id}/nodes/{node_id}/routing` -> `200 OK`.
pub async fn set_node_routing(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err(err) = github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let actor = match auth.to_planner_actor() {
        Ok(actor) => actor,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, &["difficulty", "min_tier", "preferred_tier"]) {
        return err.into_response();
    }
    let input = match (|| -> Result<SetNodeRoutingInput, ApiError> {
        Ok(SetNodeRoutingInput {
            node_id: node_id.clone(),
            difficulty: optional_string(&map, "difficulty")?,
            min_tier: parse_optional_tier_patch(&map, "min_tier")?,
            preferred_tier: parse_optional_tier_patch(&map, "preferred_tier")?,
        })
    })() {
        Ok(input) => input,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    match planner.set_node_routing(&actor, input).await {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `POST /api/tasks/{task_id}/nodes/{node_id}/release` -> `200 OK`.
pub async fn force_release_node(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err(err) = github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now)
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let actor = match auth.to_planner_actor() {
        Ok(actor) => actor,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let browser = request.headers().contains_key(axum::http::header::ORIGIN);
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, &["reason", "expected_lease_epoch"]) {
        return err.into_response();
    }
    let reason = match optional_string(&map, "reason") {
        Ok(r) => r.unwrap_or_default(),
        Err(err) => return err.into_response(),
    };
    let expected = match pm_service::planner::expected_release_epoch(
        map.get("expected_lease_epoch"),
        browser || reason == "workbench_force_release",
    ) {
        Ok(epoch) => epoch,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    match planner
        .force_release_node(&actor, &node_id, &reason, expected, now)
        .await
    {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}
