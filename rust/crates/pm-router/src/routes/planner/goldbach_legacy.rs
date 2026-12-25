//! Legacy Goldbach catalogue, submission-gateway, credits, and certificate routes:
//! - `GET /api/admin/goldbach/catalogue` (`200 OK`)
//! - `POST /api/admin/goldbach/catalogue` (`201 Created`)
//! - `POST /api/admin/goldbach/catalogue/{task_id}` (`200 OK`)
//! - `GET /api/admin/goldbach` (`200 OK`)
//! - `GET /api/admin/goldbach/{gap}` (`200 OK`)
//! - `POST /api/admin/goldbach/report` (`200 OK`)
//! - `GET /api/tasks/{task_id}/credits` (`200 OK`)
//! - `GET /api/tasks/{task_id}/certificate` (`200 OK`)

use std::collections::BTreeSet;
use std::time::Instant;

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::{
    is_goldbach_gap_id, CheckpointEvent, CheckpointOutcome, UpdateTaskPolicyInput,
    CHECKPOINT_TARGET,
};
use serde_json::{json, Value};

use super::{
    read_buffered_object, reject_unknown_keys, require_planner_service, task_metadata_json,
};
use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs};
use crate::routes::{github, json_response};
use crate::AppState;

const CATALOGUE_POLICY_ALLOWED_KEYS: &[&str] =
    &["catalogue_paused", "priority", "tags", "expected_tags"];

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
    super::tasks::handle_create_task_inner(state, request).await
}

/// `POST /api/admin/goldbach/catalogue/{task_id}` -> `200 OK` (planner, admin, or Host token).
pub async fn catalogue_policy(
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
    if !is_goldbach_gap_id(&task_id) {
        return ApiError::not_found("not found").into_response();
    }
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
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
    if let Err(err) = github::same_origin(&state, &request) {
        return err.into_response();
    }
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
    let map = match read_buffered_object(request).await {
        Ok(map) => map,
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
