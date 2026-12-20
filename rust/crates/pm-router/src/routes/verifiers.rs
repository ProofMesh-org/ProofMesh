//! Phase 2 Verifier control-plane routes (`/api/verifiers/*` and `/api/admin/verifiers/*`).
//!
//! All state transitions delegate through [`VerifierControlService`] so `pm-router`
//! remains strictly free of SQL drivers and HTTP clients.

use std::time::Instant;

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{
    ClaimBuildInput, ClaimCertificateInput, ClaimJobInput, CompleteCertificateJobRequest,
    CompleteJobInput, CompleteModuleBuildJobRequest, CooldownScope, DomainError,
    HeartbeatCertificateInput, SetWorkerCooldownInput, WorkerCaller, WorkerHeartbeatInput,
};
use pm_service::verifier::hash_admission_session;
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs};
use crate::routes::{conditional_body, json_bytes, json_response};
use crate::service::VerifierControlService;
use crate::traffic::Query;
use crate::AppState;
use pm_service::auth::ReadRoute;

#[cfg(test)]
mod tests;
mod wire;

use wire::{
    attach_worker_broadcasts, build_wire_json, certificate_wire_json, effective_wait_budget,
    health_event_wire_json, job_wire_json, optional_f64, optional_i32, optional_i64,
    optional_string, optional_string_list, parse_admission_hash, parse_verify_result,
    parse_wait_seconds, required_i32, required_string, wait_for_queue_wakeup,
};

/// Body size caps aligned with `proofmesh/server.py::_route_post`.
const MAX_WORKER_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_COOLDOWN_BODY_BYTES: usize = 4096;
pub(super) const MAX_CLAIM_WAIT_SECONDS: f64 = 30.0;
const MAX_BUILD_DIAGNOSTIC_BYTES: usize = 8192;
const MAX_CERT_ERROR_CHARS: usize = 1024;
const DEFAULT_HEALTH_EVENTS_LIMIT: i64 = 100;

fn respond(result: Result<Response, ApiError>) -> Response {
    match result {
        Ok(resp) => resp,
        Err(err) => err.into_response(),
    }
}

fn require_verifier_service(state: &AppState) -> Result<&dyn VerifierControlService, ApiError> {
    state
        .verifier()
        .ok_or_else(|| ApiError::service_unavailable("verifier_service_not_wired"))
}

async fn authenticate_verifier<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<(&'a dyn VerifierControlService, WorkerCaller, Option<String>), ApiError> {
    let service = require_verifier_service(state)?;
    let auth = service
        .authenticate(credentials(headers), now)
        .await
        .map_err(ApiError::from)?;
    let caller = auth.to_worker_caller();
    if !caller.has_verifier_access() {
        return Err(ApiError::forbidden("verifier role required"));
    }
    let broadcast_recipient = if auth.instance_enabled.is_some() {
        auth.agent_id
    } else {
        auth.member_id
    };
    Ok((service, caller, broadcast_recipient))
}

async fn authenticate_admin<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<(&'a dyn VerifierControlService, WorkerCaller), ApiError> {
    let service = require_verifier_service(state)?;
    let auth = service
        .authenticate(credentials(headers), now)
        .await
        .map_err(ApiError::from)?;
    let caller = auth.to_worker_caller();
    if !caller.is_admin() {
        return Err(ApiError::forbidden("admin role required"));
    }
    Ok((service, caller))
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

async fn read_json_object(
    request: Request,
    max_bytes: usize,
    reject_spoofed_identity: bool,
) -> Result<Map<String, Value>, ApiError> {
    check_json_content_type(request.headers())?;
    let bytes = axum::body::to_bytes(request.into_body(), max_bytes)
        .await
        .map_err(|_| ApiError::payload_too_large("request too large"))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid JSON body"))?;
    let Value::Object(map) = parsed else {
        return Err(ApiError::bad_request("expected JSON object"));
    };
    if reject_spoofed_identity && (map.contains_key("member_id") || map.contains_key("trusted")) {
        return Err(ApiError::bad_request("expected worker arguments"));
    }
    Ok(map)
}

/// `GET /api/verifiers` — authenticated verifier pool health summary (#1003).
pub async fn pool(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match state
        .service()
        .authorize(credentials(request.headers()), ReadRoute::Verifiers, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state.service().cluster_verifiers(&auth, now).await {
        Ok(snapshot) => state.traffic.apply(
            request.method(),
            &auth,
            Query::VERIFIERS,
            conditional_body(&snapshot.etag, request.headers(), || {
                match snapshot.json_bytes() {
                    Ok(bytes) => json_bytes(bytes),
                    Err(error) => ApiError::from(error).into_response(),
                }
            }),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `POST /api/verifiers/heartbeat`
pub async fn heartbeat(State(state): State<AppState>, request: Request) -> Response {
    respond(heartbeat_inner(state, request).await)
}

async fn heartbeat_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, broadcast_recipient) =
        authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let capabilities_json = match map.get("capabilities") {
        None | Some(Value::Null) => "{}".to_string(),
        Some(obj @ Value::Object(_)) => obj.to_string(),
        Some(_) => {
            return Err(ApiError::bad_request(
                "invalid worker capacity or capabilities",
            ))
        }
    };
    let input = WorkerHeartbeatInput {
        worker_id: required_string(&map, "worker_id")?,
        backend: required_string(&map, "backend")?,
        worker_version: optional_string(&map, "worker_version")?
            .unwrap_or_else(|| "unknown".to_string()),
        max_concurrency: optional_i32(&map, "max_concurrency", 1)?,
        active_jobs: optional_i32(&map, "active_jobs", 0)?,
        memory_tier: optional_string(&map, "memory_tier")?.unwrap_or_else(|| "8g".to_string()),
        available_memory_bytes: optional_i64(&map, "available_memory_bytes")?,
        capabilities_json,
    };
    let resp = service.record_heartbeat(&caller, &input, now).await?;
    let mut payload = serde_json::to_value(resp)
        .map_err(|err| ApiError::internal("serialize_payload").with_message(err.to_string()))?;
    attach_worker_broadcasts(&state, broadcast_recipient.as_deref(), &mut payload, now).await;
    Ok(json_response(&payload))
}

/// `POST /api/verifiers/jobs/claim`
pub async fn claim_job(State(state): State<AppState>, request: Request) -> Response {
    respond(claim_job_inner(state, request).await)
}

async fn claim_job_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, broadcast_recipient) =
        authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let job_classes = match optional_string_list(&map, "classes")? {
        Some(classes) => classes,
        None => optional_string_list(&map, "job_classes")?
            .unwrap_or_else(|| vec!["SHORT".to_string(), "LONG".to_string()]),
    };
    let environment_pin = match map.get("environment_pin") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other @ Value::Object(_)) => Some(other.to_string()),
        Some(_) => return Err(ApiError::bad_request("invalid environment_pin")),
    };
    let wait_seconds = parse_wait_seconds(&map)?;
    let only_own = match map.get("only_own") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(ApiError::bad_request("only_own must be boolean")),
    };
    let input = ClaimJobInput {
        only_own,
        worker_id: required_string(&map, "worker_id")?,
        instance_id: optional_string(&map, "instance_id")?,
        backend: required_string(&map, "backend")?,
        kinds: optional_string_list(&map, "kinds")?.unwrap_or_default(),
        job_classes,
        admission_token_hash: parse_admission_hash(&map)?,
        claim_id: optional_string(&map, "claim_id")?,
        environment_pin,
        lease_ttl_seconds: optional_f64(&map, "lease_ttl_seconds")?,
    };

    let wait_budget = effective_wait_budget(wait_seconds, state.timeout());
    let deadline = Instant::now() + wait_budget;
    let mut wakeup = (!wait_budget.is_zero())
        .then(|| service.subscribe_queue_events())
        .flatten();

    let mut payload = loop {
        let attempt_now = now_seconds();
        match service
            .claim_verification_job(&caller, &input, attempt_now)
            .await
        {
            Ok(Some(job)) => break json!({"job": job_wire_json(&job, attempt_now)}),
            Ok(None) => {}
            Err(DomainError::SelfcheckRetired) => {
                break json!({"job": Value::Null, "selfcheck_retired": true})
            }
            Err(err) => return Err(err.into()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break json!({ "job": Value::Null });
        }
        wait_for_queue_wakeup(&mut wakeup, remaining).await;
    };
    attach_worker_broadcasts(
        &state,
        broadcast_recipient.as_deref(),
        &mut payload,
        now_seconds(),
    )
    .await;
    Ok(json_response(&payload))
}

/// `POST /api/verifiers/jobs/{job_id}/heartbeat`
pub async fn heartbeat_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    request: Request,
) -> Response {
    respond(heartbeat_job_inner(state, job_id, request).await)
}

async fn heartbeat_job_inner(
    state: AppState,
    job_id: String,
    request: Request,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let worker_id = required_string(&map, "worker_id")?;
    let lease_epoch = required_i32(&map, "lease_epoch")?;
    let lease_ttl_seconds = optional_f64(&map, "lease_ttl_seconds")?;
    let lease_expires_at = service
        .heartbeat_verification_job(
            &caller,
            &job_id,
            &worker_id,
            lease_epoch,
            lease_ttl_seconds,
            now,
        )
        .await?;
    Ok(json_response(
        &json!({ "ok": true, "lease_expires_at": lease_expires_at }),
    ))
}

/// `POST /api/verifiers/jobs/{job_id}/complete`
pub async fn complete_job(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    request: Request,
) -> Response {
    respond(complete_job_inner(state, job_id, request).await)
}

async fn complete_job_inner(
    state: AppState,
    job_id: String,
    request: Request,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let result_value = map
        .get("result")
        .or_else(|| map.get("result_payload"))
        .ok_or_else(|| ApiError::bad_request("result is required"))?;
    let mut report = parse_verify_result(result_value)?;
    report.artifact_sha256 = optional_string(&map, "artifact_sha256")?;
    if let Some(sha) = &report.artifact_sha256 {
        if sha.len() != 64
            || !sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ApiError::bad_request("invalid replica artifact hash"));
        }
    }
    let input = CompleteJobInput {
        job_id,
        worker_id: required_string(&map, "worker_id")?,
        lease_epoch: required_i32(&map, "lease_epoch")?,
        report,
    };
    service
        .complete_verification_job(&caller, &input, now)
        .await?;
    Ok(json_response(&json!({ "ok": true })))
}

/// `POST /api/verifiers/builds/claim`
pub async fn claim_build(State(state): State<AppState>, request: Request) -> Response {
    respond(claim_build_inner(state, request).await)
}

async fn claim_build_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let wait_seconds = parse_wait_seconds(&map)?;
    let input = ClaimBuildInput {
        worker_id: required_string(&map, "worker_id")?,
        instance_id: optional_string(&map, "instance_id")?,
        backend: required_string(&map, "backend")?,
        baseline_id: optional_string(&map, "baseline_id")?,
        lease_ttl_seconds: optional_f64(&map, "lease_ttl_seconds")?,
    };

    let wait_budget = effective_wait_budget(wait_seconds, state.timeout());
    let deadline = Instant::now() + wait_budget;
    let mut wakeup = (!wait_budget.is_zero())
        .then(|| service.subscribe_queue_events())
        .flatten();

    loop {
        let attempt_now = now_seconds();
        match service
            .claim_module_build_job(&caller, &input, attempt_now)
            .await
        {
            Ok(Some(build)) => {
                return Ok(json_response(&json!({
                    "build": build_wire_json(&build, attempt_now)
                })))
            }
            Ok(None) => {}
            Err(DomainError::SelfcheckRetired) => {
                return Ok(json_response(&json!({
                    "build": Value::Null, "selfcheck_retired": true
                })))
            }
            Err(err) => return Err(err.into()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(json_response(&json!({ "build": Value::Null })));
        }
        wait_for_queue_wakeup(&mut wakeup, remaining).await;
    }
}

/// `POST /api/verifiers/builds/{build_key}/heartbeat`
pub async fn heartbeat_build(
    State(state): State<AppState>,
    Path(build_key): Path<String>,
    request: Request,
) -> Response {
    respond(heartbeat_build_inner(state, build_key, request).await)
}

async fn heartbeat_build_inner(
    state: AppState,
    build_key: String,
    request: Request,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let worker_id = required_string(&map, "worker_id")?;
    let lease_epoch = required_i32(&map, "lease_epoch")?;
    let lease_ttl_seconds = optional_f64(&map, "lease_ttl_seconds")?;
    let lease_expires_at = service
        .heartbeat_module_build_job(
            &caller,
            &build_key,
            &worker_id,
            lease_epoch,
            lease_ttl_seconds,
            now,
        )
        .await?;
    Ok(json_response(
        &json!({ "ok": true, "lease_expires_at": lease_expires_at }),
    ))
}

/// `POST /api/verifiers/builds/{build_key}/complete`
pub async fn complete_build(
    State(state): State<AppState>,
    Path(build_key): Path<String>,
    request: Request,
) -> Response {
    respond(complete_build_inner(state, build_key, request).await)
}

async fn complete_build_inner(
    state: AppState,
    build_key: String,
    request: Request,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let ok = map
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("invalid module build result"))?;
    let diagnostic = optional_string(&map, "diagnostic")?.unwrap_or_default();
    if diagnostic.len() > MAX_BUILD_DIAGNOSTIC_BYTES {
        return Err(ApiError::bad_request("invalid module build result"));
    }
    let req = CompleteModuleBuildJobRequest {
        build_key,
        worker_id: required_string(&map, "worker_id")?,
        lease_epoch: required_i32(&map, "lease_epoch")?,
        ok,
        diagnostic,
        now,
    };
    service.complete_module_build_job(&caller, &req).await?;
    Ok(json_response(&json!({ "ok": true })))
}

/// `POST /api/verifiers/certificates/claim`
pub async fn claim_certificate(State(state): State<AppState>, request: Request) -> Response {
    respond(claim_certificate_inner(state, request).await)
}

async fn claim_certificate_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    if map.contains_key("paused") {
        return Err(ApiError::bad_request("invalid certificate arguments"));
    }
    let session = optional_string(&map, "session")?;
    if session.as_deref() == Some("") {
        return Err(ApiError::bad_request("session must not be empty"));
    }
    let input = ClaimCertificateInput {
        worker_id: required_string(&map, "worker_id")?,
        instance_id: optional_string(&map, "instance_id")?,
        baseline_id: optional_string(&map, "baseline_id")?.unwrap_or_default(),
        admission_token_hash: session.as_deref().map(hash_admission_session),
        image: optional_string(&map, "image")?,
        lease_ttl_seconds: optional_f64(&map, "lease_ttl_seconds")?,
    };
    let payload = match service.claim_certificate_job(&caller, &input, now).await {
        Ok(Some(cert)) => json!({ "job": certificate_wire_json(&cert, now) }),
        Ok(None) => json!({ "job": Value::Null }),
        Err(DomainError::SelfcheckRetired) => {
            json!({ "job": Value::Null, "selfcheck_retired": true })
        }
        Err(err) => return Err(err.into()),
    };
    Ok(json_response(&payload))
}

/// `POST /api/verifiers/certificates/{task_id}/heartbeat`
pub async fn heartbeat_certificate(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    respond(heartbeat_certificate_inner(state, task_id, request).await)
}

async fn heartbeat_certificate_inner(
    state: AppState,
    task_id: String,
    request: Request,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller, _) = authenticate_verifier(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let input = HeartbeatCertificateInput {
        task_id,
        worker_id: required_string(&map, "worker_id")?,
        lease_epoch: required_i32(&map, "lease_epoch")?,
        merge_version: required_i32(&map, "merge_version")?,
        admission_token_hash: required_certificate_session_hash(&map)?,
        lease_ttl_seconds: optional_f64(&map, "lease_ttl_seconds")?,
    };
    let lease_expires_at = service
        .heartbeat_certificate_job(&caller, &input, now_seconds())
        .await?;
    Ok(json_response(
        &json!({ "ok": true, "lease_expires_at": lease_expires_at }),
    ))
}

/// `POST /api/verifiers/certificates/{task_id}/complete`
pub async fn complete_certificate(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    respond(complete_certificate_inner(state, task_id, request).await)
}

async fn complete_certificate_inner(
    state: AppState,
    task_id: String,
    request: Request,
) -> Result<Response, ApiError> {
    let (service, caller, _) =
        authenticate_verifier(&state, request.headers(), now_seconds()).await?;
    let map = read_json_object(request, MAX_WORKER_BODY_BYTES, true).await?;
    let req = CompleteCertificateJobRequest {
        task_id,
        worker_id: required_string(&map, "worker_id")?,
        lease_epoch: required_i32(&map, "lease_epoch")?,
        merge_version: required_i32(&map, "merge_version")?,
        admission_token_hash: required_certificate_session_hash(&map)?,
        outcome: certificate_outcome(&map)?,
        now: now_seconds(),
    };
    service.complete_certificate_job(&caller, req).await?;
    Ok(json_response(&json!({ "ok": true })))
}

fn required_certificate_session_hash(map: &Map<String, Value>) -> Result<String, ApiError> {
    let session = required_string(map, "session")?;
    if session.is_empty() {
        return Err(ApiError::bad_request("session must not be empty"));
    }
    Ok(hash_admission_session(&session))
}

fn certificate_outcome(
    map: &Map<String, Value>,
) -> Result<pm_domain::CertificateJobOutcome, ApiError> {
    use pm_domain::CertificateJobOutcome::{Failed, Ready};
    use pm_service::verifier::decode_certificate_artifact;

    let error_msg = match optional_string(map, "error")? {
        Some(msg) => Some(msg),
        None => optional_string(map, "diagnostic")?,
    };
    if let Some(ref msg) = error_msg {
        if msg.is_empty() || msg.chars().count() > MAX_CERT_ERROR_CHARS {
            return Err(ApiError::bad_request("invalid certificate error"));
        }
    }
    let ok = match map.get("ok") {
        None | Some(Value::Null) => error_msg.is_none(),
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(ApiError::bad_request("ok must be a boolean")),
    };
    let result = map.get("result").filter(|value| !value.is_null());
    if !ok && result.is_none() {
        return Ok(Failed(error_msg));
    }
    if !ok || error_msg.is_some() {
        return Err(ApiError::bad_request("invalid certificate result or error"));
    }
    let result = result.ok_or_else(|| ApiError::bad_request("missing certificate result"))?;
    let artifact = decode_certificate_artifact(result)?;

    // The older Rust endpoint also accepted these top-level metadata fields.
    // They may accompany a complete result, but cannot supply missing bytes
    // or replace the validated result's digest and dependencies.
    if optional_string(map, "artifact_sha256")?.is_some_and(|sha| sha != artifact.sha256)
        || map
            .get("dependencies")
            .filter(|value| !value.is_null())
            .is_some_and(|value| result.get("dependencies") != Some(value))
    {
        return Err(ApiError::bad_request("conflicting certificate metadata"));
    }
    if let Some(raw) = optional_string(map, "dependency_json")? {
        let value: Value = serde_json::from_str(&raw)
            .map_err(|_| ApiError::bad_request("invalid dependency_json"))?;
        if result.get("dependencies") != Some(&value) {
            return Err(ApiError::bad_request("conflicting certificate metadata"));
        }
    }
    Ok(Ready(artifact))
}

/// `POST /api/admin/verifiers/cooldown`
pub async fn set_cooldown(State(state): State<AppState>, request: Request) -> Response {
    respond(set_cooldown_inner(state, request).await)
}

async fn set_cooldown_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller) = authenticate_admin(&state, request.headers(), now).await?;
    let map = read_json_object(request, MAX_COOLDOWN_BODY_BYTES, false).await?;

    let allowed = ["worker_id", "duration_seconds", "reason", "scope"];
    if !map.contains_key("worker_id")
        || !map.contains_key("duration_seconds")
        || !map.contains_key("reason")
        || map.keys().any(|k| !allowed.contains(&k.as_str()))
    {
        return Err(ApiError::bad_request(
            "expected worker_id, duration_seconds and reason",
        ));
    }

    let scope = match optional_string(&map, "scope")? {
        None => CooldownScope::Worker,
        Some(raw) => CooldownScope::parse(&raw)
            .ok_or_else(|| ApiError::bad_request("cooldown scope must be worker or member"))?,
    };
    let input = SetWorkerCooldownInput {
        worker_id: required_string(&map, "worker_id")?,
        scope,
        duration_seconds: optional_i64(&map, "duration_seconds")?,
        reason: required_string(&map, "reason")?,
    };
    let event = service.set_worker_cooldown(&caller, &input, now).await?;
    Ok(json_response(&health_event_wire_json(&event)))
}

/// `GET /api/admin/verifiers/health-events`
pub async fn list_health_events(State(state): State<AppState>, request: Request) -> Response {
    respond(list_health_events_inner(state, request).await)
}

async fn list_health_events_inner(state: AppState, request: Request) -> Result<Response, ApiError> {
    let now = now_seconds();
    let (service, caller) = authenticate_admin(&state, request.headers(), now).await?;
    let pairs = parse_pairs(request.uri())?;
    let after_values: Vec<&str> = pairs
        .iter()
        .filter(|(k, _)| k == "after")
        .map(|(_, v)| v.as_str())
        .collect();
    if after_values.len() > 1 {
        return Err(ApiError::bad_request(
            "after must be a nonnegative event ID",
        ));
    }
    let after_id = match after_values.first() {
        None => None,
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) if id >= 0 => Some(id),
            _ => {
                return Err(ApiError::bad_request(
                    "after must be a nonnegative event ID",
                ))
            }
        },
    };
    let events = service
        .list_health_events(&caller, after_id, DEFAULT_HEALTH_EVENTS_LIMIT)
        .await?;
    let wire: Vec<Value> = events.iter().map(health_event_wire_json).collect();
    Ok(json_response(&json!({ "events": wire })))
}
