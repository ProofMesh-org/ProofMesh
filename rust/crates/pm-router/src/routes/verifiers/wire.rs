//! Request-field parsing, long-poll wakeup, and JSON wire projection helpers
//! for `/api/verifiers/*` routes.

use std::time::Duration;

use pm_domain::{
    ClaimedCertificateJob, ClaimedModuleBuildJob, ClaimedVerificationJob, VerifyResultReport,
    WorkerHealthEventRecord,
};
use pm_service::verifier::{hash_admission_session, hash_completion_payload};
use serde_json::{json, Map, Value};

use super::MAX_CLAIM_WAIT_SECONDS;
use crate::error::ApiError;
use crate::AppState;

pub(super) fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ApiError::bad_request(format!("{key} must be a string")))
}

pub(super) fn optional_string(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a string"))),
    }
}

pub(super) fn required_i32(map: &Map<String, Value>, key: &str) -> Result<i32, ApiError> {
    let Some(value) = map.get(key) else {
        return Err(ApiError::bad_request(format!("{key} is required")));
    };
    let Some(n) = value.as_i64() else {
        return Err(ApiError::bad_request(format!("{key} must be an integer")));
    };
    i32::try_from(n).map_err(|_| ApiError::bad_request(format!("{key} out of range")))
}

pub(super) fn optional_i32(
    map: &Map<String, Value>,
    key: &str,
    default: i32,
) -> Result<i32, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let Some(n) = value.as_i64() else {
                return Err(ApiError::bad_request(format!("{key} must be an integer")));
            };
            i32::try_from(n).map_err(|_| ApiError::bad_request(format!("{key} out of range")))
        }
    }
}

pub(super) fn optional_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| ApiError::bad_request(format!("{key} must be an integer"))),
    }
}

pub(super) fn optional_f64(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(num) = value.as_f64() else {
                return Err(ApiError::bad_request(format!("{key} must be a number")));
            };
            if !num.is_finite() {
                return Err(ApiError::bad_request(format!("{key} must be finite")));
            }
            Ok(Some(num))
        }
    }
}

pub(super) fn optional_string_list(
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
        Some(_) => Err(ApiError::bad_request(format!(
            "{key} must be a list of strings"
        ))),
    }
}

pub(super) fn parse_wait_seconds(map: &Map<String, Value>) -> Result<f64, ApiError> {
    let wait = optional_f64(map, "wait_seconds")?.unwrap_or(0.0);
    if !(0.0..=MAX_CLAIM_WAIT_SECONDS).contains(&wait) {
        return Err(ApiError::bad_request(
            "wait_seconds must be between 0 and 30",
        ));
    }
    Ok(wait)
}

pub(super) fn parse_admission_hash(map: &Map<String, Value>) -> Result<Option<String>, ApiError> {
    if let Some(session) = optional_string(map, "session")? {
        if session.is_empty() {
            return Err(ApiError::bad_request("session must not be empty"));
        }
        return Ok(Some(hash_admission_session(&session)));
    }
    optional_string(map, "admission_token_hash")
}

pub(super) fn effective_wait_budget(wait_seconds: f64, request_timeout: Duration) -> Duration {
    if wait_seconds <= 0.0 {
        return Duration::ZERO;
    }
    let safe_cap = request_timeout.saturating_sub(Duration::from_secs(1));
    Duration::from_secs_f64(wait_seconds).min(safe_cap)
}

pub(super) async fn wait_for_queue_wakeup(
    wakeup: &mut Option<tokio::sync::broadcast::Receiver<()>>,
    remaining: Duration,
) {
    if let Some(rx) = wakeup.as_mut() {
        let started = tokio::time::Instant::now();
        match tokio::time::timeout(remaining.min(Duration::from_secs(1)), rx.recv()).await {
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                // A closed receiver will never block again. Fall back to timed
                // polling for this long poll, respecting its original deadline.
                *wakeup = None;
                let delay = remaining.min(Duration::from_millis(250));
                tokio::time::sleep_until(started + delay).await;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                // The next claim reads current DB state, so one wake is enough.
                *rx = rx.resubscribe();
            }
            Ok(Ok(())) | Err(_) => {}
        }
    } else {
        tokio::time::sleep(remaining.min(Duration::from_millis(250))).await;
    }
}

pub(super) fn parse_verify_result(value: &Value) -> Result<VerifyResultReport, ApiError> {
    let Value::Object(obj) = value else {
        return Err(ApiError::bad_request("result must be a JSON object"));
    };
    let ok = obj
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("result.ok must be a boolean"))?;
    let guard_ok = obj
        .get("guard_ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("result.guard_ok must be a boolean"))?;
    let backend = required_string(obj, "backend")?;
    let compiler_checked = obj
        .get("compiler_checked")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("result.compiler_checked must be a boolean"))?;
    let duration_ms = match obj.get("duration_ms") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::bad_request("result.duration_ms must be nonnegative"))?,
    };
    let peak_rss_mb = optional_f64(obj, "peak_rss_mb")?;
    if peak_rss_mb.is_some_and(|v| v < 0.0) {
        return Err(ApiError::bad_request("invalid peak_rss_mb"));
    }
    let compile_cgroup_oom_kill = match obj.get("compile_cgroup_oom_kill") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(ApiError::bad_request(
                "result.compile_cgroup_oom_kill must be boolean",
            ))
        }
    };
    let completion_digest = optional_string(obj, "completion_digest")?
        .unwrap_or_else(|| hash_completion_payload(value));

    Ok(VerifyResultReport {
        ok,
        guard_ok,
        backend,
        compiler_checked,
        duration_ms,
        peak_rss_mb,
        errors: optional_string_list(obj, "errors")?.unwrap_or_default(),
        diagnostic: optional_string(obj, "diagnostic")?.unwrap_or_default(),
        lean_error_digest: optional_string(obj, "lean_error_digest")?.unwrap_or_default(),
        verifiable_fact: optional_string(obj, "verifiable_fact")?.unwrap_or_default(),
        execution_class: optional_string(obj, "execution_class")?,
        compile_cgroup_oom_kill,
        result_json: None,
        artifact_sha256: None,
        resource_limits: match obj.get("resource_limits") {
            None | Some(Value::Null) => None,
            Some(Value::Object(limits)) => Some(limits.clone()),
            _ => {
                return Err(ApiError::bad_request(
                    "result.resource_limits must be an object",
                ))
            }
        },
        completion_digest: Some(completion_digest),
    })
}

pub(super) async fn attach_worker_broadcasts(
    state: &AppState,
    recipient: Option<&str>,
    payload: &mut Value,
    now: f64,
) {
    if let Some(feed) = super::super::pending_broadcasts(state, recipient, now).await {
        if let Some(object) = payload.as_object_mut() {
            object.insert("broadcasts".to_string(), feed);
        }
    }
}

pub(super) fn job_wire_json(job: &ClaimedVerificationJob, now: f64) -> Value {
    json!({
        "job_id": job.job_id,
        "kind": job.kind,
        "backend": job.backend,
        "job_class": job.job_class,
        "memory_tier": job.memory_tier,
        "source": job.source,
        "expected_signature": job.expected_signature,
        "allow_sorry": job.allow_sorry,
        "target_module": job.target_module,
        "allowed_imports": job.allowed_imports,
        "required_imports": job.required_imports,
        "required_modules": job.required_modules,
        "overlay_modules": job.overlay_modules,
        "overlay_profile": job.overlay_profile,
        "audit_target": job.audit_target,
        "worker_id": job.worker_id,
        "lease_epoch": job.lease_epoch,
        "lease_expires_at": job.lease_expires_at,
        "lease_ttl": (job.lease_expires_at - now).max(1.0),
        "attempts": job.attempts,
        "max_attempts": job.max_attempts,
        "priority": job.priority,
        "trust_tier": job.trust_tier,
        "supports_phase_timings": true,
        "supports_execution_classes": true,
        "supports_failure_provenance": true,
    })
}

pub(super) fn build_wire_json(build: &ClaimedModuleBuildJob, now: f64) -> Value {
    json!({
        "build_key": build.build_key,
        "module": build.module,
        "backend": build.backend,
        "baseline_id": build.baseline_id,
        "image": build.image,
        "inventory_field": build.inventory_field,
        "worker_id": build.worker_id,
        "lease_epoch": build.lease_epoch,
        "lease_expires_at": build.lease_expires_at,
        "lease_ttl": (build.lease_expires_at - now).max(1.0),
        "attempts": build.attempts,
    })
}

pub(super) fn certificate_wire_json(cert: &ClaimedCertificateJob, now: f64) -> Value {
    let baseline: Value = serde_json::from_str(&cert.baseline_json).unwrap_or_else(|_| json!({}));
    json!({
        "task_id": cert.task_id,
        "merge_version": cert.merge_version,
        "source_sha256": cert.source_sha256,
        "source": cert.source,
        "module": cert.module,
        "statement": cert.statement,
        "allowed_imports": cert.allowed_imports,
        "overlay_modules": cert.overlay_modules,
        "required_imports": cert.required_imports,
        "overlay_profile": cert.overlay_profile,
        "required_profile": cert.required_profile,
        "required_modules": cert.required_modules,
        "baseline_id": cert.baseline_id,
        "baseline": baseline,
        "worker_id": cert.worker_id,
        "lease_epoch": cert.lease_epoch,
        "lease_expires_at": cert.lease_expires_at,
        "lease_ttl": (cert.lease_expires_at - now).max(1.0),
        "attempts": cert.attempts,
    })
}

pub(super) fn health_event_wire_json(record: &WorkerHealthEventRecord) -> Value {
    let mut payload = serde_json::from_str::<Value>(&record.payload_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut fallback = Map::new();
            fallback.insert("worker_id".to_string(), json!(record.worker_id));
            fallback.insert("at".to_string(), json!(record.at));
            fallback.insert("event".to_string(), json!(record.event));
            fallback
        });
    payload.insert("id".to_string(), json!(record.id));
    Value::Object(payload)
}
