//! PostgreSQL operations for legacy Lean `external_verification_jobs`
//! reservations, polling, completion, and atomic proof/decomposition settlement.

use super::helpers::{
    self, decode_external_job, find_external_job_by_key_in_tx, find_external_job_for_req_in_tx,
    record_external_verification_run, SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::repo::nodes::{execute_commit_verified_proof_in_tx, NodeWriteRepository};
use crate::{DataError, PgRepositories};
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, ExternalVerificationJobRecord, ReserveExternalJobOutcome,
};
use serde_json::{json, Value};
use sqlx::{Acquire, Row};

fn attach_worker_id(mut payload: Value, wid: Option<&str>) -> String {
    if let Some(wid) = wid {
        payload["verifier_worker_id"] = json!(wid);
    }
    payload.to_string()
}

pub(super) async fn find_external_job_by_key(
    repo: &PgRepositories,
    operation: &str,
    member_id: &str,
    agent_id: &str,
    node_id: &str,
    lease_epoch: i32,
    submission_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let job = find_external_job_by_key_in_tx(
        &mut tx,
        operation,
        member_id,
        agent_id,
        node_id,
        lease_epoch,
        submission_id,
    )
    .await?;
    tx.commit().await?;
    Ok(job)
}

pub(super) async fn reserve_external_job(
    repo: &PgRepositories,
    req: &CreateExternalVerificationJobRequest,
) -> Result<ReserveExternalJobOutcome, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;

    // Fast-path replay lookup before taking a write lock on `nodes`.
    if let Some(record) = find_external_job_for_req_in_tx(&mut tx, req).await? {
        tx.commit().await?;
        return Ok(ReserveExternalJobOutcome {
            record,
            inserted: false,
        });
    }

    // Lock the node row to serialize lease checks, attempt budgets, and
    // activity/expiry updates before inserting the reservation row.
    let node = sqlx::query(
        "SELECT status, version, lease_epoch, claimed_by, lease_expires_at,
                session_deadline_at, max_verify_attempts, verify_attempts_used
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(node) = node else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    // Lock-free MVCC replay re-check AFTER holding `nodes FOR UPDATE`: all
    // inserts for `node_id` serialize on this node lock, so any conflicting
    // row is already visible here without waiting on `external_verification_jobs`.
    // This prevents `INSERT ... ON CONFLICT` from blocking on concurrent
    // `abort_reserved_external_job` / `complete_external_job` / settlement
    // transactions that hold `external_verification_jobs -> nodes` (`40P01`).
    if let Some(record) = find_external_job_for_req_in_tx(&mut tx, req).await? {
        tx.commit().await?;
        return Ok(ReserveExternalJobOutcome {
            record,
            inserted: false,
        });
    }
    let status: String = node.try_get("status")?;
    let version: i32 = node.try_get("version")?;
    let current_epoch: i32 = node.try_get("lease_epoch")?;
    let claimed_by: Option<String> = node.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = node.try_get("lease_expires_at")?;
    let session_deadline_at: Option<f64> = node.try_get("session_deadline_at")?;
    let max_verify_attempts: Option<i32> = node.try_get("max_verify_attempts")?;
    let verify_attempts_used: i32 = node.try_get("verify_attempts_used")?;

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || current_epoch != req.lease_epoch
        || version != req.node_version
    {
        return Err(DataError::Conflict(format!(
            "stale or inactive lease for {}",
            req.operation
        )));
    }
    if session_deadline_at.is_some_and(|deadline| deadline <= req.now) {
        return Err(DataError::Conflict(
            "lease session deadline has passed".into(),
        ));
    }
    let insert_sql = format!(
        "INSERT INTO external_verification_jobs (
            job_id, operation, node_id, task_id, node_version, lease_epoch,
            agent_id, member_id, authenticated_member, instance_session,
            submission_id, explicit_submission, request_digest, payload_json,
            verifier_target, verifier_request_id, verifier_request_json,
            status, pending, result_json, created_at, updated_at
         ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10,
            $11, $12, $13, $14,
            $15, $16, $17,
            'QUEUED', TRUE, NULL, $18, $18
         )
         ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
         DO NOTHING
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let inserted = sqlx::query(&insert_sql)
        .bind(&req.job_id)
        .bind(&req.operation)
        .bind(&req.node_id)
        .bind(&req.task_id)
        .bind(req.node_version)
        .bind(req.lease_epoch)
        .bind(&req.agent_id)
        .bind(&req.member_id)
        .bind(&req.authenticated_member)
        .bind(&req.instance_session)
        .bind(&req.submission_id)
        .bind(req.explicit_submission)
        .bind(&req.request_digest)
        .bind(&req.payload_json)
        .bind(&req.verifier_target)
        .bind(&req.verifier_request_id)
        .bind(&req.verifier_request_json)
        .bind(req.now)
        .fetch_optional(&mut *tx)
        .await?;

    let outcome = if let Some(row) = inserted {
        if req.operation == "verify_draft"
            && max_verify_attempts.is_some_and(|max| verify_attempts_used >= max)
        {
            return Err(DataError::Conflict(
                "max_verify_attempts budget exhausted for this lease".into(),
            ));
        }
        let proposed_expiry = req.now + req.lease_ttl_seconds.max(60.0);
        let next_expiry = lease_expires_at
            .unwrap_or(req.now)
            .max(proposed_expiry)
            .min(session_deadline_at.unwrap_or(f64::INFINITY));
        sqlx::query(
            "UPDATE nodes
             SET initial_activity_deadline_at = NULL,
                 lease_expires_at = $1,
                 verify_attempts_used = verify_attempts_used
                     + CASE WHEN $4 = 'verify_draft' THEN 1 ELSE 0 END
             WHERE node_id = $2 AND lease_epoch = $3",
        )
        .bind(next_expiry)
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(&req.operation)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE contribution_sessions
             SET last_activity_at = GREATEST(last_activity_at, $1),
                 active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at)
             WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'",
        )
        .bind(req.now)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut *tx)
        .await?;

        ReserveExternalJobOutcome {
            record: decode_external_job(&row)?,
            inserted: true,
        }
    } else {
        let record = find_external_job_for_req_in_tx(&mut tx, req)
            .await?
            .ok_or_else(|| {
                DataError::Conflict("concurrent external verification job disappeared".into())
            })?;
        ReserveExternalJobOutcome {
            record,
            inserted: false,
        }
    };
    tx.commit().await?;
    Ok(outcome)
}

pub(super) async fn replace_decomposition_plan(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    request_id: &str,
    request_json: &str,
    payload_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "UPDATE external_verification_jobs
         SET verifier_request_id = $3, verifier_request_json = $4,
             payload_json = $5, updated_at = $6
         WHERE job_id = $1 AND verifier_request_json = $2 AND pending
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_json)
        .bind(request_id)
        .bind(request_json)
        .bind(payload_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn attach_external_job_request(
    repo: &PgRepositories,
    job_id: &str,
    verifier_request_id: &str,
    verifier_request_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let sql = format!(
        "UPDATE external_verification_jobs
         SET verifier_request_id = $2,
             verifier_request_json = $3,
             updated_at = $4
         WHERE job_id = $1 AND pending = TRUE
           AND verifier_request_id LIKE 'pending-%' AND verifier_request_json = $3
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .bind(verifier_request_id)
        .bind(verifier_request_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn abort_reserved_external_job(
    repo: &PgRepositories,
    job_id: &str,
    node_id: &str,
    lease_epoch: i32,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let operation = sqlx::query_scalar::<_, String>(
        "DELETE FROM external_verification_jobs
         WHERE job_id = $1 AND pending = TRUE
         RETURNING operation",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    if operation.as_deref() == Some("verify_draft") {
        sqlx::query(
            "UPDATE nodes
             SET verify_attempts_used = GREATEST(0, verify_attempts_used - 1)
             WHERE node_id = $1 AND lease_epoch = $2",
        )
        .bind(node_id)
        .bind(lease_epoch)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn get_external_job(
    repo: &PgRepositories,
    job_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn list_pending_external_jobs(
    repo: &PgRepositories,
    limit: i64,
) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE pending = TRUE
         ORDER BY updated_at ASC
         LIMIT $1"
    );
    let rows = sqlx::query(&sql)
        .bind(limit.clamp(1, 256))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter().map(decode_external_job).collect()
}

pub(super) async fn touch_external_job(
    repo: &PgRepositories,
    job_id: &str,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "UPDATE external_verification_jobs
         SET updated_at = $2
         WHERE job_id = $1 AND pending = TRUE",
    )
    .bind(job_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn complete_external_job(
    repo: &PgRepositories,
    job_id: &str,
    expected_request_json: &str,
    result_json: &str,
    refund_verify_attempt: bool,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let update_sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE',
             pending = FALSE,
             result_json = COALESCE(result_json, $2),
             updated_at = $3
         WHERE job_id = $1 AND pending = TRUE AND verifier_request_json = $4
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    if let Some(row) = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(now)
        .bind(expected_request_json)
        .fetch_optional(&mut *tx)
        .await?
    {
        let settled = decode_external_job(&row)?;
        if refund_verify_attempt && settled.operation == "verify_draft" {
            sqlx::query(
                "UPDATE nodes
                 SET verify_attempts_used = GREATEST(0, verify_attempts_used - 1)
                 WHERE node_id = $1 AND lease_epoch = $2",
            )
            .bind(&settled.node_id)
            .bind(settled.lease_epoch)
            .execute(&mut *tx)
            .await?;
        }
        record_external_verification_run(
            &mut tx,
            &settled,
            settled.result_json.as_deref().unwrap_or(result_json),
            now,
        )
        .await?;
        tx.commit().await?;
        return Ok(Some(settled));
    }
    let select_sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&select_sql)
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn commit_verified_proof_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitVerifiedProofRequest,
    job_id: &str,
    submission_id: &str,
    verifier_worker_id: Option<&str>,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    // Single-transaction atomic settlement: lock `external_verification_jobs`
    // row FIRST (`external_verification_jobs -> nodes -> tasks`), short-circuit
    // if another reconciler already settled it, run `commit_verified_proof`
    // inside a savepoint, and mark `DONE` in the exact same outer commit.
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = helpers::lock_job(&mut tx, job_id).await?;
    if !existing.pending {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    let commit_res = execute_commit_verified_proof_in_tx(repo, commit_req, &mut sp).await;
    let result_json = match commit_res {
        Ok(outcome) => {
            sp.commit().await?;
            attach_worker_id(
                json!({
                    "ok": true, "verified": true, "trusted": true, "compiler_checked": true,
                    "node_id": outcome.node_id, "task_id": outcome.task_id,
                    "version": outcome.version, "lease_epoch": outcome.lease_epoch,
                    "status": outcome.status, "task_ready_for_merge": outcome.task_ready_for_merge,
                    "merge_version": outcome.merge_version, "replayed": outcome.replayed,
                    "submission_id": submission_id,
                }),
                verifier_worker_id,
            )
        }
        Err(DataError::Conflict(msg)) => {
            sp.rollback().await?;
            attach_worker_id(
                json!({
                    "ok": false, "verified": false, "trusted": true, "compiler_checked": true,
                    "execution_class": "LEASE_CONFLICT", "retryable": false,
                    "error": msg, "submission_id": submission_id,
                }),
                verifier_worker_id,
            )
        }
        Err(err) => {
            let _ = sp.rollback().await;
            return Err(err);
        }
    };

    helpers::finish_locked_job(tx, job_id, &result_json, now).await
}

pub(super) async fn commit_decomposition_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
    job_id: &str,
    expected_request_json: &str,
    verifier_worker_id: Option<&str>,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    // Single-transaction atomic settlement: lock `external_verification_jobs`
    // row FIRST (`external_verification_jobs -> member_quota -> nodes -> tasks`),
    // short-circuit if another reconciler already settled it, run
    // `execute_commit_decomposition_in_tx` inside a savepoint, and mark `DONE`
    // in the exact same outer commit.
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = helpers::lock_job(&mut tx, job_id).await?;
    if !existing.pending || existing.verifier_request_json != expected_request_json {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    let commit_res = helpers::settle_decomposition(repo, commit_req, &existing, &mut sp).await;
    let result_json = match commit_res {
        Ok(outcome) => {
            sp.commit().await?;
            attach_worker_id(
                json!({
                    "ok": true, "verified": true, "trusted": true, "compiler_checked": true,
                    "decomposition": outcome,
                }),
                verifier_worker_id,
            )
        }
        Err(DataError::Conflict(msg) | DataError::NotFound(msg)) => {
            sp.rollback().await?;
            attach_worker_id(
                json!({
                    "ok": false, "verified": false, "trusted": true, "compiler_checked": true,
                    "execution_class": "LEASE_CONFLICT", "retryable": false, "error": msg,
                }),
                verifier_worker_id,
            )
        }
        Err(err) => {
            let _ = sp.rollback().await;
            return Err(err);
        }
    };

    helpers::finish_locked_job(tx, job_id, &result_json, now).await
}

pub(super) async fn commit_mock_decomposition(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
) -> Result<CommitDecompositionOutcome, DataError> {
    NodeWriteRepository::commit_decomposition(repo, commit_req).await
}
