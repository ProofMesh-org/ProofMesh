//! `GET /api/tasks` — authenticated task catalogue.
//!
//! Credentials are checked before the query string is parsed so anonymous
//! callers get `401` even with a malformed query, matching the Python Host.

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::{TaskNoteQuery, TaskQuery};
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let query = match TaskQuery::parse(
        pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    ) {
        Ok(query) => query,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if query.managed_only && !auth.planner() {
        return ApiError::from(pm_domain::DomainError::Forbidden(
            "planner role required".into(),
        ))
        .into_response();
    }
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASKS)
    {
        return response;
    }
    match state.service().list_tasks(&auth, now, query).await {
        Ok(tasks) => state.traffic.apply(
            request.method(),
            &auth,
            Query::TASKS,
            super::validated_json_response(&serde_json::json!(tasks), request.headers()),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

pub async fn node_detail(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let auth = match state
        .service()
        .authorize(
            credentials(request.headers()),
            ReadRoute::Tasks,
            now_seconds(),
        )
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASK)
    {
        return response;
    }
    match state.service().node_detail(&auth, &task_id, &node_id).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::TASK,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/tasks/{task_id}` — single task overview.
pub async fn overview(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let include_proofs = match query_value(&pairs, "include_proofs") {
        None | Some("1") => true,
        Some("0") => false,
        _ => return ApiError::bad_request("include_proofs must be 0 or 1").into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASK)
    {
        return response;
    }
    match state.service().task_overview(&auth, now, &task_id).await {
        Ok(mut payload) => {
            // The current node projection already excludes proof terms.
            if !include_proofs {
                if let Some(task) = payload.as_object_mut() {
                    task.remove("merged_source");
                }
            }
            state.traffic.apply(
                request.method(),
                &auth,
                Query::TASK,
                super::validated_json_response_ignoring_fields(
                    &payload,
                    &["server_time"],
                    request.headers(),
                ),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/tasks/{task_id}/notes` — task note feed (#416 E).
///
/// Retired contract: the participant role gate lives in `ReadRoute::Tasks`
/// (prover/planner/admin); query bounds are validated by `TaskNoteQuery`.
pub async fn notes(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let query = match TaskNoteQuery::parse(
        pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    ) {
        Ok(query) => query,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state
        .service()
        .task_notes(&auth, now, &task_id, &query)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}
