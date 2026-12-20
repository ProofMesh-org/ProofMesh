//! Durable async verification job queueing, terminal worker-verdict sync,
//! resumable submission retries, and verified leaf-proof commits
//! (`pm-data::repo::nodes::verification`).
//!
//! Uses PostgreSQL `gen_random_uuid()` for cryptographically random 32-hex
//! `vj_*` / `sub_*` identifiers and follows the repository-wide `nodes -> tasks`
//! (and `nodes -> public_verification_jobs`) lock ordering.

mod sql;
mod verdict;

use sql::*;
use verdict::{
    decode_public_job_row, decode_public_verification_job, is_awaiting_worker,
    is_caller_authorized_for_job, is_implicit_recoverable, is_resumable_failed_job,
    merge_settled_worker_verdict, NodeBudgetSnapshot, PublicJobRow, WorkerJobVerdict,
};

use super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, insert_receipt, ReceiptKey,
    CLOSE_SESSION_ON_TERMINAL, TOUCH_SESSION_ACTIVITY,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use std::time::Instant;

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
        // Direct proof commits store a bare CommitVerifiedProofOutcome. Restore
        // the public result envelope without changing a persisted worker verdict.
        let receipt = serde_json::from_str::<Value>(&cached_json).unwrap_or(Value::Null);
        let (ok, result_json) = if req.operation == "submit_proof"
            && receipt.get("ok").is_none()
            && receipt["status"] == "VERIFIED"
        {
            (true, json!({"ok": true, "commit": receipt}).to_string())
        } else {
            (receipt["ok"] == true, cached_json)
        };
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
            .bind(Some(result_json.as_str()))
            .fetch_one(&mut *tx)
            .await?;
        // Only the public job was missing. A settled receipt needs no execution.
        let record = decode_public_verification_job(&inserted)?;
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
    crate::summary_changes::touch_node_summary_change(&mut tx, &req.node_id, &task_id).await?;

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
