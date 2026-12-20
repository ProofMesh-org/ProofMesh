//! Phase 3 MCP JSON-RPC 2.0 (`POST /mcp`) and verification-job REST routes
//! (`POST /api/verification-jobs`, `GET /api/verification-jobs/{job_id}`).

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{CheckpointEvent, CheckpointOutcome, DomainError, CHECKPOINT_TARGET, HOST_VERSION};
use pm_service::auth::ReadRoute;
use pm_service::mcp::McpOutcome;
use serde_json::{json, Value};
use std::time::Instant;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs};
use crate::routes::json_response;
use crate::service::McpControlService;
use crate::traffic::Query;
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

/// `POST /mcp` (native dispatch) and `GET /mcp` (`405`).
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
        return crate::route_not_taken_over();
    }

    let started = Instant::now();
    let now = now_seconds();
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let session = match mcp
        .authenticate_mcp(credentials(request.headers()), now)
        .await
    {
        Ok(session) => session,
        Err(err) => return ApiError::from(err).into_response(),
    };

    if let Err(err) = check_json_content_type(request.headers()) {
        return err.into_response();
    }

    let bytes = match axum::body::to_bytes(request.into_body(), MAX_MCP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::payload_too_large("request too large").into_response(),
    };
    let message: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return mcp_parse_error_response(),
    };

    let rpc_method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_name = message
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let tool_view = message
        .get("params")
        .and_then(|p| p.get("arguments"))
        .and_then(|a| a.get("view"))
        .and_then(Value::as_str);

    let query = Query::mcp(&rpc_method, tool_name.as_deref(), tool_view);
    let response = match mcp.dispatch_mcp(&session, &message, now).await {
        McpOutcome::NotificationAccepted => {
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let ev = CheckpointEvent::new("router", "prover_mcp", "mcp.dispatch.route")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .member_id(session.auth.member_id.as_deref())
                    .detail_kv("route", json!("native_notification"))
                    .detail_kv("rpc_method", json!(rpc_method));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::ACCEPTED;
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            attach_mcp_headers(&mut response);
            response
        }
        McpOutcome::Reply(mut payload) => {
            if let Some(result) = payload.get_mut("result").and_then(Value::as_object_mut) {
                if let Some(feed) =
                    super::pending_broadcasts(&state, session.notice_recipient(), now).await
                {
                    let meta = result.entry("_meta").or_insert_with(|| json!({}));
                    if let Some(fields) = meta.as_object_mut() {
                        fields.insert("proofmesh/broadcasts".into(), feed);
                    }
                }
            }
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let is_err = payload.get("error").is_some()
                    || payload
                        .get("result")
                        .and_then(|r| r.get("isError"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let ev = CheckpointEvent::new("router", "prover_mcp", "mcp.dispatch.route")
                    .outcome(if is_err {
                        CheckpointOutcome::Error
                    } else {
                        CheckpointOutcome::Ok
                    })
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .member_id(session.auth.member_id.as_deref())
                    .detail_kv("route", json!("native"))
                    .detail_kv("rpc_method", json!(rpc_method))
                    .detail_kv("tool_name", json!(tool_name));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            mcp_json_response(StatusCode::OK, &payload)
        }
    };
    if let Some(query) = query {
        let upstream_status = response.status();
        let mut response = state
            .traffic
            .apply(&Method::POST, &session.auth, query, response);
        if upstream_status != response.status() {
            attach_mcp_headers(&mut response);
        }
        response
    } else {
        response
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

/// `GET /api/toolkit/search` — member-level toolkit catalog search, the HTTP
/// surface of the `search_toolkit_catalog` MCP tool (#416 E). Authorization
/// follows the `/api/tasks` member tier; the search scope comes from
/// `task_id`, not from the caller identity.
pub async fn toolkit_search(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    if let Err(err) = state
        .service()
        .authorize(
            credentials(request.headers()),
            ReadRoute::ToolkitSearch,
            now,
        )
        .await
    {
        return ApiError::from(err).into_response();
    }
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(err) => return err.into_response(),
    };
    let params = match toolkit_search_params(&pairs) {
        Ok(params) => params,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    match mcp.toolkit_search(&params).await {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// Translates query-string pairs into the typed argument object consumed by
/// `search_toolkit_catalog`. Unknown keys are rejected so typos do not
/// silently degrade into an unscoped search.
fn toolkit_search_params(pairs: &[(String, String)]) -> Result<Value, DomainError> {
    let mut params = serde_json::Map::new();
    let mut metadata_filters = serde_json::Map::new();
    let mut query: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    for (key, value) in pairs {
        if !seen.insert(key) {
            return Err(DomainError::BadRequest(format!(
                "duplicate parameter {key}"
            )));
        }
        match key.as_str() {
            "query" => {
                if value.trim().is_empty() {
                    return Err(DomainError::BadRequest("query must not be empty".into()));
                }
                query = Some(value.clone());
            }
            "task_id"
            | "kind"
            | "stage"
            | "family_id"
            | "shift_regime"
            | "representation_kind"
            | "target_shift_regime" => {
                if value.trim().is_empty() {
                    return Err(DomainError::BadRequest(format!("{key} must not be empty")));
                }
                params.insert(key.clone(), Value::String(value.clone()));
            }
            meta_key if meta_key.starts_with("meta.") => {
                let field = &meta_key["meta.".len()..];
                if field.is_empty() || value.trim().is_empty() {
                    return Err(DomainError::BadRequest(format!(
                        "{meta_key} must specify a non-empty metadata key and value"
                    )));
                }
                metadata_filters.insert(field.to_string(), Value::String(value.clone()));
            }
            "only_importable" => {
                // Strict booleans: an unrecognized value is a 400 rather than
                // a silent drop of the filter (#520 review).
                let flag = match value.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => {
                        return Err(DomainError::BadRequest(
                            "only_importable must be a boolean".into(),
                        ))
                    }
                };
                params.insert(key.clone(), Value::Bool(flag));
            }
            "limit" | "offset" => {
                let parsed = value
                    .parse::<i64>()
                    .map_err(|_| DomainError::BadRequest(format!("{key} must be an integer")))?;
                params.insert(key.clone(), Value::from(parsed));
            }
            other => {
                return Err(DomainError::BadRequest(format!(
                    "unknown or retired parameter {other}; migrate topic-specific filters to \
                     constrained meta.<key>=<value>"
                )));
            }
        }
    }
    if !metadata_filters.is_empty() {
        params.insert("metadata_filters".into(), Value::Object(metadata_filters));
    }
    let query = query.ok_or_else(|| DomainError::BadRequest("query is required".into()))?;
    params.insert("query".to_string(), Value::String(query));
    Ok(Value::Object(params))
}
