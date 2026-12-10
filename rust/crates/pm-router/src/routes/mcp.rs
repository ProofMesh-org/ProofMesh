//! Phase 3 MCP JSON-RPC 2.0 (`POST /mcp`) and verification-job REST routes
//! (`POST /api/verification-jobs`, `GET /api/verification-jobs/{job_id}`).
//!
//! `POST /mcp` buffers the request body once so cold-domain tools, unmigrated
//! tools, and `pmx_*` research delegation credentials transparently replay the
//! exact original HTTP request to the Python Host fallback with zero body loss.

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::HOST_VERSION;
use pm_service::mcp::McpOutcome;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::service::{McpAuthOutcome, McpControlService};
use crate::AppState;

/// Body limits aligned with `proofmesh/server.py:1088`.
const MAX_MCP_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_VERIFICATION_JOB_BODY_BYTES: usize = 16 * 1024 * 1024;

fn require_mcp_service(state: &AppState) -> Result<&dyn McpControlService, ApiError> {
    state
        .mcp()
        .ok_or_else(|| ApiError::service_unavailable("mcp_service_not_wired"))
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

fn attach_mcp_headers(response: &mut Response) {
    response.headers_mut().insert(
        HeaderName::from_static("x-proofmesh-version"),
        HeaderValue::from_static(HOST_VERSION),
    );
}

fn mcp_json_response(status: StatusCode, payload: &Value) -> Response {
    let mut response = json_response(payload);
    *response.status_mut() = status;
    attach_mcp_headers(&mut response);
    response
}

fn mcp_parse_error_response() -> Response {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": {
            "code": -32700,
            "message": "Parse error",
        }
    });
    mcp_json_response(StatusCode::BAD_REQUEST, &payload)
}

/// Validates `vj_[0-9a-f]{32}` matching `proofmesh/server.py:719`.
pub(crate) fn is_valid_verification_job_id(job_id: &str) -> bool {
    let Some(hex_part) = job_id.strip_prefix("vj_") else {
        return false;
    };
    hex_part.len() == 32
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// `POST /mcp` (native dispatch + per-tool Python fallback) and `GET /mcp` (`405`).
pub async fn mcp_handler(State(state): State<AppState>, request: Request) -> Response {
    if request.method() == Method::GET || request.method() == Method::HEAD {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }

    let now = now_seconds();
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let session = match mcp
        .authenticate_mcp(credentials(request.headers()), now)
        .await
    {
        Ok(McpAuthOutcome::Session(session)) => session,
        Ok(McpAuthOutcome::FallbackResearchDelegation) => {
            return crate::fallback::proxy(State(state), request).await;
        }
        Err(err) => return ApiError::from(err).into_response(),
    };

    if let Err(err) = check_json_content_type(request.headers()) {
        return err.into_response();
    }

    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_MCP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::payload_too_large("request too large").into_response(),
    };
    let message: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return mcp_parse_error_response(),
    };

    match mcp.dispatch_mcp(&session, &message, now).await {
        McpOutcome::NotificationAccepted => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::ACCEPTED;
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            attach_mcp_headers(&mut response);
            response
        }
        McpOutcome::Reply(payload) => mcp_json_response(StatusCode::OK, &payload),
        McpOutcome::FallbackPython { .. } => {
            let rebuilt = Request::from_parts(parts, Body::from(bytes));
            crate::fallback::proxy(State(state), rebuilt).await
        }
    }
}

/// `POST /api/verification-jobs` -> `202 Accepted` + `Location: /api/verification-jobs/{job_id}`.
pub async fn enqueue_verification_job(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let session = match mcp
        .authenticate_verification_job(credentials(request.headers()), now)
        .await
    {
        Ok(session) => session,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if let Err(err) = check_json_content_type(request.headers()) {
        return err.into_response();
    }
    let bytes =
        match axum::body::to_bytes(request.into_body(), MAX_VERIFICATION_JOB_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(_) => return ApiError::payload_too_large("request too large").into_response(),
        };
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return ApiError::bad_request("invalid JSON body").into_response(),
    };

    match mcp.enqueue_verification_job(&session, &payload, now).await {
        Ok(job) => {
            let mut response = json_response(&job);
            *response.status_mut() = StatusCode::ACCEPTED;
            if let Some(job_id) = job.get("job_id").and_then(Value::as_str) {
                if let Ok(loc) = HeaderValue::from_str(&format!("/api/verification-jobs/{job_id}"))
                {
                    response.headers_mut().insert(header::LOCATION, loc);
                }
            }
            response
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// `GET /api/verification-jobs/{job_id}` -> `200 OK`.
pub async fn get_verification_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let session = match mcp
        .authenticate_verification_job(credentials(request.headers()), now)
        .await
    {
        Ok(session) => session,
        Err(err) => return ApiError::from(err).into_response(),
    };
    if !is_valid_verification_job_id(&job_id) {
        return ApiError::not_found("not found").into_response();
    }
    match mcp.get_verification_job(&session, &job_id, now).await {
        Ok(job) => json_response(&job),
        Err(err) => ApiError::from(err).into_response(),
    }
}
