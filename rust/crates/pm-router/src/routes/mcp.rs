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
use futures_util::{stream, StreamExt};
use pm_domain::{CheckpointEvent, CheckpointOutcome, DomainError, CHECKPOINT_TARGET, HOST_VERSION};
use pm_service::auth::ReadRoute;
use pm_service::mcp::{
    catalog::{RESEARCH_PLANNER_TOOLS, RESEARCH_TOOLS},
    complete_research_catalog, McpOutcome, ToolkitSearchOutcome,
};
use serde_json::{json, Value};
use std::time::Instant;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs};
use crate::routes::json_response;
use crate::service::{McpAuthOutcome, McpControlService};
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

async fn add_exploration_catalog(
    state: &AppState,
    mut request: Request,
    payload: &mut Value,
    planner: bool,
) {
    let Some(fallback) = state.fallback() else {
        return;
    };
    let rpc_id = payload.get("id").cloned();
    let Some(tools) = payload
        .pointer_mut("/result/tools")
        .and_then(Value::as_array_mut)
    else {
        return;
    };

    // The Python Host owns exploration settings, pending decisions and tool schemas.
    // Ask it with the same credential on each discovery request so policy edits take effect.
    request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    let upstream = async {
        let response = fallback.forward(request).await;
        if !response.status().is_success() {
            return None;
        }
        let bytes = axum::body::to_bytes(response.into_body(), MAX_MCP_BODY_BYTES)
            .await
            .ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    };
    // Catalog enrichment is a read. Keep native discovery usable if the upstream stalls.
    let timeout = state
        .fallback_timeout()
        .map_or(state.timeout(), |deadline| {
            state.timeout().min(deadline / 2)
        });
    let Ok(Some(upstream)) = tokio::time::timeout(timeout, upstream).await else {
        return;
    };
    if upstream.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || upstream.get("id") != rpc_id.as_ref()
        || upstream.get("error").is_some()
    {
        return;
    }
    let Some(upstream_tools) = upstream.pointer("/result/tools").and_then(Value::as_array) else {
        return;
    };
    let native_count = tools.len();
    for tool in upstream_tools {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            continue;
        };
        if (RESEARCH_TOOLS.contains(&name) || (planner && RESEARCH_PLANNER_TOOLS.contains(&name)))
            && !tools
                .iter()
                .any(|existing| existing.get("name") == tool.get("name"))
        {
            tools.push(tool.clone());
        }
    }
    complete_research_catalog(&mut tools[native_count..], false);
}

/// Inspect bounded JSON without losing the original bytes. Large bodies
/// continue streaming, including the prefix already read.
async fn inspect_json(body: Body) -> Result<(Value, Vec<u8>), Body> {
    let mut remaining = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = remaining.next().await {
        match chunk {
            Ok(data) if bytes.len() + data.len() <= MAX_MCP_BODY_BYTES => {
                bytes.extend_from_slice(&data)
            }
            next => {
                let prefix = stream::iter([Ok(bytes.into()), next]);
                return Err(Body::from_stream(prefix.chain(remaining)));
            }
        }
    }
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok((value, bytes)),
        Err(_) => Err(Body::from(bytes)),
    }
}

/// Delegation credentials bypass native dispatch. Only an authenticated
/// tools/list response is eligible for metadata repair. Never add tools.
async fn proxy_research(state: AppState, request: Request) -> Response {
    if state.fallback().is_none() {
        return crate::fallback::proxy(State(state), request).await;
    }
    let (mut parts, body) = request.into_parts();
    let (message, bytes) = match inspect_json(body).await {
        Ok(pair) => pair,
        Err(body) => {
            return crate::fallback::proxy(State(state), Request::from_parts(parts, body)).await
        }
    };
    let discovery = message["jsonrpc"] == "2.0"
        && message["method"] == "tools/list"
        && message.get("id").is_some();
    if discovery {
        parts.headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
    }
    let response =
        crate::fallback::proxy(State(state), Request::from_parts(parts, Body::from(bytes))).await;
    if !discovery
        || !response.status().is_success()
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
        || (response.headers().contains_key(header::CONTENT_TYPE)
            && check_json_content_type(response.headers()).is_err())
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let (mut reply, bytes) = match inspect_json(body).await {
        Ok(pair) => pair,
        Err(body) => return Response::from_parts(parts, body),
    };
    if reply["jsonrpc"] != "2.0"
        || reply.get("id") != message.get("id")
        || reply.get("error").is_some()
    {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Some(tools) = reply
        .pointer_mut("/result/tools")
        .and_then(Value::as_array_mut)
    else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    complete_research_catalog(tools, true);
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::ETAG);
    Response::from_parts(parts, Body::from(reply.to_string()))
}

/// Only inspect successful JSON replies to the two compatibility tools.
async fn annotate_compatibility_reply(
    service: &dyn McpControlService,
    session: &pm_service::mcp::McpSession,
    message: &Value,
    response: Response,
) -> Response {
    if !response.status().is_success()
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || check_json_content_type(response.headers()).is_err()
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let (mut reply, bytes) = match inspect_json(body).await {
        Ok(pair) => pair,
        Err(body) => return Response::from_parts(parts, body),
    };
    if reply.get("id") != message.get("id")
        || reply.get("error").is_some()
        || reply["result"]["isError"] == true
    {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Some(mut payload) = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object)
    else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    match message.pointer("/params/name").and_then(Value::as_str) {
        Some("list_failure_history") => {
            if let Some(rows) = payload["entries"].as_array_mut() {
                service.annotate_handoffs(session, rows).await;
            }
        }
        Some("save_checkpoint") if payload["saved"] == true => {
            let args = &message["params"]["arguments"];
            let blank = |field: &str| args[field].as_str().is_none_or(|s| s.trim().is_empty());
            if blank("partial_code") && blank("helpers") && blank("checkpoint") && blank("code") {
                payload["checkpoint_warning"] = json!(if blank("note") {
                    "No new checkpoint code was supplied. Any existing code is retained."
                } else {
                    "This note-only checkpoint contains no reusable Lean code."
                });
            }
        }
        _ => return Response::from_parts(parts, Body::from(bytes)),
    }
    reply["result"]["content"][0]["text"] = Value::String(payload.to_string());
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::ETAG);
    Response::from_parts(parts, Body::from(reply.to_string()))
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
        Ok(McpAuthOutcome::Session(session)) => session,
        Ok(McpAuthOutcome::FallbackResearchDelegation) => {
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let no_upstream = state.fallback().is_none();
                let ev = CheckpointEvent::new("router", "prover_mcp", "mcp.dispatch.route")
                    .outcome(CheckpointOutcome::Fallback)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .anomaly_if(no_upstream, "fallback_without_upstream")
                    .detail_kv("route", json!("fallback_research_delegation"));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            return proxy_research(state, request).await;
        }
        Err(err) => {
            let mut response = ApiError::from(err).into_response();
            if response.status() == StatusCode::UNAUTHORIZED {
                let origin = super::oauth::origin(&state, &request);
                if let Ok(value) = HeaderValue::from_str(&format!(
                    "Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource\""
                )) {
                    response
                        .headers_mut()
                        .insert(header::WWW_AUTHENTICATE, value);
                }
            }
            return response;
        }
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

    let query = Query::mcp(&rpc_method, tool_name.as_deref());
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
            if rpc_method == "tools/list"
                && session.auth.member_id.is_some()
                && !session.is_instance()
            {
                add_exploration_catalog(
                    &state,
                    Request::from_parts(parts, Body::from(bytes)),
                    &mut payload,
                    matches!(session.discovery_role(), "planner" | "admin"),
                )
                .await;
            }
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
        McpOutcome::FallbackPython {
            tool_name: fallback_tool,
        } => {
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let no_upstream = state.fallback().is_none();
                let resolved_tool = if fallback_tool.is_empty() {
                    tool_name
                } else {
                    Some(fallback_tool)
                };
                let ev = CheckpointEvent::new("router", "prover_mcp", "mcp.dispatch.route")
                    .outcome(CheckpointOutcome::Fallback)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .member_id(session.auth.member_id.as_deref())
                    .anomaly_if(no_upstream, "fallback_without_upstream")
                    .detail_kv("route", json!("fallback"))
                    .detail_kv("rpc_method", json!(rpc_method))
                    .detail_kv("tool_name", json!(resolved_tool));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            let mut rebuilt = Request::from_parts(parts, Body::from(bytes));
            let handoff = matches!(
                message.pointer("/params/name").and_then(Value::as_str),
                Some("list_failure_history" | "save_checkpoint")
            ) && message["method"] == "tools/call";
            if handoff {
                rebuilt.headers_mut().insert(
                    header::ACCEPT_ENCODING,
                    HeaderValue::from_static("identity"),
                );
            }
            let response = crate::fallback::proxy(State(state.clone()), rebuilt).await;
            if handoff {
                annotate_compatibility_reply(mcp, &session, &message, response).await
            } else {
                response
            }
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
        Ok(ToolkitSearchOutcome::Local(payload)) => json_response(&payload),
        Ok(ToolkitSearchOutcome::RequiresUpstream) => {
            crate::fallback::proxy(State(state), request).await
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

/// Translates query-string pairs into the typed argument object consumed by
/// `search_toolkit_catalog`. Unknown keys are rejected so typos do not
/// silently degrade into an unscoped search.
fn toolkit_search_params(pairs: &[(String, String)]) -> Result<Value, DomainError> {
    let mut params = serde_json::Map::new();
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
            | "parity_class"
            | "shift_regime"
            | "representation_kind"
            | "target_shift_regime" => {
                if value.trim().is_empty() {
                    return Err(DomainError::BadRequest(format!("{key} must not be empty")));
                }
                params.insert(key.clone(), Value::String(value.clone()));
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
                    "unknown parameter {other}"
                )));
            }
        }
    }
    let query = query.ok_or_else(|| DomainError::BadRequest("query is required".into()))?;
    params.insert("query".to_string(), Value::String(query));
    Ok(Value::Object(params))
}
