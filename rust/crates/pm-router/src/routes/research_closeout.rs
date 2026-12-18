//! #725 B-batch E1 (#826, #833): server-side closeout delivery ledger routes.
//!
//! - `GET  /api/research/closeout/deliveries` (planner/admin: task scope;
//!   other members: only their own receipts; keyset-paginated & rate-limited)
//! - `POST /api/research/closeout/deliveries` (record a delivery receipt;
//!   enforces `same_origin` for browser cookie sessions)
//! - `GET  /api/research/closeout/delivery-blocker` (advisory dedup preview;
//!   accepts `direction` and/or `direction_sha256`; rate-limited)
//! - `POST /api/research/closeout/delivery-blocker` (same read-only preview for
//!   long directions that would exceed proxy URL length limits; rate-limited)
//! - `POST /api/research/closeout/deliveries/decision` (authorized review,
//!   dispute resolution, or author retraction; enforces `same_origin`)

use std::collections::BTreeSet;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use pm_domain::research_closeout::{
    CloseoutDeliveryBlockerQuery, CloseoutDeliveryDecision, CloseoutDeliveryListQuery,
    CloseoutDeliverySubmission,
};
use pm_service::auth::{AuthContext, ReadRoute};

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

const MAX_BODY_BYTES: usize = 64 * 1024;

pub(super) async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<AuthContext, ApiError> {
    let credential = credentials(headers);
    state
        .service()
        .authorize(credential, ReadRoute::ResearchCloseout, now)
        .await
        .map_err(ApiError::from)
}

pub(super) async fn read_json(body: axum::body::Body) -> Result<Vec<u8>, ApiError> {
    axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| ApiError::payload_too_large("request too large"))
}

pub(super) fn require_json_content_type(headers: &HeaderMap) -> Result<(), ApiError> {
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|raw| raw.split(';').next().unwrap_or_default().trim());
    if !media_type.is_some_and(|ct| ct.eq_ignore_ascii_case("application/json")) {
        return Err(ApiError::new(
            axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/json",
        ));
    }
    Ok(())
}

pub(super) fn bounded_query(pairs: &[(String, String)], allowed: &[&str]) -> Result<(), ApiError> {
    let mut seen = BTreeSet::new();
    for (key, _) in pairs {
        if !seen.insert(key) || !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_request("invalid closeout query"));
        }
    }
    Ok(())
}

pub(super) fn parse_optional_i64(
    pairs: &[(String, String)],
    key: &str,
) -> Result<Option<i64>, ApiError> {
    match query_value(pairs, key) {
        None | Some("") => Ok(None),
        Some(raw) => raw
            .parse::<i64>()
            .map(Some)
            .map_err(|_| ApiError::bad_request(format!("{key} must be an integer"))),
    }
}

/// `POST /api/research/closeout/deliveries`
pub async fn record_delivery(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = super::github::same_origin(&state, &request) {
        return error.into_response();
    }
    if let Err(error) = require_json_content_type(request.headers()) {
        return error.into_response();
    }
    let bytes = match read_json(request.into_body()).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let input: CloseoutDeliverySubmission = match serde_json::from_slice(&bytes) {
        Ok(input) => input,
        Err(_) => return ApiError::bad_request("invalid delivery body").into_response(),
    };
    match state
        .service()
        .research_closeout_record_delivery(&auth, &input, now)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/research/closeout/deliveries?project_id=..&task_id=..[&after_delivery_id=..&limit=..]`
pub async fn list_deliveries(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = bounded_query(
        &pairs,
        &["project_id", "task_id", "after_delivery_id", "limit"],
    ) {
        return error.into_response();
    }
    let after_delivery_id = match parse_optional_i64(&pairs, "after_delivery_id") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let query = CloseoutDeliveryListQuery {
        project_id: query_value(&pairs, "project_id")
            .unwrap_or_default()
            .to_string(),
        task_id: query_value(&pairs, "task_id")
            .unwrap_or_default()
            .to_string(),
        after_delivery_id,
        limit,
    };
    match state
        .service()
        .research_closeout_list_deliveries(&auth, &query)
        .await
    {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::RESEARCH_CLOSEOUT_DELIVERIES,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/research/closeout/delivery-blocker?...`
pub async fn delivery_blocker(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = bounded_query(
        &pairs,
        &[
            "project_id",
            "task_id",
            "target_version",
            "direction",
            "direction_sha256",
            "input_fingerprint",
            "attempt_purpose",
            "work_id",
        ],
    ) {
        return error.into_response();
    }
    let target_version =
        match query_value(&pairs, "target_version").and_then(|raw| raw.parse::<u64>().ok()) {
            Some(version) => version,
            None => {
                return ApiError::bad_request("target_version must be an unsigned integer")
                    .into_response()
            }
        };
    let work_id = match query_value(&pairs, "work_id") {
        None | Some("") => None,
        Some(raw) => match raw.parse::<u64>() {
            Ok(work) => Some(work),
            Err(_) => {
                return ApiError::bad_request("work_id must be an unsigned integer").into_response()
            }
        },
    };
    let query = CloseoutDeliveryBlockerQuery {
        project_id: query_value(&pairs, "project_id")
            .unwrap_or_default()
            .to_string(),
        task_id: query_value(&pairs, "task_id")
            .unwrap_or_default()
            .to_string(),
        target_version,
        direction: query_value(&pairs, "direction").map(str::to_string),
        direction_sha256: query_value(&pairs, "direction_sha256").map(str::to_string),
        input_fingerprint: query_value(&pairs, "input_fingerprint")
            .unwrap_or_default()
            .to_string(),
        attempt_purpose: query_value(&pairs, "attempt_purpose")
            .unwrap_or_default()
            .to_string(),
        work_id,
    };
    match state
        .service()
        .research_closeout_delivery_blocker(&auth, &query)
        .await
    {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::RESEARCH_CLOSEOUT_BLOCKER,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /api/research/closeout/delivery-blocker` (read-only preview over JSON
/// body for long directions exceeding URL limits).
pub async fn delivery_blocker_post(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = super::github::same_origin(&state, &request) {
        return error.into_response();
    }
    if let Err(error) = require_json_content_type(request.headers()) {
        return error.into_response();
    }
    let method = request.method().clone();
    let bytes = match read_json(request.into_body()).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let query: CloseoutDeliveryBlockerQuery = match serde_json::from_slice(&bytes) {
        Ok(query) => query,
        Err(_) => return ApiError::bad_request("invalid delivery-blocker body").into_response(),
    };
    match state
        .service()
        .research_closeout_delivery_blocker(&auth, &query)
        .await
    {
        Ok(payload) => state.traffic.apply(
            &method,
            &auth,
            Query::RESEARCH_CLOSEOUT_BLOCKER,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /api/research/closeout/deliveries/decision`
pub async fn decide_delivery(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = super::github::same_origin(&state, &request) {
        return error.into_response();
    }
    if let Err(error) = require_json_content_type(request.headers()) {
        return error.into_response();
    }
    let bytes = match read_json(request.into_body()).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let input: CloseoutDeliveryDecision = match serde_json::from_slice(&bytes) {
        Ok(input) => input,
        Err(_) => return ApiError::bad_request("invalid decision body").into_response(),
    };
    match state
        .service()
        .research_closeout_decide_delivery(&auth, &input, now)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}
