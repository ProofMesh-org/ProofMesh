//! Planner task creation, policy, and credits routes:
//! - `POST /api/tasks` (`201 Created`)
//! - `POST /api/tasks/{task_id}/policy` (`200 OK`)
//! - `GET /api/tasks/{task_id}/credits` (`200 OK`)

use std::time::Instant;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use pm_domain::{
    CheckpointEvent, CheckpointOutcome, CreateTaskInput, DomainError, UpdateTaskPolicyInput,
    CHECKPOINT_TARGET,
};
use pm_service::auth::AuthContext;
use pm_service::planner::generate_entity_id;
use serde_json::{json, Map, Value};

use super::{
    json_status, optional_bool, optional_i32, optional_string, optional_string_list,
    read_buffered_object, reject_unknown_keys, require_planner_service, required_string,
    task_metadata_json,
};
use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::{github, json_response};
use crate::AppState;

const CREATE_TASK_ALLOWED_KEYS: &[&str] = &[
    "module_name",
    "frozen_statement",
    "imports",
    "task_id",
    "root_node_id",
    "child_specs",
    "glue_proof",
    "helpers",
    "allowed_imports",
    "shared_prelude",
    "owner_planner",
    "co_planners",
    "priority",
    "tags",
    "dispatch_enabled",
    "glue_helpers",
    "overlay_pins",
    "shared_child_ids",
];

const UPDATE_POLICY_ALLOWED_KEYS: &[&str] = &[
    "priority",
    "tags",
    "co_planners",
    "dispatch_enabled",
    "owner_planner",
    "exploration_enabled",
    "exploration_active_limit",
    "exploration_draft_limit",
    "expected_tags",
    "expected_co_planners",
];

pub(super) async fn handle_create_task_inner(state: AppState, request: Request) -> Response {
    if let Err(err) = github::same_origin(&state, &request) {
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

    let map = match read_buffered_object(request).await {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, CREATE_TASK_ALLOWED_KEYS) {
        return err.into_response();
    }

    let input = match parse_create_task_input(&map, planner.default_backend()) {
        Ok(input) => input,
        Err(err) => return err.into_response(),
    };

    match planner.create_task(&actor, input).await {
        Ok(created) => {
            // Mirror `proofmesh/service.py::create_task` which returns `get_task_overview(task_id)`.
            let payload = match state
                .service()
                .task_overview(&auth, now, &created.task_id)
                .await
            {
                Ok(overview) => overview,
                Err(DomainError::NotFound(_)) | Err(DomainError::ServiceUnavailable(_)) => {
                    task_metadata_json(&created)
                }
                Err(err) => return ApiError::from(err).into_response(),
            };
            json_status(StatusCode::CREATED, &payload)
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

fn parse_create_task_input(
    map: &Map<String, Value>,
    default_backend: &str,
) -> Result<CreateTaskInput, ApiError> {
    if map.get("child_specs").is_some_and(|v| !v.is_null())
        || map.get("glue_proof").is_some_and(|v| !v.is_null())
        || map.get("glue_helpers").is_some_and(|v| !v.is_null())
        || map.get("overlay_pins").is_some_and(|v| !v.is_null())
    {
        return Err(ApiError::bad_request(
            "decomposed or overlay task creation is not supported",
        ));
    }
    match map.get("shared_child_ids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(ids)) if ids.is_empty() => {}
        Some(Value::Array(_)) => {
            return Err(ApiError::bad_request(
                "a new task has no existing nodes to use as shared children",
            ));
        }
        Some(_) => return Err(ApiError::bad_request("shared_child_ids must be a list")),
    }
    match map.get("helpers") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) if text.trim().is_empty() => {}
        Some(Value::String(_)) => {
            return Err(ApiError::bad_request(
                "initial helpers require a glue proof",
            ));
        }
        Some(_) => return Err(ApiError::bad_request("helpers must be a string")),
    }

    let module_name = required_string(map, "module_name")?;
    let frozen_statement = required_string(map, "frozen_statement")?;
    let task_id = match optional_string(map, "task_id")? {
        Some(id) => id,
        None => generate_entity_id("task").map_err(ApiError::from)?,
    };
    let root_node_id = match optional_string(map, "root_node_id")? {
        Some(id) => id,
        None => generate_entity_id("root").map_err(ApiError::from)?,
    };
    let priority = match map.get("priority") {
        None => 10,
        Some(Value::Null) => {
            return Err(ApiError::bad_request(
                "priority must be an integer from 1 to 100",
            ))
        }
        Some(Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| ApiError::bad_request("priority must be an integer from 1 to 100"))?,
        Some(_) => {
            return Err(ApiError::bad_request(
                "priority must be an integer from 1 to 100",
            ))
        }
    };
    let dispatch_enabled = match map.get("dispatch_enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ApiError::bad_request("dispatch_enabled must be a boolean")),
    };

    Ok(CreateTaskInput {
        task_id,
        root_node_id,
        module_name,
        frozen_statement,
        imports: optional_string_list(map, "imports")?.unwrap_or_default(),
        backend: default_backend.to_string(),
        allowed_imports: optional_string_list(map, "allowed_imports")?,
        shared_prelude: optional_string(map, "shared_prelude")?.unwrap_or_default(),
        owner_planner: optional_string(map, "owner_planner")?,
        co_planners: optional_string_list(map, "co_planners")?.unwrap_or_default(),
        priority,
        tags: optional_string_list(map, "tags")?.unwrap_or_default(),
        dispatch_enabled,
    })
}

/// `POST /api/tasks` -> `201 Created`.
pub async fn create_task(State(state): State<AppState>, request: Request) -> Response {
    handle_create_task_inner(state, request).await
}

/// `POST /api/tasks/{task_id}/policy` -> `200 OK`.
pub async fn update_task_policy(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    if let Err(err) = github::same_origin(&state, &request) {
        return err.into_response();
    }
    let started = Instant::now();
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
    if let Err(err) = reject_unknown_keys(&map, UPDATE_POLICY_ALLOWED_KEYS) {
        return err.into_response();
    }
    if [
        "exploration_enabled",
        "exploration_active_limit",
        "exploration_draft_limit",
    ]
    .iter()
    .any(|key| map.get(*key).is_some_and(|v| !v.is_null()))
    {
        // Reject the entire update before applying any accompanying native fields.
        return ApiError::not_implemented("exploration_policy_unsupported")
            .with_message("Exploration settings are not supported")
            .into_response();
    }

    let owner_planner = match map.get("owner_planner") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => {
            return ApiError::bad_request("owner_planner must be a string or null").into_response()
        }
    };
    let expected_tags = match map.get("expected_tags") {
        None => None,
        Some(Value::Array(items)) => match items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request("expected_tags entries must be strings"))
            })
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(list) => Some(list),
            Err(err) => return err.into_response(),
        },
        Some(_) => {
            return ApiError::bad_request("expected_tags requires a tag update").into_response();
        }
    };
    if map.get("expected_co_planners").is_some_and(Value::is_null) {
        return ApiError::bad_request("expected_co_planners must be a list").into_response();
    }

    let input = match (|| -> Result<UpdateTaskPolicyInput, ApiError> {
        Ok(UpdateTaskPolicyInput {
            task_id,
            priority: optional_i32(&map, "priority")?,
            tags: optional_string_list(&map, "tags")?,
            expected_tags,
            co_planners: optional_string_list(&map, "co_planners")?,
            expected_co_planners: optional_string_list(&map, "expected_co_planners")?,
            dispatch_enabled: optional_bool(&map, "dispatch_enabled")?,
            owner_planner,
        })
    })() {
        Ok(input) => input,
        Err(err) => return err.into_response(),
    };

    let task_id_for_log = input.task_id.clone();
    match planner.update_task_policy(&actor, input).await {
        Ok(updated) => {
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let ev = CheckpointEvent::new(
                    "router",
                    "planner_policy",
                    "planner.policy_or_notice.done",
                )
                .outcome(CheckpointOutcome::Ok)
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .task_id(Some(task_id_for_log.as_str()))
                .member_id(actor.member_id.as_deref())
                .detail_kv("action", json!("update_task_policy"))
                .detail_kv("route", json!("native"));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            json_response(&task_metadata_json(&updated))
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/tasks/{task_id}/credits` -> `200 OK` (any authenticated role).
pub async fn task_credits(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        return ApiError::from(err).into_response();
    }
    match planner.task_credits(&task_id).await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}
