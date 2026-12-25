//! `POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample` (`C-012` / `C-064`).

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::ReviewCountCounterexampleRequest;
use serde_json::{json, Map, Value};

use super::{read_buffered_object, reject_unknown_keys, require_planner_service, required_string};
use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::AppState;

fn required_i64(map: &Map<String, Value>, key: &str) -> Result<i64, ApiError> {
    map.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiError::bad_request(format!("{key} must be an integer")))
}

/// `POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample` -> `200 OK`.
pub async fn review_count_counterexample(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err(err) = crate::routes::github::same_origin(&state, &request) {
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
    let req = match (|| -> Result<ReviewCountCounterexampleRequest, ApiError> {
        reject_unknown_keys(&map, &["failure_id", "decision", "review_note"])?;
        let failure_id = required_i64(&map, "failure_id")?;
        if failure_id <= 0 {
            return Err(ApiError::bad_request(
                "failure_id must be a positive integer",
            ));
        }
        let decision = required_string(&map, "decision")?;
        let confirm = match decision.as_str() {
            "confirm" => true,
            "dismiss" => false,
            _ => return Err(ApiError::bad_request("decision must be confirm or dismiss")),
        };
        let review_note = required_string(&map, "review_note")?;
        let trimmed = review_note.trim();
        if trimmed.is_empty() || trimmed.len() > 2048 {
            return Err(ApiError::bad_request(
                "review_note must be non-empty and at most 2048 bytes",
            ));
        }
        Ok(ReviewCountCounterexampleRequest {
            node_id: node_id.clone(),
            failure_id,
            confirm,
            review_note: trimmed.to_string(),
            now,
        })
    })() {
        Ok(req) => req,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    match planner.review_count_counterexample(&actor, &req).await {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}
