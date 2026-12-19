//! Pure verification-job verdict reconciliation, budget calculation, and row
//! decoders (`pm-data::repo::nodes::verification::verdict`).

use crate::DataError;
use pm_domain::*;
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Row};

/// Snapshot of node lease & draft budget columns used for `session_budget` recomputation.
#[derive(Debug, Clone)]
pub(crate) struct NodeBudgetSnapshot {
    pub status: String,
    pub claimed_by: Option<String>,
    pub lease_epoch: i32,
    pub lease_expires_at: Option<f64>,
    pub session_deadline_at: Option<f64>,
    pub verify_attempts_used: i32,
    pub max_verify_attempts: Option<i32>,
}

/// Settled terminal worker job row from `verification_jobs`.
#[derive(Debug, Clone)]
pub(crate) struct WorkerJobVerdict {
    pub status: String,
    pub execution_class: Option<String>,
    pub result_json: String,
}

#[derive(Debug, Clone)]
pub(super) struct PublicJobRow {
    pub(super) record: PublicVerificationJobRecord,
    pub(super) member_id: String,
    pub(super) agent_id: String,
    pub(super) request_digest: String,
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            n.as_i64().is_some_and(|i| i != 0)
                || n.as_u64().is_some_and(|u| u != 0)
                || n.as_f64().is_some_and(|f| f != 0.0)
        }
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    }
}

/// Whether a failed public job is parked awaiting a remote worker retry
/// (`proofmesh/service.py::_awaiting_worker`).
pub(crate) fn is_awaiting_worker(status: &str, result_json: Option<&str>) -> bool {
    if status != "FAILED" {
        return false;
    }
    let Some(raw) = result_json.filter(|s| !s.is_empty()) else {
        return false;
    };
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|v| json_truthy(v.get("verification_pending")))
}

/// Whether a failed public job still invites another attempt for this submission
/// (`proofmesh/service.py:3913` + `_resumable`).
pub(crate) fn is_resumable_failed_job(
    status: &str,
    exception_type: Option<&str>,
    result_json: Option<&str>,
) -> bool {
    if status != "FAILED" || exception_type.is_some_and(|e| !e.is_empty()) {
        return false;
    }
    let Some(raw) = result_json.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    json_truthy(val.get("verification_pending"))
        || json_truthy(val.get("retryable"))
        || val.get("execution_class").and_then(Value::as_str) == Some("TRANSPORT")
}

/// Whether a legacy implicit submission row is eligible for recovery by resending
/// the same proof on the same lease (`proofmesh/service.py:3900-3903`).
pub(crate) fn is_implicit_recoverable(result_json: Option<&str>) -> bool {
    let Some(raw) = result_json.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    json_truthy(val.get("verification_pending"))
        || (val.get("execution_class").and_then(Value::as_str) == Some("ENV_FAULT")
            && !json_truthy(val.get("retryable")))
}

/// Check caller authorization before mutating or surfacing digest conflicts on an
/// existing `public_verification_jobs` row (`proofmesh/service.py::_authorize_verification_job`).
pub(crate) fn is_caller_authorized_for_job(
    req: &EnqueueVerificationJobRequest,
    job: &PublicVerificationJobRecord,
) -> bool {
    if let Some(ref inst) = req.instance_session {
        return job.instance_session.as_deref() == Some(inst.as_str())
            && req.authenticated_member == job.authenticated_member;
    }
    match req.caller_role.as_deref() {
        Some("admin") => true,
        Some("planner" | "prover") => req.authenticated_member == job.authenticated_member,
        Some(_) => false,
        None => {
            req.authenticated_member == job.authenticated_member
                && req.instance_session == job.instance_session
        }
    }
}

fn compute_session_budget(node: &NodeBudgetSnapshot, now: f64) -> Option<Value> {
    let deadline = node.session_deadline_at.or(node.lease_expires_at)?;
    let remaining = deadline - now;
    let configured = node.session_deadline_at.is_some() || node.max_verify_attempts.is_some();
    let mut warnings: Vec<&str> = Vec::new();
    if node.session_deadline_at.is_some() && remaining <= 180.0 {
        warnings.push("TIME_LOW");
    }
    if node.max_verify_attempts.is_some_and(|maximum| {
        maximum > 0 && (f64::from(node.verify_attempts_used) / f64::from(maximum)) >= 0.7
    }) {
        warnings.push("VERIFY_BUDGET_LOW");
    }
    let reminder = if configured {
        ""
    } else {
        "No session time or draft verification limit set. You may optionally pass \
         available_minutes or max_verify_attempts next time, or configure client-side limits. \
         The rolling inactivity lease still applies."
    };
    Some(json!({
        "session_deadline_at": node.session_deadline_at,
        "remaining_seconds": (remaining.trunc() as i64).max(0),
        "verify_attempts_used": node.verify_attempts_used,
        "max_verify_attempts": node.max_verify_attempts,
        "token_budget": Value::Null,
        "lease_policy": "rolling_inactivity",
        "limits_configured": configured,
        "warnings": warnings,
        "reminder": reminder,
    }))
}

/// Merge a settled worker job verdict onto a parked `verification_pending` public
/// receipt (`proofmesh/service.py::_sync_terminal_verification_job`).
///
/// Returns `Some((updated_result_json, suggested_action))` when both payloads are
/// JSON objects.
pub(crate) fn merge_settled_worker_verdict(
    parked_result_json: &str,
    worker: &WorkerJobVerdict,
    agent_id: &str,
    lease_epoch: i32,
    node: Option<&NodeBudgetSnapshot>,
    now: f64,
) -> Option<(String, String)> {
    let Value::Object(mut result) = serde_json::from_str::<Value>(parked_result_json).ok()? else {
        return None;
    };
    let Value::Object(verdict) = serde_json::from_str::<Value>(&worker.result_json).ok()? else {
        return None;
    };

    result.remove("verification_pending");
    result.remove("environment_unavailable");
    result.insert("ok".into(), Value::Bool(false));
    result.remove("failure_stage");
    result.remove("failure_source");

    let suggested_action = if worker.status == "DONE" {
        result.insert("retryable".into(), Value::Bool(true));
        result.insert("counts_toward_job_outcome".into(), Value::Bool(false));
        let action = if json_truthy(verdict.get("ok")) {
            "Verification passed on a verifier worker after this receipt stopped waiting; \
             resubmit the same request to collect the result."
        } else {
            "Verification finished on a verifier worker after this receipt stopped waiting; \
             resubmit the same request to collect the verdict."
        }
        .to_string();
        result.insert("suggested_action".into(), Value::String(action.clone()));
        for key in [
            "errors",
            "diagnostic",
            "lean_error_digest",
            "compiler_checked",
            "verifiable_fact",
            "backend",
            "resource_limits",
            "peak_rss_mb",
            "duration_ms",
            "queue_wait_ms",
            "container_startup_ms",
            "lean_compile_ms",
        ] {
            if let Some(val) = verdict.get(key) {
                result.insert(key.into(), val.clone());
            }
        }
        action
    } else {
        let exec_class = verdict
            .get("execution_class")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .cloned()
            .or_else(|| worker.execution_class.clone().map(Value::String))
            .unwrap_or(Value::Null);
        result.insert("execution_class".into(), exec_class);
        result.insert(
            "retryable".into(),
            Value::Bool(json_truthy(verdict.get("retryable"))),
        );
        result.insert(
            "counts_toward_job_outcome".into(),
            Value::Bool(json_truthy(verdict.get("counts_toward_job_outcome"))),
        );
        let action = verdict
            .get("suggested_action")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Verification failed after exhausting retries.")
            .to_string();
        result.insert("suggested_action".into(), Value::String(action.clone()));
        for key in [
            "resource_limits",
            "peak_rss_mb",
            "duration_ms",
            "queue_wait_ms",
            "container_startup_ms",
            "lean_compile_ms",
            "compiler_checked",
            "verifiable_fact",
            "backend",
            "cache_hit",
            "errors",
            "diagnostic",
            "lean_error_digest",
        ] {
            if let Some(val) = verdict.get(key) {
                result.insert(key.into(), val.clone());
            }
        }
        action
    };

    if result.contains_key("budget") {
        let held = node.is_some_and(|n| {
            n.status == "LEASED"
                && n.claimed_by.as_deref() == Some(agent_id)
                && n.lease_epoch == lease_epoch
                && n.lease_expires_at.is_some_and(|exp| exp > now)
        });
        if let Some(budget) = held
            .then(|| node.and_then(|n| compute_session_budget(n, now)))
            .flatten()
        {
            result.insert("budget".into(), budget);
        } else {
            result.remove("budget");
        }
    }

    result.remove("diagnostic_locations");
    let encoded = serde_json::to_string(&Value::Object(result)).ok()?;
    Some((encoded, suggested_action))
}

pub(super) fn decode_public_verification_job(
    row: &PgRow,
) -> Result<PublicVerificationJobRecord, DataError> {
    let explicit: i32 = row.try_get("explicit_submission")?;
    let result_json: Option<String> = row.try_get("result_json")?;
    Ok(PublicVerificationJobRecord {
        job_id: row.try_get("job_id")?,
        operation: row.try_get("operation")?,
        status: row.try_get("status")?,
        pending: result_json.is_none(),
        node_id: row.try_get("node_id")?,
        node_version: row.try_get("node_version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        submission_id: row.try_get("submission_id")?,
        authenticated_member: row.try_get("authenticated_member")?,
        instance_session: row.try_get("instance_session")?,
        explicit_submission: explicit != 0,
        result_json,
        exception_type: row.try_get("exception_type")?,
    })
}

pub(super) fn decode_public_job_row(row: &PgRow) -> Result<PublicJobRow, DataError> {
    Ok(PublicJobRow {
        record: decode_public_verification_job(row)?,
        member_id: row.try_get("member_id")?,
        agent_id: row.try_get("agent_id")?,
        request_digest: row.try_get("request_digest")?,
    })
}
