//! #642: result patrol routes —
//! - `GET /api/patrol/candidates` (queue list, any authenticated role)
//! - `GET /api/patrol/digest` (pending-only reminders, any authenticated role)
//! - `POST /api/patrol/candidates/review` (planner/admin only)
//! - `POST /api/patrol/run` (planner/admin only)
//!
//! Read routes mirror the retired dispatch-queue contract: the query is a
//! strict whitelist and every bound is validated by `PatrolQueueQuery::parse`.
//! The two write routes gate `planner`/`admin` on top of the same read
//! authorization, matching the existing planner write routes' 403 style.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::DomainError;
use pm_service::auth::ReadRoute;
use pm_service::patrol::{PatrolQueueQuery, PatrolReviewInput};
use serde_json::{Map, Value};

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

/// Review bodies are small human notes; the cap is a guard, not a limit.
const MAX_PATROL_BODY_BYTES: usize = 64 * 1024;

/// Strict body-key whitelist for the review route.
const REVIEW_ALLOWED_KEYS: &[&str] = &["task_id", "node_id", "state", "note"];

/// Single-flight guard for `POST /api/patrol/run`: a pass scans every task and
/// upserts every candidate, so concurrent triggers must not stack full-DB
/// scans (#687 review: unthrottled run was flagged as a DoS vector). The flag
/// lives on [`AppState`], never in a process-global static, so parallel router
/// instances and tests do not contend on one lock (#687 review round 2).
struct RunGuard {
    flag: Arc<AtomicBool>,
}

impl RunGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> Result<Self, ApiError> {
        if flag
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "patrol_run_in_flight",
            ));
        }
        Ok(Self { flag: flag.clone() })
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
    }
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

async fn read_json_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    check_json_content_type(request.headers())?;
    let bytes = axum::body::to_bytes(request.into_body(), MAX_PATROL_BODY_BYTES)
        .await
        .map_err(|_| ApiError::payload_too_large("request too large"))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid JSON body"))?;
    let Value::Object(map) = parsed else {
        return Err(ApiError::bad_request("expected JSON object"));
    };
    Ok(map)
}

/// Shared read authorization for the patrol routes. Takes the header map
/// instead of the whole request: `Request<Body>` is `Send` but not `Sync`,
/// so holding `&Request` across an await would make every caller's future
/// non-Send and fail axum's handler bound.
async fn authorize_patrol(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<pm_service::auth::AuthContext, ApiError> {
    let credential = credentials(headers);
    state
        .service()
        .authorize(credential, ReadRoute::PatrolQueue, now)
        .await
        .map_err(ApiError::from)
}

/// `GET /api/patrol/candidates` — the patrol queue, urgency-ordered.
pub async fn candidates(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_patrol(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    // Retired whitelist: any other key or a duplicate is a 400.
    let mut seen = std::collections::BTreeSet::new();
    for (key, _) in &pairs {
        if !seen.insert(key) || !matches!(key.as_str(), "review_state" | "status_class" | "limit") {
            return ApiError::from(DomainError::BadRequest("invalid patrol queue query".into()))
                .into_response();
        }
    }
    let value = |key: &str| query_value(&pairs, key);
    let query =
        match PatrolQueueQuery::parse(value("review_state"), value("status_class"), value("limit"))
        {
            Ok(query) => query,
            Err(error) => return ApiError::from(error).into_response(),
        };
    match state.service().patrol_queue(&auth, &query).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::PATROL_CANDIDATES,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/patrol/digest` — pending-only reminders with counts.
pub async fn digest(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_patrol(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    match state.service().patrol_digest(&auth).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::PATROL_DIGEST,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /api/patrol/candidates/review` — record one human review
/// conclusion. Planner/admin only; everyone else gets 403.
pub async fn review(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_patrol(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = auth.to_planner_actor() {
        return ApiError::from(error).into_response();
    }
    if let Err(error) = super::github::same_origin(&state, &request) {
        return error.into_response();
    }
    let map = match read_json_object(request).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    for key in map.keys() {
        if !REVIEW_ALLOWED_KEYS.contains(&key.as_str()) {
            return ApiError::bad_request(format!("unexpected argument: {key}")).into_response();
        }
    }
    let task_id = match map.get("task_id").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => raw.trim().to_string(),
        Some(_) => return ApiError::bad_request("task_id must not be empty").into_response(),
        None => return ApiError::bad_request("task_id must be a string").into_response(),
    };
    let node_id = match map.get("node_id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(node_id)) => node_id.clone(),
        Some(_) => {
            return ApiError::bad_request("node_id must be a string or null").into_response()
        }
    };
    let state_name = match map.get("state").and_then(Value::as_str) {
        Some(state) => state,
        None => return ApiError::bad_request("state must be a string").into_response(),
    };
    let state_value = match pm_domain::patrol::PatrolReviewState::parse(state_name) {
        Some(state) => state,
        None => {
            return ApiError::bad_request(format!("invalid state: {state_name}")).into_response()
        }
    };
    let note = match map.get("note") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(note)) => note.clone(),
        Some(_) => return ApiError::bad_request("note must be a string or null").into_response(),
    };
    if pm_domain::contains_proofmesh_secret(&note) {
        return ApiError::bad_request("note cannot contain credentials").into_response();
    }
    let input = PatrolReviewInput {
        task_id,
        node_id,
        state: state_value,
        note,
    };
    match state.service().patrol_review(&input, now).await {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /api/patrol/run` — one manual patrol pass. Planner/admin only.
pub async fn run(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_patrol(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = auth.to_planner_actor() {
        return ApiError::from(error).into_response();
    }
    if let Err(error) = super::github::same_origin(&state, &request) {
        return error.into_response();
    }
    // A cross-site form POST cannot set Content-Type, so this also closes the
    // no-preflight CSRF path on the bodyless run route (#687 review).
    if let Err(error) = check_json_content_type(request.headers()) {
        return error.into_response();
    }
    let _guard = match RunGuard::try_acquire(&state.patrol_run_in_flight) {
        Ok(guard) => guard,
        Err(error) => return error.into_response(),
    };
    match state.service().patrol_run(now).await {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}
