//! Phase 3 MCP JSON-RPC 2.0 (`POST /mcp`) and verification-job REST routes
//! (`POST /api/verification-jobs`, `GET /api/verification-jobs/{job_id}`).

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET, HOST_VERSION};
use pm_service::mcp::McpOutcome;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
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

fn attach_mcp_headers(response: &mut Response, tools_hash: Option<&str>) {
    response.headers_mut().insert(
        HeaderName::from_static("x-proofmesh-version"),
        HeaderValue::from_static(HOST_VERSION),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-proofmesh-client-version"),
        HeaderValue::from_static(pm_domain::RECOMMENDED_CLIENT_VERSION),
    );
    if let Some(hash) = tools_hash {
        if let Ok(value) = HeaderValue::from_str(hash) {
            response
                .headers_mut()
                .insert(HeaderName::from_static("x-proofmesh-tools-hash"), value);
        }
    }
}

fn mcp_json_response(status: StatusCode, payload: &Value, tools_hash: Option<&str>) -> Response {
    let mut response = json_response(payload);
    *response.status_mut() = status;
    attach_mcp_headers(&mut response, tools_hash);
    response
}

fn mcp_parse_error_response(tools_hash: Option<&str>) -> Response {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": {
            "code": -32700,
            "message": "Parse error",
        }
    });
    mcp_json_response(StatusCode::BAD_REQUEST, &payload, tools_hash)
}

fn mcp_preflight_authorized(message: &Value, session: &pm_service::mcp::McpSession) -> bool {
    // Query::mcp recognizes only views that require Planner access. The dispatcher
    // validates this JSON-RPC envelope before it performs tool RBAC.
    let Some(object) = message.as_object() else {
        return false;
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return false;
    }
    let Some(id) = object.get("id") else {
        return false;
    };
    let valid_id = match id {
        Value::String(_) => true,
        Value::Number(number) => number.is_i64() || number.is_u64(),
        _ => false,
    };
    if !valid_id {
        return false;
    }
    if session.is_verifier_role() || session.is_instance() || !session.auth.planner() {
        return false;
    }
    let Some(params) = message.get("params").and_then(Value::as_object) else {
        return false;
    };
    match params.get("arguments") {
        None => true,
        Some(arguments) => arguments.is_object(),
    }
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
    }

    let started = Instant::now();
    let now = now_seconds();
    let mcp = match require_mcp_service(&state) {
        Ok(svc) => svc,
        Err(err) => return err.into_response(),
    };
    let mut session = match mcp
        .authenticate_mcp(credentials(request.headers()), now)
        .await
    {
        Ok(session) => session,
        Err(err) => return ApiError::from(err).into_response(),
    };
    session.require_release_epoch |= request.headers().contains_key(header::ORIGIN);
    let tools_hash = session.live_tools_hash().await;

    if let Err(err) = check_json_content_type(request.headers()) {
        return err.into_response();
    }

    let bytes = match axum::body::to_bytes(request.into_body(), MAX_MCP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::payload_too_large("request too large").into_response(),
    };
    let message: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return mcp_parse_error_response(Some(tools_hash)),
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
    let charge_query = query.filter(|_| mcp_preflight_authorized(&message, &session));
    if let Some(query) = charge_query {
        if let Some(mut response) = state.traffic.preflight(&Method::POST, &session.auth, query) {
            attach_mcp_headers(&mut response, Some(tools_hash));
            return response;
        }
    }
    // Charge authentication, body reads and preflight before the service starts
    // its own dispatch timer. Job reads can also recover a lost acknowledgement.
    let now = now + started.elapsed().as_secs_f64();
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
            attach_mcp_headers(&mut response, Some(tools_hash));
            response
        }
        McpOutcome::Reply(mut payload) => {
            // MCP `ping` is a pure presence heartbeat (#1093): skip pending_broadcasts,
            // whose notice_page fan-out writes `global_receipts` on unacknowledged notices.
            if rpc_method != "ping" {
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
            mcp_json_response(StatusCode::OK, &payload, Some(tools_hash))
        }
    };
    if let Some(query) = charge_query {
        let upstream_status = response.status();
        let mut response = state
            .traffic
            .apply(&Method::POST, &session.auth, query, response);
        if upstream_status != response.status() {
            attach_mcp_headers(&mut response, Some(tools_hash));
        }
        response
    } else {
        response
    }
}

/// `POST /api/verification-jobs` -> `202 Accepted` + `Location: /api/verification-jobs/{job_id}`.
pub async fn enqueue_verification_job(State(state): State<AppState>, request: Request) -> Response {
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
    }
    let started = Instant::now();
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

    let now = now + started.elapsed().as_secs_f64();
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
    let started = Instant::now();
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
    let now = now + started.elapsed().as_secs_f64();
    match mcp.get_verification_job(&session, &job_id, now).await {
        Ok(job) => json_response(&job),
        Err(err) => ApiError::from(err).into_response(),
    }
}
