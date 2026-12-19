//! Durable async verification job queueing, terminal worker-verdict sync,
//! resumable submission retries, and verified leaf-proof commits
//! (`pm-data::repo::nodes::verification`).
//!
//! Uses PostgreSQL `gen_random_uuid()` for cryptographically random 32-hex
//! `vj_*` / `sub_*` identifiers and follows the repository-wide `nodes -> tasks`
//! (and `nodes -> public_verification_jobs`) lock ordering.

use super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, insert_receipt, ReceiptKey,
    CLOSE_SESSION_ON_TERMINAL, TOUCH_SESSION_ACTIVITY,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, PgConnection, Row};
use std::time::Instant;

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
struct PublicJobRow {
    record: PublicVerificationJobRecord,
    member_id: String,
    agent_id: String,
    request_digest: String,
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

fn decode_public_verification_job(row: &PgRow) -> Result<PublicVerificationJobRecord, DataError> {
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

fn decode_public_job_row(row: &PgRow) -> Result<PublicJobRow, DataError> {
    Ok(PublicJobRow {
        record: decode_public_verification_job(row)?,
        member_id: row.try_get("member_id")?,
        agent_id: row.try_get("agent_id")?,
        request_digest: row.try_get("request_digest")?,
    })
}

async fn latest_settled_worker_job(
    db: &mut PgConnection,
    job: &PublicJobRow,
) -> Result<Option<WorkerJobVerdict>, DataError> {
    let row = sqlx::query(SELECT_LATEST_WORKER_JOB)
        .bind(&job.record.operation)
        .bind(&job.member_id)
        .bind(&job.agent_id)
        .bind(&job.record.node_id)
        .bind(job.record.lease_epoch)
        .bind(&job.record.submission_id)
        .bind(&job.request_digest)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let status: String = row.try_get("status")?;
    let execution_class: Option<String> = row.try_get("execution_class")?;
    let result_json: Option<String> = row.try_get("result_json")?;
    if !matches!(status.as_str(), "DONE" | "FAILED" | "EXPIRED") {
        return Ok(None);
    }
    let Some(result_json) = result_json.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(WorkerJobVerdict {
        status,
        execution_class,
        result_json,
    }))
}

async fn load_node_budget_snapshot(
    db: &mut PgConnection,
    node_id: &str,
) -> Result<Option<NodeBudgetSnapshot>, DataError> {
    let row = sqlx::query(SELECT_NODE_BUDGET_SNAPSHOT)
        .bind(node_id)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(NodeBudgetSnapshot {
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_epoch: row.try_get("lease_epoch")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        session_deadline_at: row.try_get("session_deadline_at")?,
        verify_attempts_used: row.try_get("verify_attempts_used")?,
        max_verify_attempts: row.try_get("max_verify_attempts")?,
    }))
}

async fn sync_terminal_verification_job(
    db: &mut PgConnection,
    job: PublicJobRow,
    locked_node: Option<&NodeBudgetSnapshot>,
    now: f64,
) -> Result<PublicJobRow, DataError> {
    if !is_awaiting_worker(&job.record.status, job.record.result_json.as_deref()) {
        return Ok(job);
    }
    let Some(parked_raw) = job.record.result_json.as_deref() else {
        return Ok(job);
    };
    let Some(worker) = latest_settled_worker_job(&mut *db, &job).await? else {
        return Ok(job);
    };

    let fetched_node = if locked_node.is_none() && parked_raw.contains("\"budget\"") {
        load_node_budget_snapshot(&mut *db, &job.record.node_id).await?
    } else {
        None
    };
    let node_ref = locked_node.or(fetched_node.as_ref());

    let Some((updated_json, suggested_action)) = merge_settled_worker_verdict(
        parked_raw,
        &worker,
        &job.agent_id,
        job.record.lease_epoch,
        node_ref,
        now,
    ) else {
        return Ok(job);
    };

    let updated = sqlx::query(CAS_SYNC_PUBLIC_VERIFICATION_JOB)
        .bind(&updated_json)
        .bind(&job.record.job_id)
        .bind(parked_raw)
        .fetch_optional(&mut *db)
        .await?;
    let Some(updated_row) = updated else {
        let fresh = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL)
            .bind(&job.record.job_id)
            .fetch_optional(&mut *db)
            .await?;
        return match fresh {
            Some(r) => decode_public_job_row(&r),
            None => Ok(job),
        };
    };

    let error_msg: String = suggested_action.chars().take(512).collect();
    sqlx::query(MARK_SUBMISSION_ATTEMPT_FAILED)
        .bind(&error_msg)
        .bind(now)
        .bind(&job.record.operation)
        .bind(&job.member_id)
        .bind(&job.agent_id)
        .bind(&job.record.node_id)
        .bind(job.record.lease_epoch)
        .bind(&job.record.submission_id)
        .bind(&job.request_digest)
        .execute(&mut *db)
        .await?;

    let decoded = decode_public_job_row(&updated_row)?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let stale_exec_class = worker.status == "DONE"
            && serde_json::from_str::<Value>(&updated_json)
                .ok()
                .and_then(|v| {
                    v.get("execution_class")
                        .and_then(Value::as_str)
                        .map(|s| matches!(s, "ENV_FAULT" | "TRANSPORT"))
                })
                .unwrap_or(false);
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.verify_sync.done")
            .outcome(CheckpointOutcome::Ok)
            .job_id(Some(decoded.record.job_id.as_str()))
            .submission_id(Some(decoded.record.submission_id.as_str()))
            .node_id(Some(decoded.record.node_id.as_str()))
            .lease_epoch(Some(decoded.record.lease_epoch))
            .member_id(Some(decoded.member_id.as_str()))
            .transition(Some("FAILED:pending"), Some(decoded.record.status.as_str()))
            .anomaly_if(stale_exec_class, "stale_exec_class_on_done")
            .detail_kv("worker_status", json!(worker.status))
            .detail_kv("worker_execution_class", json!(worker.execution_class));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(decoded)
}

async fn start_submission_attempt(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    now: f64,
    is_draft: bool,
) -> Result<(), DataError> {
    if check_receipt_replay(&mut *db, key, request_digest)
        .await?
        .is_some()
    {
        return Ok(());
    }
    sqlx::query(UPSERT_SUBMISSION_ATTEMPT_QUEUED)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .bind(request_digest)
        .bind(now)
        .bind(i32::from(is_draft))
        .execute(&mut *db)
        .await?;
    Ok(())
}

pub(super) async fn enqueue_verification_job(
    repo: &PgRepositories,
    req: &EnqueueVerificationJobRequest,
) -> Result<PublicVerificationJobRecord, DataError> {
    let started = Instant::now();
    if !matches!(req.operation.as_str(), "verify_draft" | "submit_proof") {
        return Err(DataError::Conflict(
            "operation must be verify_draft or submit_proof".into(),
        ));
    }

    let mut tx = repo.pool.begin_read_write().await?;
    let policy = current_schedule_policy(&mut tx, req.now).await?;

    let node_row = sqlx::query(LOCK_NODE_FOR_VERIFY)
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(node_row) = node_row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = node_row.try_get("task_id")?;
    let version: i32 = node_row.try_get("version")?;
    let node_snapshot = NodeBudgetSnapshot {
        status: node_row.try_get("status")?,
        claimed_by: node_row.try_get("claimed_by")?,
        lease_epoch: node_row.try_get("lease_epoch")?,
        lease_expires_at: node_row.try_get("lease_expires_at")?,
        session_deadline_at: node_row.try_get("session_deadline_at")?,
        verify_attempts_used: node_row.try_get("verify_attempts_used")?,
        max_verify_attempts: node_row.try_get("max_verify_attempts")?,
    };
    let current_epoch = node_snapshot.lease_epoch;

    let lease_is_active = |epoch: i32| {
        node_snapshot.status == "LEASED"
            && node_snapshot.claimed_by.as_deref() == Some(req.agent_id.as_str())
            && node_snapshot
                .lease_expires_at
                .is_some_and(|exp| exp > req.now)
            && epoch == current_epoch
    };

    // 1. Resolve existing `public_verification_jobs` row (explicit key or legacy implicit recovery).
    let (effective_epoch, submission_id, existing) = if req.explicit_submission {
        let epoch = req.lease_epoch.unwrap_or(current_epoch);
        let sub_id = match &req.submission_id {
            Some(explicit_id) => explicit_id.clone(),
            None => {
                sqlx::query_scalar("SELECT 'sub_' || replace(gen_random_uuid()::text, '-', '')")
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        let row = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_KEY)
            .bind(&req.operation)
            .bind(&req.member_id)
            .bind(&req.agent_id)
            .bind(&req.node_id)
            .bind(epoch)
            .bind(&sub_id)
            .fetch_optional(&mut *tx)
            .await?;
        let found = row.as_ref().map(decode_public_job_row).transpose()?;
        (epoch, sub_id, found)
    } else {
        if !lease_is_active(current_epoch) {
            return Err(DataError::Conflict(
                "active lease required for verification submission".into(),
            ));
        }
        let candidates = sqlx::query(SELECT_IMPLICIT_RECOVERABLE_PUBLIC_JOBS)
            .bind(&req.operation)
            .bind(&req.member_id)
            .bind(&req.agent_id)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(&req.request_digest)
            .bind(&req.authenticated_member)
            .bind(&req.instance_session)
            .fetch_all(&mut *tx)
            .await?;
        let mut matched: Option<PublicJobRow> = None;
        for row in &candidates {
            let decoded = decode_public_job_row(row)?;
            if is_implicit_recoverable(decoded.record.result_json.as_deref()) {
                matched = Some(decoded);
                break;
            }
        }
        if let Some(found) = matched {
            let sub_id = found.record.submission_id.clone();
            (current_epoch, sub_id, Some(found))
        } else {
            let sub_id = match &req.submission_id {
                Some(id) => id.clone(),
                None => {
                    sqlx::query_scalar("SELECT 'sub_' || replace(gen_random_uuid()::text, '-', '')")
                        .fetch_one(&mut *tx)
                        .await?
                }
            };
            (current_epoch, sub_id, None)
        }
    };

    if let Some(existing_row) = existing {
        // Authorize BEFORE checking digest or mutating so cross-session callers cannot
        // requeue another caller's failed job or probe digest mismatches (`service.py:3909`).
        if !is_caller_authorized_for_job(req, &existing_row.record) {
            tx.commit().await?;
            return Ok(existing_row.record);
        }
        if existing_row.request_digest != req.request_digest {
            return Err(DataError::Conflict(
                "SUBMISSION_CONFLICT: submission_id already used with different arguments".into(),
            ));
        }

        // Synchronize any settled worker verdict before evaluating resumability (`service.py:3912`).
        let synced =
            sync_terminal_verification_job(&mut tx, existing_row, Some(&node_snapshot), req.now)
                .await?;
        if is_resumable_failed_job(
            &synced.record.status,
            synced.record.exception_type.as_deref(),
            synced.record.result_json.as_deref(),
        ) {
            if !lease_is_active(effective_epoch) {
                return Err(DataError::Conflict(
                    "active lease required for verification submission".into(),
                ));
            }
            let renewed_until =
                capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds.max(1.0));
            // Keep rolling lease alive without double-charging `verify_attempts_used`.
            sqlx::query(TOUCH_NODE_FOR_VERIFY)
                .bind(renewed_until)
                .bind(0_i32)
                .bind(&req.node_id)
                .bind(current_epoch)
                .bind(version)
                .execute(&mut *tx)
                .await?;
            sqlx::query(TOUCH_SESSION_ACTIVITY)
                .bind(req.now)
                .bind(&req.node_id)
                .bind(current_epoch)
                .execute(&mut *tx)
                .await?;

            let attempt_key = ReceiptKey {
                operation: &req.operation,
                member_id: &req.member_id,
                agent_id: &req.agent_id,
                node_id: &req.node_id,
                lease_epoch: effective_epoch,
                submission_id: &synced.record.submission_id,
            };
            start_submission_attempt(
                &mut tx,
                &attempt_key,
                &req.request_digest,
                req.now,
                req.operation == "verify_draft",
            )
            .await?;

            let requeued = sqlx::query(REQUEUE_PUBLIC_VERIFICATION_JOB)
                .bind(&req.request_json)
                .bind(&synced.record.job_id)
                .fetch_one(&mut *tx)
                .await?;
            let mut record = decode_public_verification_job(&requeued)?;
            if repo.native_verification {
                super::runner::dispatch(&mut tx, req, &mut record).await?;
            }
            emit_notify(
                &mut tx,
                &repo.notify_channel,
                &format!("public_verification_queued:{}", record.job_id),
            )
            .await?;
            tx.commit().await?;
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.enqueue.done")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .task_id(Some(task_id.as_str()))
                    .node_id(Some(record.node_id.as_str()))
                    .lease_epoch(Some(record.lease_epoch))
                    .submission_id(Some(record.submission_id.as_str()))
                    .job_id(Some(record.job_id.as_str()))
                    .member_id(Some(req.member_id.as_str()))
                    .transition(Some("FAILED"), Some("QUEUED"))
                    .detail_kv("native_worker", json!(repo.native_verification))
                    .detail_kv("operation", json!(record.operation))
                    .detail_kv("requeued", json!(true))
                    .detail_kv("replayed", json!(false));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            return Ok(record);
        }

        tx.commit().await?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.enqueue.done")
                .outcome(CheckpointOutcome::Ok)
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .task_id(Some(task_id.as_str()))
                .node_id(Some(synced.record.node_id.as_str()))
                .lease_epoch(Some(synced.record.lease_epoch))
                .submission_id(Some(synced.record.submission_id.as_str()))
                .job_id(Some(synced.record.job_id.as_str()))
                .member_id(Some(req.member_id.as_str()))
                .detail_kv("operation", json!(synced.record.operation))
                .detail_kv("status", json!(synced.record.status))
                .detail_kv("requeued", json!(false))
                .detail_kv("replayed", json!(true));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        return Ok(synced.record);
    }

    // 2. Check durable submission_receipts BEFORE lease check so post-release retries replay.
    let receipt_key = ReceiptKey {
        operation: &req.operation,
        member_id: &req.member_id,
        agent_id: &req.agent_id,
        node_id: &req.node_id,
        lease_epoch: effective_epoch,
        submission_id: &submission_id,
    };
    if let Some(cached_json) =
        check_receipt_replay(&mut tx, &receipt_key, &req.request_digest).await?
    {
        let ok = serde_json::from_str::<Value>(&cached_json)
            .ok()
            .and_then(|v| v.get("ok").and_then(Value::as_bool))
            .unwrap_or(false);
        let job_status = if ok { "DONE" } else { "FAILED" };
        let inserted = sqlx::query(INSERT_PUBLIC_VERIFICATION_JOB)
            .bind(&req.operation)
            .bind(&req.member_id)
            .bind(&req.authenticated_member)
            .bind(&req.instance_session)
            .bind(&req.agent_id)
            .bind(&req.node_id)
            .bind(version)
            .bind(effective_epoch)
            .bind(&submission_id)
            .bind(&req.request_digest)
            .bind(Option::<&str>::None)
            .bind(i32::from(req.explicit_submission))
            .bind(job_status)
            .bind(Some(cached_json.as_str()))
            .fetch_one(&mut *tx)
            .await?;
        let mut record = decode_public_verification_job(&inserted)?;
        if repo.native_verification {
            super::runner::dispatch(&mut tx, req, &mut record).await?;
        }
        tx.commit().await?;
        return Ok(record);
    }

    // 3. Enforce strict active lease CAS fencing.
    if !lease_is_active(effective_epoch) {
        return Err(DataError::Conflict(
            "active lease required for verification submission".into(),
        ));
    }

    let is_draft = req.operation == "verify_draft";
    if is_draft
        && node_snapshot
            .max_verify_attempts
            .is_some_and(|max| node_snapshot.verify_attempts_used >= max)
    {
        return Err(DataError::Conflict(
            "verify attempt budget exhausted; call save_checkpoint(release=true) or \
             report_failure"
                .into(),
        ));
    }

    let renewed_until = capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds.max(1.0));
    sqlx::query(TOUCH_NODE_FOR_VERIFY)
        .bind(renewed_until)
        .bind(i32::from(is_draft))
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(version)
        .execute(&mut *tx)
        .await?;

    sqlx::query(TOUCH_SESSION_ACTIVITY)
        .bind(req.now)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut *tx)
        .await?;

    start_submission_attempt(
        &mut tx,
        &receipt_key,
        &req.request_digest,
        req.now,
        is_draft,
    )
    .await?;

    let inserted = sqlx::query(INSERT_PUBLIC_VERIFICATION_JOB)
        .bind(&req.operation)
        .bind(&req.member_id)
        .bind(&req.authenticated_member)
        .bind(&req.instance_session)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(version)
        .bind(current_epoch)
        .bind(&submission_id)
        .bind(&req.request_digest)
        .bind(Some(req.request_json.as_str()))
        .bind(i32::from(req.explicit_submission))
        .bind("QUEUED")
        .bind(Option::<&str>::None)
        .fetch_one(&mut *tx)
        .await?;

    let mut record = decode_public_verification_job(&inserted)?;
    if repo.native_verification {
        super::runner::dispatch(&mut tx, req, &mut record).await?;
    }
    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("public_verification_queued:{}", record.job_id),
    )
    .await?;
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.enqueue.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(task_id.as_str()))
            .node_id(Some(record.node_id.as_str()))
            .lease_epoch(Some(record.lease_epoch))
            .submission_id(Some(record.submission_id.as_str()))
            .job_id(Some(record.job_id.as_str()))
            .member_id(Some(req.member_id.as_str()))
            .transition(None::<&str>, Some("QUEUED"))
            .detail_kv("native_worker", json!(repo.native_verification))
            .detail_kv("operation", json!(record.operation))
            .detail_kv("requeued", json!(false))
            .detail_kv("replayed", json!(false));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(record)
}

pub(super) async fn get_verification_job(
    repo: &PgRepositories,
    job_id: &str,
    now: f64,
) -> Result<Option<PublicVerificationJobRecord>, DataError> {
    let mut ro_tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL)
        .bind(job_id)
        .fetch_optional(&mut *ro_tx)
        .await?;
    let Some(row) = row else {
        ro_tx.commit().await?;
        return Ok(None);
    };
    let job = decode_public_job_row(&row)?;
    let settled = is_awaiting_worker(&job.record.status, job.record.result_json.as_deref())
        && latest_settled_worker_job(&mut ro_tx, &job).await?.is_some();
    ro_tx.commit().await?;
    if !settled {
        return Ok(Some(job.record));
    }

    let mut rw_tx = repo.pool.begin_read_write().await?;
    let current = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL_FOR_UPDATE)
        .bind(job_id)
        .fetch_optional(&mut *rw_tx)
        .await?;
    let Some(current) = current else {
        rw_tx.commit().await?;
        return Ok(None);
    };
    let synced =
        sync_terminal_verification_job(&mut rw_tx, decode_public_job_row(&current)?, None, now)
            .await?;
    rw_tx.commit().await?;
    Ok(Some(synced.record))
}

pub(super) async fn commit_verified_proof(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let tx = repo.pool.begin_read_write().await?;
    commit_in_transaction(repo, req, tx).await
}

pub(super) async fn commit_in_transaction(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let started = Instant::now();
    let row = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = row.try_get("task_id")?;
    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "submit_proof",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch,
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: CommitVerifiedProofOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt proof receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || current_epoch != req.lease_epoch
        || version != req.expected_version
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for submit_proof".into(),
        ));
    }

    let imports_json = serde_json::to_string(&req.imports)
        .map_err(|e| DataError::Decode(format!("encode imports: {e}")))?;
    let updated = sqlx::query(COMMIT_VERIFIED_LEAF_NODE)
        .bind(&imports_json)
        .bind(&req.proof_body)
        .bind(&req.helpers)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "concurrent node mutation during commit_verified_proof".into(),
        ));
    }

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    sqlx::query(CLOSE_SESSION_ON_TERMINAL)
        .bind("VERIFIED")
        .bind(req.now)
        .bind(req.input_tokens.max(0))
        .bind(req.output_tokens.max(0))
        .bind(total_tokens)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut *tx)
        .await?;

    // Global lock order `nodes -> tasks`: serialize task-level terminal readiness checks
    // on the single `tasks` row so concurrent completion of the final leaves always sees
    // a fresh READ COMMITTED snapshot and bumps `merge_version` exactly once.
    let current_merge_version: i32 =
        sqlx::query_scalar("SELECT merge_version FROM tasks WHERE task_id = $1 FOR UPDATE")
            .bind(&task_id)
            .fetch_one(&mut *tx)
            .await?;

    let non_terminal_exists: bool = sqlx::query_scalar(HAS_NON_TERMINAL_TASK_NODE)
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await?;
    let task_ready_for_merge = !non_terminal_exists;
    let merge_version: i32 = if task_ready_for_merge {
        sqlx::query_scalar(
            "UPDATE tasks SET merge_version = merge_version + 1
             WHERE task_id = $1 RETURNING merge_version",
        )
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await?
    } else {
        current_merge_version
    };

    let outcome = CommitVerifiedProofOutcome {
        node_id: req.node_id.clone(),
        task_id,
        version,
        lease_epoch: current_epoch,
        status: "VERIFIED".into(),
        task_ready_for_merge,
        merge_version,
        replayed: false,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode proof receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "submit_proof",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("node_verified:{}", req.node_id),
    )
    .await?;
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.commit_proof.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(outcome.task_id.as_str()))
            .node_id(Some(outcome.node_id.as_str()))
            .lease_epoch(Some(outcome.lease_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some("LEASED"), Some("VERIFIED"))
            .anomaly_if(
                !repo.native_verification && req.submission_id.is_some(),
                "submission_attempt_left_open",
            )
            .detail_kv("merge_version", json!(outcome.merge_version))
            .detail_kv("task_ready_for_merge", json!(outcome.task_ready_for_merge))
            .detail_kv("replayed", json!(false));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}

const LOCK_NODE_FOR_VERIFY: &str = "
SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at,
       session_deadline_at, max_verify_attempts, verify_attempts_used
FROM nodes
WHERE node_id = $1
FOR UPDATE";

const SELECT_NODE_BUDGET_SNAPSHOT: &str = "
SELECT status, claimed_by, lease_epoch, lease_expires_at,
       session_deadline_at, max_verify_attempts, verify_attempts_used
FROM nodes
WHERE node_id = $1";

const SELECT_PUBLIC_VERIFICATION_JOB_BY_KEY: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6
FOR UPDATE";

const SELECT_IMPLICIT_RECOVERABLE_PUBLIC_JOBS: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND request_digest = $6
  AND authenticated_member IS NOT DISTINCT FROM $7
  AND instance_session IS NOT DISTINCT FROM $8
  AND explicit_submission = 0
  AND status = 'FAILED'
  AND result_json IS NOT NULL
ORDER BY seq DESC
FOR UPDATE";

const SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE job_id = $1";

const SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL_FOR_UPDATE: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE job_id = $1
FOR UPDATE";

const SELECT_LATEST_WORKER_JOB: &str = "
SELECT status, execution_class, result_json
FROM verification_jobs
WHERE submission_operation = $1
  AND submission_member_id = $2
  AND submission_agent_id = $3
  AND node_id = $4
  AND submission_lease_epoch = $5
  AND submission_id = $6
  AND submission_request_digest = $7
ORDER BY seq DESC
LIMIT 1";

const CAS_SYNC_PUBLIC_VERIFICATION_JOB: &str = "
UPDATE public_verification_jobs
SET result_json = $1
WHERE job_id = $2
  AND status = 'FAILED'
  AND result_json = $3
RETURNING job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
          submission_id, authenticated_member, instance_session, explicit_submission,
          result_json, exception_type, request_digest";

const REQUEUE_PUBLIC_VERIFICATION_JOB: &str = "
UPDATE public_verification_jobs
SET status = 'QUEUED',
    request_json = $1,
    result_json = NULL,
    exception_type = NULL,
    runner = NULL,
    runner_expires_at = NULL
WHERE job_id = $2
RETURNING job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
          authenticated_member, instance_session, explicit_submission, result_json,
          exception_type";

const INSERT_PUBLIC_VERIFICATION_JOB: &str = "
INSERT INTO public_verification_jobs(
    job_id, operation, member_id, authenticated_member, instance_session, agent_id,
    node_id, node_version, lease_epoch, submission_id, request_digest, request_json,
    explicit_submission, status, result_json
) VALUES (
    'vj_' || replace(gen_random_uuid()::text, '-', ''),
    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14
)
RETURNING job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
          authenticated_member, instance_session, explicit_submission, result_json,
          exception_type";

const TOUCH_NODE_FOR_VERIFY: &str = "
UPDATE nodes
SET initial_activity_deadline_at = NULL,
    lease_expires_at = $1,
    verify_attempts_used = verify_attempts_used + $2
WHERE node_id = $3 AND lease_epoch = $4 AND version = $5";

const UPSERT_SUBMISSION_ATTEMPT_QUEUED: &str = "
INSERT INTO submission_attempts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, state, error, created_at, updated_at, draft_reserved
) VALUES ($1, $2, $3, $4, $5, $6, $7, 'QUEUED', '', $8, $8, $9)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO UPDATE SET
    request_digest = EXCLUDED.request_digest,
    state = 'QUEUED',
    error = '',
    draft_reserved = CASE
        WHEN submission_attempts.request_digest = EXCLUDED.request_digest
        THEN submission_attempts.draft_reserved
        ELSE 0
    END,
    created_at = CASE
        WHEN submission_attempts.request_digest = EXCLUDED.request_digest
        THEN submission_attempts.created_at
        ELSE EXCLUDED.created_at
    END,
    updated_at = EXCLUDED.updated_at
WHERE submission_attempts.state = 'FAILED'";

const MARK_SUBMISSION_ATTEMPT_FAILED: &str = "
UPDATE submission_attempts
SET state = CASE WHEN state = 'DONE' THEN 'DONE' ELSE 'FAILED' END,
    error = CASE WHEN state = 'DONE' THEN error ELSE $1 END,
    updated_at = $2
WHERE operation = $3
  AND member_id = $4
  AND agent_id = $5
  AND node_id = $6
  AND lease_epoch = $7
  AND submission_id = $8
  AND request_digest = $9";

const COMMIT_VERIFIED_LEAF_NODE: &str = "
UPDATE nodes
SET status = 'VERIFIED',
    imports = $1,
    verified_body = $2,
    verified_helpers = $3,
    glue_proof = NULL,
    glue_helpers = '',
    claimed_by = NULL,
    lease_expires_at = NULL,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";
