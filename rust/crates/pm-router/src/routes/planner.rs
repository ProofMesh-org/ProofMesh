//! Planner control-plane routes:
//! - `POST /api/tasks` (`201 Created`)
//! - `POST /api/tasks/{task_id}/policy` (`200 OK`)
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/{guidance,routing,release}` (`200 OK`)
//! - `GET /api/admin/goldbach/catalogue` (`200 OK`)
//! - `POST /api/admin/goldbach/catalogue` (`201 Created`)
//! - `POST /api/admin/goldbach/catalogue/{task_id}` (`200 OK`)
//! - `GET /api/admin/goldbach`, `GET /api/admin/goldbach/{gap}`, `POST /api/admin/goldbach/report`
//! - `GET /api/tasks/{task_id}/credits`, `GET /api/tasks/{task_id}/certificate`

mod goldbach_legacy;
mod nodes;
mod tasks;

pub use goldbach_legacy::{
    catalogue_create, catalogue_get, catalogue_policy, gateway_gap, gateway_plan, gateway_report,
    task_certificate,
};
pub use nodes::{force_release_node, set_node_guidance, set_node_routing};
pub use tasks::{create_task, task_credits, update_task_policy};

use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use pm_domain::{TaskPolicyMetadata, CATALOGUE_PAUSE_TAG};
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::routes::json_response;
use crate::service::PlannerControlService;
use crate::AppState;

const MAX_PLANNER_BODY_BYTES: usize = 16 * 1024 * 1024;

fn require_planner_service(state: &AppState) -> Result<&dyn PlannerControlService, ApiError> {
    state
        .planner()
        .ok_or_else(|| ApiError::service_unavailable("planner_service_not_wired"))
}

fn check_json_content_type(headers: &HeaderMap) -> Result<(), ApiError> {
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|raw| raw.split(';').next().unwrap_or_default().trim());
    if !media_type.is_some_and(|ct| ct.eq_ignore_ascii_case("application/json")) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/json",
        ));
    }
    Ok(())
}

fn reject_unknown_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_request(format!("unexpected argument: {key}")));
        }
    }
    Ok(())
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ApiError::bad_request(format!("{key} must be a string")))
}

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a string"))),
    }
}

fn optional_string_list(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request(format!("{key} entries must be strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a list"))),
    }
}

fn optional_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a boolean"))),
    }
}

fn optional_i32(map: &Map<String, Value>, key: &str) -> Result<Option<i32>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| ApiError::bad_request(format!("{key} must be an integer"))),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be an integer"))),
    }
}

fn json_status(status: StatusCode, payload: &Value) -> Response {
    let mut response = json_response(payload);
    *response.status_mut() = status;
    response
}

/// Wire format matching `proofmesh/service.py::task_metadata`.
fn task_metadata_json(meta: &TaskPolicyMetadata) -> Value {
    let catalogue_paused = meta.tags.iter().any(|t| t == CATALOGUE_PAUSE_TAG);
    let visible_tags: Vec<&str> = meta
        .tags
        .iter()
        .filter(|t| t.as_str() != CATALOGUE_PAUSE_TAG)
        .map(String::as_str)
        .collect();
    json!({
        "task_id": meta.task_id,
        "module_name": meta.module_name,
        "status": meta.status,
        "backend": meta.backend,
        "owner_planner": meta.owner_planner,
        "co_planners": meta.co_planners,
        "priority": meta.priority,
        "tags": visible_tags,
        "catalogue_paused": catalogue_paused,
        "dispatch_enabled": meta.dispatch_enabled,
    })
}

async fn read_buffered_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    check_json_content_type(request.headers())?;
    let bytes = axum::body::to_bytes(request.into_body(), MAX_PLANNER_BODY_BYTES)
        .await
        .map_err(|_| ApiError::payload_too_large("request too large"))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid JSON body"))?;
    let Value::Object(map) = parsed else {
        return Err(ApiError::bad_request("expected JSON object"));
    };
    Ok(map)
}
