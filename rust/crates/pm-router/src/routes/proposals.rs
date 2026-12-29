//! Task replan proposal HTTP routes:
//! - `GET /api/tasks/{task_id}/proposals` (`200 OK`)
//! - `POST /api/tasks/{task_id}/proposals/{proposal_id}/review` (`200 OK` / `503 pending` / `422 Unprocessable Entity`)

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::RejectReplanProposalInput;
use pm_service::auth::{AuthContext, ReadRoute};
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::service::PlannerControlService;
use crate::AppState;

const MAX_REVIEW_BODY_BYTES: usize = 1024 * 1024;

const REVIEW_PROPOSAL_ALLOWED_KEYS: &[&str] =
    &["decision", "review_note", "small_case", "counterexample"];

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

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a string"))),
    }
}

async fn read_buffered_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    check_json_content_type(request.headers())?;
    let bytes = axum::body::to_bytes(request.into_body(), MAX_REVIEW_BODY_BYTES)
        .await
        .map_err(|_| ApiError::payload_too_large("request too large"))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid JSON body"))?;
    let Value::Object(map) = parsed else {
        return Err(ApiError::bad_request("expected JSON object"));
    };
    Ok(map)
}

/// `GET /api/tasks/{task_id}/proposals` — list replan proposals for a task.
pub async fn list(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    if let Err(err) = state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        return ApiError::from(err).into_response();
    }
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(err) => return err.into_response(),
    };
    let status = query_value(&pairs, "status");
    match planner.list_replan_proposals(&task_id, status).await {
        Ok(proposals) => json_response(&json!({
            "task_id": task_id,
            "proposals": proposals,
        })),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `POST /api/tasks/{task_id}/proposals/{proposal_id}/review` — approve or
/// reject a pending replan proposal.
pub async fn review(
    State(state): State<AppState>,
    Path((task_id, proposal_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth: AuthContext = match planner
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
    if let Err(err) = actor.review_member_id() {
        return ApiError::from(err).into_response();
    }
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, REVIEW_PROPOSAL_ALLOWED_KEYS) {
        return err.into_response();
    }
    let decision = match map.get("decision").and_then(Value::as_str) {
        Some(d @ ("approve" | "reject")) => d,
        _ => {
            return ApiError::bad_request("decision must be approve or reject").into_response();
        }
    };
    let review_note = match optional_string(&map, "review_note") {
        Ok(v) => v.unwrap_or_default(),
        Err(err) => return err.into_response(),
    };
    match decision {
        "approve" => {
            let small_case = match optional_string(&map, "small_case") {
                Ok(v) => v.unwrap_or_default(),
                Err(err) => return err.into_response(),
            };
            let counterexample = match optional_string(&map, "counterexample") {
                Ok(v) => v.unwrap_or_default(),
                Err(err) => return err.into_response(),
            };
            if !small_case.trim().is_empty() || !counterexample.trim().is_empty() {
                return ApiError::bad_request(
                    "small_case and counterexample are only supported when rejecting a proposal",
                )
                .into_response();
            }
            match planner
                .approve_replan_proposal(&actor, &task_id, &proposal_id, &review_note, now)
                .await
            {
                Ok(payload) => {
                    let mut response = json_response(&payload);
                    // Existing web clients treat any 2xx as a committed approval.
                    if payload["error_code"] == "REPLAN_VERIFICATION_PENDING" {
                        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                        if let Some(seconds) = payload["retry_after_seconds"].as_u64() {
                            response
                                .headers_mut()
                                .insert(header::RETRY_AFTER, seconds.into());
                        }
                    } else if payload.get("ok").and_then(Value::as_bool) == Some(false) {
                        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
                    }
                    response
                }
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        "reject" => {
            let small_case = match optional_string(&map, "small_case") {
                Ok(v) => v.unwrap_or_default(),
                Err(err) => return err.into_response(),
            };
            let counterexample = match optional_string(&map, "counterexample") {
                Ok(v) => v.unwrap_or_default(),
                Err(err) => return err.into_response(),
            };
            let input = RejectReplanProposalInput {
                proposal_id,
                review_note,
                small_case,
                counterexample,
            };
            match planner
                .reject_replan_proposal(&actor, &task_id, input, now)
                .await
            {
                Ok(result) => json_response(&json!(result)),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => unreachable!(),
    }
}
