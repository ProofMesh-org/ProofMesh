//! Phase 4 GitHub device-flow routes (`/auth/github/device/*` + the account
//! read segment, #416 E) — ported from the Python `server.py` dispatch
//! (`github_account` branch, @c290de4^).
//!
//! Wire contract (mirrors the old Host exactly):
//! - `POST /auth/github/device/start`  → 200 `{device_code, user_code, expires_in, interval}`
//! - `POST /auth/github/device/poll`   → 200 `{status}` or `{status:"approved", setup_token, device_token_version:1}`
//! - `POST /auth/github/device/activate` → **201**; `{"devices":[...]}` answers the
//!   `issued` map, the single `{"role","name"}` form answers `issued[role]` directly
//! - `POST /auth/github/account`       → 200 read segment (empty-object body);
//!   a non-empty body is a Python `account()` write action (revoke_device /
//!   legacy binding / invite redemption) and is forwarded to the Python Host
//!   fallback instead of being rejected natively (issue #648 review)
//!
//! device/* is anonymous + IP rate-limited (same `InviteAttempts` gate as
//! `/api/invites/redeem`, old `server.py:1039`); activate/account carry a
//! bearer. No secret (setup token, device token, GitHub credentials) is ever
//! logged by these handlers.

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{DeviceActivateSpec, DomainError, GITHUB_SETUP_TOKEN_PREFIX};
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::now_seconds;
use crate::routes::account::allow_attempt;
use crate::routes::json_response;
use crate::AppState;

/// Device payloads are small (≤3 device specs); the limit only fences off
/// accidental megabyte bodies.
const AUTH_JSON_LIMIT: usize = 16 * 1024;

fn rate_limited() -> Response {
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too many invite attempts; try again later",
    )
    .into_response()
}

/// Old Python: `bearer = self.authorization.removeprefix("Bearer ")` — a
/// missing header yields the empty string, which the service rejects with its
/// own 403 (never a router-level 401).
fn bearer_of(request: &Request) -> String {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.strip_prefix("Bearer ").unwrap_or(value).to_string())
        .unwrap_or_default()
}

async fn read_body_json(request: Request) -> Result<Value, ApiError> {
    let bytes = to_bytes(request.into_body(), AUTH_JSON_LIMIT)
        .await
        .map_err(|_| ApiError::payload_too_large("payload_too_large"))?;
    if bytes.is_empty() {
        // Python: an empty body reads as `{}`.
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid_json"))
}

fn created_json<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(payload) => (StatusCode::CREATED, axum::Json(payload)).into_response(),
        Err(error) => ApiError::internal("serialize_payload")
            .with_message(error.to_string())
            .into_response(),
    }
}

/// 200 JSON with the same serialization-fault mapping as [`created_json`] —
/// no `.expect("serializable")` panics on the request path (issue #648
/// review, non-blocking item).
fn ok_json<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::internal("serialize_payload")
            .with_message(error.to_string())
            .into_response(),
    }
}

/// `POST /auth/github/device/start` — anonymous; stateless GitHub proxy.
pub async fn device_start(State(state): State<AppState>, request: Request) -> Response {
    if !allow_attempt(&state, &request) {
        return rate_limited();
    }
    let body = match read_body_json(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    // Python: the body must be a JSON object (the client sends `{}`).
    if !body.is_object() {
        return ApiError::bad_request("expected JSON object").into_response();
    }
    match state.device_flow().device_start().await {
        Ok(outcome) => ok_json(&outcome),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /auth/github/device/poll` — anonymous; device-grant exchange.
pub async fn device_poll(State(state): State<AppState>, request: Request) -> Response {
    if !allow_attempt(&state, &request) {
        return rate_limited();
    }
    let body = match read_body_json(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if !body.is_object() {
        return ApiError::bad_request("expected JSON object").into_response();
    }
    // Python: data.get("device_code") passed through string(); a missing or
    // non-string value fails the same way as an over-long one.
    let Some(device_code) = body.get("device_code").and_then(Value::as_str) else {
        return ApiError::bad_request("invalid device_code (maximum 512 bytes)").into_response();
    };
    match state
        .device_flow()
        .device_poll(device_code, now_seconds())
        .await
    {
        Ok(outcome) => ok_json(&outcome),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /auth/github/device/activate` — setup bearer required (enforced by
/// the service); answers 201 like the Python Host.
pub async fn device_activate(State(state): State<AppState>, request: Request) -> Response {
    if !allow_attempt(&state, &request) {
        return rate_limited();
    }
    let bearer = bearer_of(&request);
    // Python raises PermissionError("device sign-in required") before parsing
    // the device list: an unauthenticated `{}` must answer 403, not the 400
    // shape error (issue #648 review, non-blocking item). The service keeps
    // its own prefix check as defense in depth.
    if !bearer.starts_with(GITHUB_SETUP_TOKEN_PREFIX) {
        return ApiError::from(DomainError::Forbidden("device sign-in required".into()))
            .into_response();
    }
    let body = match read_body_json(request).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if !body.is_object() {
        return ApiError::bad_request("expected JSON object").into_response();
    }
    // Python: `if "devices" in data` switches between the batch and the
    // single-device form (`activate_devices(server, bearer, [data])`).
    let (devices, single_role) = if let Some(array) = body.get("devices") {
        let parsed: Vec<DeviceActivateSpec> = match serde_json::from_value(array.clone()) {
            Ok(parsed) => parsed,
            // Python raises ValueError("expected device name and role") for a
            // non-object item; a non-array "devices" fails the 1..=3 gate.
            Err(_) if !array.is_array() => {
                return ApiError::bad_request("select one to three device roles").into_response();
            }
            Err(_) => {
                return ApiError::bad_request("expected device name and role").into_response();
            }
        };
        (parsed, None)
    } else {
        // Single form. A payload missing `role` is rejected here with 400
        // instead of the Python 403 role-gate message — both fail closed
        // before any write; the client always sends both fields.
        let parsed: DeviceActivateSpec = match serde_json::from_value(body.clone()) {
            Ok(parsed) => parsed,
            Err(_) => {
                return ApiError::bad_request("expected device name and role").into_response();
            }
        };
        let role = parsed.role.clone();
        (vec![parsed], Some(role))
    };
    match state
        .device_flow()
        .device_activate(&bearer, devices, now_seconds())
        .await
    {
        Ok(issued) => match single_role {
            // Batch form answers the whole `issued` map.
            None => created_json(&issued),
            // Single form answers `issued[role]` directly.
            Some(role) => match issued.get(&role) {
                Some(entry) => created_json(entry),
                None => ApiError::internal("issued_missing").into_response(),
            },
        },
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /auth/github/account` — read segment (device-flow cut).
pub async fn account_read(State(state): State<AppState>, request: Request) -> Response {
    if !allow_attempt(&state, &request) {
        return rate_limited();
    }
    let bearer = bearer_of(&request);
    let (parts, body) = request.into_parts();
    let bytes = match to_bytes(body, AUTH_JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::payload_too_large("payload_too_large").into_response(),
    };
    // Python: an empty body reads as `{}`.
    let body_json: Value = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return ApiError::bad_request("invalid_json").into_response(),
        }
    };
    if !body_json.is_object() {
        return ApiError::bad_request("expected JSON object").into_response();
    }
    // Python `account()` treats a non-empty body as a write action
    // (revoke_device / legacy binding / invite redemption). Those belong to
    // the web-flow cut, so forward them to the Python Host fallback instead
    // of answering a native 400: the native rejection blocked the legacy
    // write path in mixed deployments and the client binding wizard (issue
    // #648 review). A pure-native deployment has no upstream and answers the
    // honest 404 route_not_taken_over instead.
    if !body_json
        .as_object()
        .is_some_and(|object| object.is_empty())
    {
        let forwarded = axum::http::Request::from_parts(parts, axum::body::Body::from(bytes));
        return crate::fallback::proxy(State(state), forwarded).await;
    }
    match state
        .device_flow()
        .github_account_read(&bearer, now_seconds())
        .await
    {
        Ok(account) => ok_json(&account),
        Err(error) => ApiError::from(error).into_response(),
    }
}
