//! Planner control-plane routes:
//! - `POST /api/tasks` (`201 Created`)
//! - `POST /api/tasks/{task_id}/policy` (`200 OK`)
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/{guidance,routing,release}` (`200 OK`)
//! - `GET /api/admin/goldbach/catalogue` (`200 OK`)
//! - `POST /api/admin/goldbach/catalogue` (`201 Created`)
//! - `POST /api/admin/goldbach/catalogue/{task_id}` (`200 OK`)
//!
//! Requests carrying Python-only features (such as Lean L1 decomposed task
//! creation with `child_specs`/`glue_proof`/`shared_prelude`/`overlay_pins`, or
//! `exploration_*` task policy fields) transparently replay their buffered body
//! to the Python Host fallback when configured.

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{
    is_goldbach_gap_id, CheckpointEvent, CheckpointOutcome, CreateTaskInput, DomainError,
    SetNodeRoutingInput, TaskPolicyMetadata, UpdateTaskPolicyInput, CATALOGUE_PAUSE_TAG,
    CHECKPOINT_TARGET,
};
use pm_service::auth::AuthContext;
use pm_service::planner::generate_entity_id;
use serde_json::{json, Map, Value};
use std::time::Instant;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs};
use crate::routes::json_response;
use crate::service::PlannerControlService;
use crate::AppState;
use std::collections::BTreeSet;

const MAX_PLANNER_BODY_BYTES: usize = 16 * 1024 * 1024;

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
    "catalogue_paused",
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
    "catalogue_paused",
    "expected_tags",
];

const CATALOGUE_POLICY_ALLOWED_KEYS: &[&str] =
    &["catalogue_paused", "priority", "tags", "expected_tags"];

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

fn create_task_needs_python_fallback(map: &Map<String, Value>) -> bool {
    let non_null = |key: &str| map.get(key).is_some_and(|v| !v.is_null());
    let non_empty_str = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    let non_empty_arr = |key: &str| {
        map.get(key)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    };
    non_null("child_specs")
        || non_null("glue_proof")
        || non_null("glue_helpers")
        || non_null("overlay_pins")
        || non_empty_str("helpers")
        || non_empty_str("shared_prelude")
        || non_empty_arr("shared_child_ids")
}

fn update_policy_needs_python_fallback(map: &Map<String, Value>) -> bool {
    [
        "exploration_enabled",
        "exploration_active_limit",
        "exploration_draft_limit",
    ]
    .iter()
    .any(|key| map.get(*key).is_some_and(|v| !v.is_null()))
}

async fn read_buffered_object(
    request: Request,
) -> Result<
    (
        axum::http::request::Parts,
        axum::body::Bytes,
        Map<String, Value>,
    ),
    ApiError,
> {
    check_json_content_type(request.headers())?;
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_PLANNER_BODY_BYTES)
        .await
        .map_err(|_| ApiError::payload_too_large("request too large"))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid JSON body"))?;
    let Value::Object(map) = parsed else {
        return Err(ApiError::bad_request("expected JSON object"));
    };
    Ok((parts, bytes, map))
}

async fn handle_create_task_inner(state: AppState, request: Request) -> Response {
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

    let (parts, bytes, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, CREATE_TASK_ALLOWED_KEYS) {
        return err.into_response();
    }
    if create_task_needs_python_fallback(&map) && state.fallback().is_some() {
        let rebuilt = Request::from_parts(parts, Body::from(bytes));
        return crate::fallback::proxy(State(state), rebuilt).await;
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
            "decomposed or overlay task creation requires Python fallback upstream",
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
        catalogue_paused: optional_bool(map, "catalogue_paused")?,
    })
}

/// `POST /api/tasks` -> `201 Created`.
pub async fn create_task(State(state): State<AppState>, request: Request) -> Response {
    handle_create_task_inner(state, request).await
}

/// `GET /api/admin/goldbach/catalogue` -> `200 OK` (planner, admin, or Host token).
pub async fn catalogue_get(State(state): State<AppState>, request: Request) -> Response {
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if auth.instance_enabled.is_some() || !auth.planner() {
        return ApiError::forbidden("planner role required").into_response();
    }
    match planner.goldbach_catalogue().await {
        Ok(catalogue) => json_response(&json!(catalogue)),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `POST /api/admin/goldbach/catalogue` -> `201 Created` (planner, admin, or Host token).
pub async fn catalogue_create(State(state): State<AppState>, request: Request) -> Response {
    handle_create_task_inner(state, request).await
}

/// `POST /api/tasks/{task_id}/policy` -> `200 OK`.
pub async fn update_task_policy(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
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
    let (parts, bytes, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, UPDATE_POLICY_ALLOWED_KEYS) {
        return err.into_response();
    }
    if update_policy_needs_python_fallback(&map) {
        // Reject the entire update before applying any accompanying native fields.
        if state.fallback().is_none() {
            return ApiError::not_implemented("exploration_policy_unsupported")
                .with_message("Exploration settings require a configured Python Host fallback")
                .into_response();
        }
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ev =
                CheckpointEvent::new("router", "planner_policy", "planner.policy_or_notice.done")
                    .outcome(CheckpointOutcome::Fallback)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .task_id(Some(task_id.as_str()))
                    .member_id(actor.member_id.as_deref())
                    .detail_kv("action", json!("update_task_policy"))
                    .detail_kv("route", json!("fallback"));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        let rebuilt = Request::from_parts(parts, Body::from(bytes));
        return crate::fallback::proxy(State(state), rebuilt).await;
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

    let input = match (|| -> Result<UpdateTaskPolicyInput, ApiError> {
        Ok(UpdateTaskPolicyInput {
            task_id,
            priority: optional_i32(&map, "priority")?,
            tags: optional_string_list(&map, "tags")?,
            expected_tags,
            catalogue_paused: optional_bool(&map, "catalogue_paused")?,
            co_planners: optional_string_list(&map, "co_planners")?,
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

/// `POST /api/admin/goldbach/catalogue/{task_id}` -> `200 OK` (planner, admin, or Host token).
pub async fn catalogue_policy(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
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
    if !is_goldbach_gap_id(&task_id) {
        return ApiError::not_found("not found").into_response();
    }
    let (_, _, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, CATALOGUE_POLICY_ALLOWED_KEYS) {
        return err.into_response();
    }
    let Some(catalogue_paused) = map.get("catalogue_paused").and_then(Value::as_bool) else {
        return ApiError::bad_request("expected a boolean catalogue_paused").into_response();
    };
    let priority = match map.get("priority") {
        None => None,
        Some(Value::Number(n)) => match n.as_i64().and_then(|v| i32::try_from(v).ok()) {
            Some(v) => Some(v),
            None => return ApiError::bad_request("expected an integer priority").into_response(),
        },
        Some(_) => return ApiError::bad_request("expected an integer priority").into_response(),
    };
    let tags = match map.get("tags") {
        None => None,
        Some(Value::Array(items)) => match items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request("expected a list of tags"))
            })
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(list) => Some(list),
            Err(err) => return err.into_response(),
        },
        Some(_) => return ApiError::bad_request("expected a list of tags").into_response(),
    };
    let expected_tags = match map.get("expected_tags") {
        None => None,
        Some(Value::Array(items)) => match items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request("expected_tags requires a tag update"))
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

    let input = UpdateTaskPolicyInput {
        task_id,
        priority,
        tags,
        expected_tags,
        catalogue_paused: Some(catalogue_paused),
        co_planners: None,
        dispatch_enabled: None,
        owner_planner: None,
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
                .detail_kv("action", json!("catalogue_policy"))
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

/// `POST /api/tasks/{task_id}/nodes/{node_id}/guidance` -> `200 OK`.
pub async fn set_node_guidance(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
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
    let (_, _, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, &["guidance"]) {
        return err.into_response();
    }
    let guidance = match required_string(&map, "guidance") {
        Ok(g) => g,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    match planner.set_node_guidance(&actor, &node_id, &guidance).await {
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
    let (_, _, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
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
    let (_, _, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = reject_unknown_keys(&map, &["reason"]) {
        return err.into_response();
    }
    let reason = match optional_string(&map, "reason") {
        Ok(r) => r.unwrap_or_default(),
        Err(err) => return err.into_response(),
    };
    if let Err(err) = planner.verify_node_in_task(&task_id, &node_id).await {
        return ApiError::from(err).into_response();
    }
    match planner
        .force_release_node(&actor, &node_id, &reason, now)
        .await
    {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/admin/goldbach` -> `200 OK` (admin or Host token; #416 A).
///
/// Submission-gateway plan view: the goldbach operator controls plus the lean
/// tasks eligible for submission, mirroring the retired `server.py` route.
pub async fn gateway_plan(State(state): State<AppState>, request: Request) -> Response {
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if auth.instance_enabled.is_some() || !auth.planner() {
        return ApiError::forbidden("planner role required").into_response();
    }
    match planner.goldbach_plan().await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/admin/goldbach/{gap}` -> `200 OK` (admin or Host token; #416 A).
///
/// Submission-gateway detail view. Query validation mirrors the retired
/// `server.py` route: no query is fine, anything else must be exactly one
/// `submit_format` in the known set, otherwise 400.
pub async fn gateway_gap(
    State(state): State<AppState>,
    Path(gap): Path<String>,
    request: Request,
) -> Response {
    if !pm_domain::is_goldbach_gap_id(&gap) {
        return ApiError::bad_request("invalid gap id").into_response();
    }
    let submit_format = match parse_pairs(request.uri()) {
        Ok(pairs) if pairs.is_empty() => None,
        Ok(pairs) => {
            let keys: BTreeSet<&str> = pairs.iter().map(|(key, _)| key.as_str()).collect();
            let formats: Vec<String> = pairs
                .iter()
                .filter(|(key, _)| key == "submit_format")
                .map(|(_, value)| value.clone())
                .collect();
            if keys.len() != 1
                || !keys.contains("submit_format")
                || formats.len() != 1
                || !matches!(formats[0].as_str(), "source" | "kproof")
            {
                return ApiError::bad_request("invalid Goldbach submission format query")
                    .into_response();
            }
            Some(formats.into_iter().next().expect("single format"))
        }
        Err(err) => return err.into_response(),
    };
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if auth.instance_enabled.is_some() || !auth.planner() {
        return ApiError::forbidden("planner role required").into_response();
    }
    match planner.goldbach_gap(&gap, submit_format.as_deref()).await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `POST /api/admin/goldbach/report` -> `200 OK` (admin or Host token; #416 A).
///
/// Submission-gateway report intake: validates the payload against the retired
/// `goldbach_host.gateway_report` contract and keeps the normalized report,
/// mirroring the retired Host's `admin_settings.gateway_report` slot.
pub async fn gateway_report(State(state): State<AppState>, request: Request) -> Response {
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if auth.instance_enabled.is_some() || !auth.planner() {
        return ApiError::forbidden("planner role required").into_response();
    }
    let (_parts, _bytes, map) = match read_buffered_object(request).await {
        Ok(tuple) => tuple,
        Err(err) => return err.into_response(),
    };
    match planner.goldbach_report(Value::Object(map)).await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/tasks/{task_id}/credits` -> `200 OK` (any authenticated role; #416 A).
///
/// Submission-gateway credits view: the retired route admitted every
/// authenticated role, so anonymous is the only rejection at this layer.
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
    match planner.goldbach_credits(&task_id).await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/tasks/{task_id}/certificate` -> `200 OK` (admin or planner; #416 A).
///
/// Certificate queue view. Query parity with the retired route: no query at
/// all, or exactly one `download=1`; anything else is 400. Role and named
/// planner membership are enforced inside the service (retired `_task`).
pub async fn task_certificate(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let planner = match require_planner_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let auth = match planner
        .authenticate(credentials(request.headers()), now_seconds())
        .await
    {
        Ok(auth) => auth,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if auth.instance_enabled.is_some() {
        return ApiError::forbidden("planner role required").into_response();
    }
    let download = match parse_pairs(request.uri()) {
        Ok(pairs) if pairs.is_empty() => false,
        Ok(pairs) if pairs.len() == 1 && pairs[0].0 == "download" && pairs[0].1 == "1" => true,
        Ok(_) => return ApiError::bad_request("invalid certificate query").into_response(),
        Err(err) => return err.into_response(),
    };
    let viewer = pm_domain::CertificateViewer {
        role_allowed: matches!(
            auth.primary_role.as_deref(),
            Some("admin") | Some("planner")
        ),
        is_admin: auth.primary_role.as_deref() == Some("admin"),
        member_id: auth.member_id.clone(),
    };
    match planner
        .goldbach_certificate(&task_id, download, &viewer)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_create_rejects_mistyped_decomposition_fields() {
        let body = json!({
            "module_name": "Fixture",
            "frozen_statement": "fixture",
            "helpers": "",
            "shared_child_ids": []
        });
        assert!(parse_create_task_input(body.as_object().unwrap(), "lean").is_ok());

        let statuses = [
            ("helpers", json!(["helper"])),
            ("shared_child_ids", json!("child")),
        ]
        .map(|(key, value)| {
            let mut invalid = body.clone();
            invalid[key] = value;
            parse_create_task_input(invalid.as_object().unwrap(), "lean")
                .err()
                .map(|err| err.into_response().status())
        });
        assert_eq!(statuses, [Some(StatusCode::BAD_REQUEST); 2]);
    }
}
