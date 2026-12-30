//! Acyclic savepoint-fenced settlement for `external_verification_jobs`
//! (`BLIND-J5-07`, `C-062`).
//!
//! Global lock order:
//! `github_members -> member_quota -> prover_instances -> child ID keys (asc) -> nodes (asc) -> tasks -> external_verification_jobs`.

use super::helpers::{
    decode_external_job, record_external_verification_run, settle_decomposition,
    SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::repo::nodes::execute_commit_verified_proof_in_tx;
use crate::{DataError, PgRepositories};
use pm_domain::{
    format_decomposition_job_result, format_verified_proof_job_result, CommitDecompositionRequest,
    CommitVerifiedProofRequest, ExternalVerificationJobRecord,
};
use sqlx::Acquire;

async fn fetch_job_unlocked_opt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

async fn fetch_job_unlocked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<ExternalVerificationJobRecord, DataError> {
    fetch_job_unlocked_opt(tx, job_id)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))
}

async fn update_pending_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
    expected_request_json: Option<&str>,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let update_sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE',
             pending = FALSE,
             result_json = $2,
             updated_at = $3
         WHERE job_id = $1 AND pending = TRUE
           AND ($4::text IS NULL OR verifier_request_json = $4)
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(now)
        .bind(expected_request_json)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

/// Abort a freshly reserved external verification job in canonical lock order
/// (`nodes -> external_verification_jobs`) so it can never AB-BA deadlock with
/// `reserve_external_job`.
pub(super) async fn abort_reserved_external_job(
    repo: &PgRepositories,
    job_id: &str,
    node_id: &str,
    lease_epoch: i32,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
    let operation = sqlx::query_scalar::<_, String>(
        "DELETE FROM external_verification_jobs
         WHERE job_id = $1 AND node_id = $2 AND lease_epoch = $3
           AND pending AND verifier_request_id LIKE 'pending-%'
         RETURNING operation",
    )
    .bind(job_id)
    .bind(node_id)
    .bind(lease_epoch)
    .fetch_optional(&mut *tx)
    .await?;
    if operation.as_deref() == Some("submit_proof") {
        // A definite enqueue rejection restores the untouched original lease.
        sqlx::query(
            "UPDATE nodes SET status = 'LEASED', verifying_job_id = NULL
                     WHERE node_id = $1 AND verifying_job_id = $2 AND lease_epoch = $3",
        )
        .bind(node_id)
        .bind(job_id)
        .bind(lease_epoch)
        .execute(&mut *tx)
        .await?;
    }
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

/// The audit INSERT takes KEY SHARE on nodes through its foreign key. Acquire
/// the parent first, even without a draft refund, so it cannot wait on a
/// transaction that already holds the node and is about to update the job.
async fn lock_job_node(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<(), DataError> {
    sqlx::query(
        "SELECT 1 FROM nodes n JOIN external_verification_jobs j USING (node_id)
         WHERE j.job_id = $1 AND j.pending FOR UPDATE OF n",
    )
    .bind(job_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(())
}

// Called only by the winner of the pending -> DONE transition, with the
// node already locked. A replan may have detached this particular job.
async fn end_failed_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ExternalVerificationJobRecord,
    now: f64,
) -> Result<(), DataError> {
    if job.operation != "submit_proof" {
        return Ok(());
    }
    let rejected = job
        .result_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .is_some_and(|v| v["execution_class"] == "PROOF_REJECTED");
    sqlx::query(
        "WITH reopened AS (
            UPDATE nodes SET status = 'OPEN', verifying_job_id = NULL, lease_started_at = NULL,
                claimed_by = NULL, lease_expires_at = NULL, lease_released_at = $1,
                initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
            WHERE node_id = $2 AND verifying_job_id = $3 AND version = $4
              AND lease_epoch = $5 AND claimed_by = $6 AND status = 'VERIFYING'
            RETURNING node_id, lease_epoch
         )
         UPDATE contribution_sessions s
         SET outcome = $7, ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         FROM reopened r WHERE s.node_id = r.node_id AND s.lease_epoch = r.lease_epoch
             AND s.outcome = 'ACTIVE' AND s.agent_id = $6 AND s.member_key = $8",
    )
    .bind(now)
    .bind(&job.node_id)
    .bind(&job.job_id)
    .bind(job.node_version)
    .bind(job.lease_epoch)
    .bind(&job.agent_id)
    .bind(if rejected { "FAILED" } else { "RELEASED" })
    .bind(&job.member_id)
    .execute(&mut **tx)
    .await?;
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
    lock_job_node(&mut tx, job_id).await?;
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
        end_failed_proof(&mut tx, &settled, now).await?;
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
    let existing = fetch_job_unlocked_opt(&mut tx, job_id).await?;
    tx.commit().await?;
    Ok(existing)
}

pub(super) async fn reconcile_unconfirmed_proof(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, &job.job_id).await?;
    // A single missing response never expires a protected proof. Require
    // three probes spanning an hour without positive status, even across
    // restarts. Do not shorten the original lease. Fence a concurrent ACK.
    let sql = format!(
        "UPDATE external_verification_jobs j
         SET status = 'DONE', pending = FALSE, result_json = $4, updated_at = $5
         WHERE j.job_id = $1 AND j.pending AND j.operation = 'submit_proof'
           AND j.verifier_request_id = $2 AND j.verifier_request_json = $3
           AND NOT EXISTS (
               SELECT 1 FROM nodes n WHERE n.node_id = j.node_id
                 AND n.claimed_by = j.agent_id
                 AND n.lease_epoch = j.lease_epoch AND n.version = j.node_version
                 AND ((n.status = 'LEASED' AND n.lease_expires_at > $5)
                      OR (n.verifying_job_id = j.job_id AND
                          (n.lease_expires_at > $5 OR j.unconfirmed_probes < 2
                           OR j.unconfirmed_since IS NULL OR j.unconfirmed_since > $5 - 3600.0)))
           )
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_id)
        .bind(&job.verifier_request_json)
        .bind(result_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let record = if let Some(row) = row {
        let settled = decode_external_job(&row)?;
        end_failed_proof(&mut tx, &settled, now).await?;
        record_external_verification_run(&mut tx, &settled, result_json, now).await?;
        Some(settled)
    } else {
        // Rotate a live job to the back of the sweep without changing identity.
        sqlx::query(
            "UPDATE external_verification_jobs SET updated_at = GREATEST(updated_at, $2),
                 unconfirmed_since = COALESCE(unconfirmed_since, $2),
                 unconfirmed_probes = LEAST(unconfirmed_probes + 1, 3)
             WHERE job_id = $1 AND pending AND verifier_request_id = $3 AND verifier_request_json = $4",
        )
        .bind(&job.job_id)
        .bind(now)
        .bind(&job.verifier_request_id)
        .bind(&job.verifier_request_json)
        .execute(&mut *tx)
        .await?;
        fetch_job_unlocked_opt(&mut tx, &job.job_id).await?
    };
    tx.commit().await?;
    Ok(record)
}

pub(super) async fn expire_missing_replan_job(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    cutoff: f64,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, &job.job_id).await?;
    // Polls rotate updated_at independently of dispatch. Recheck the resend
    // clock and acknowledgement on the row that actually wins the update.
    let sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE', pending = FALSE, result_json = $4, updated_at = $5
         WHERE job_id = $1 AND pending AND verifier_request_id LIKE 'pending-%'
           AND operation IN ('propose_replan', 'replan_node')
           AND verifier_request_json = $2
           AND COALESCE(replan_resend_at, created_at) < $3
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_json)
        .bind(cutoff)
        .bind(result_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let record = if let Some(row) = row {
        let settled = decode_external_job(&row)?;
        record_external_verification_run(&mut tx, &settled, result_json, now).await?;
        Some(settled)
    } else {
        fetch_job_unlocked_opt(&mut tx, &job.job_id).await?
    };
    tx.commit().await?;
    Ok(record)
}

/// Savepoint-fenced leaf-proof settlement following the strictly acyclic lock
/// order `nodes (asc) -> tasks -> external_verification_jobs`.
pub(super) async fn commit_verified_proof_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitVerifiedProofRequest,
    job_id: &str,
    submission_id: &str,
    verifier_worker_id: Option<&str>,
    mut now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    // Keep the node lock across rollback of a rejected proof. The conflict
    // result also updates the job and inserts an audit row.
    lock_job_node(&mut tx, job_id).await?;
    let job = fetch_job_unlocked(&mut tx, job_id).await?;
    if !job.pending {
        tx.commit().await?;
        return Ok(job);
    }
    let payload: serde_json::Value = serde_json::from_str(&job.payload_json)
        .map_err(|_| DataError::Decode("invalid proof payload".into()))?;
    if job.operation != "submit_proof"
        || payload["proof_body"].as_str() != Some(commit_req.proof_body.as_str())
        || payload["helpers"].as_str().unwrap_or_default() != commit_req.helpers
        || payload
            .get("imports")
            .is_some_and(|v| v != &serde_json::json!(commit_req.imports))
        || job.verifier_target != "trusted"
        || job.verifier_request_id.starts_with("pending-")
        || job.verifier_request_id.trim().is_empty()
        || job.node_id != commit_req.node_id
        || job.node_version != commit_req.expected_version
        || job.lease_epoch != commit_req.lease_epoch
        || job.member_id != commit_req.member_key
        || job.agent_id != commit_req.agent_id
        || job.submission_id != submission_id
        || commit_req.submission_id.as_deref() != Some(submission_id)
        || commit_req.request_digest.as_deref() != Some(job.request_digest.as_str())
    {
        return Err(DataError::Conflict(
            "proof does not match acknowledged job".into(),
        ));
    }
    let mut sp = tx.begin().await?;
    // Count pool, savepoint and row-lock waits once. Keep the lease decision,
    // contribution session, job and audit on the same logical timestamp.
    let commit_res =
        execute_commit_verified_proof_in_tx(repo, commit_req, &mut sp, Some(job_id), || {
            now += started.elapsed().as_secs_f64();
            now
        })
        .await;
    match commit_res {
        Ok(outcome) => {
            let result_json =
                format_verified_proof_job_result(Ok(&outcome), submission_id, verifier_worker_id);
            if let Some(settled) =
                update_pending_job(&mut sp, job_id, None, &result_json, now).await?
            {
                record_external_verification_run(&mut sp, &settled, &result_json, now).await?;
                sp.commit().await?;
                tx.commit().await?;
                return Ok(settled);
            }
            sp.rollback().await?;
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
        Err(DataError::InvalidInput(msg) | DataError::Conflict(msg)) => {
            sp.rollback().await?;
            lock_job_node(&mut tx, job_id).await?;
            let result_json =
                format_verified_proof_job_result(Err(&msg), submission_id, verifier_worker_id);
            if let Some(settled) =
                update_pending_job(&mut tx, job_id, None, &result_json, now).await?
            {
                end_failed_proof(&mut tx, &settled, now).await?;
                record_external_verification_run(&mut tx, &settled, &result_json, now).await?;
                tx.commit().await?;
                return Ok(settled);
            }
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
        Err(err) => {
            let _ = sp.rollback().await;
            Err(err)
        }
    }
}

/// Savepoint-fenced decomposition settlement following the strictly acyclic
/// lock order `github_members -> member_quota -> prover_instances -> child ID keys (asc) -> nodes (asc) -> tasks -> external_verification_jobs`.
pub(super) async fn commit_decomposition_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
    job_id: &str,
    expected_request_json: &str,
    verifier_worker_id: Option<&str>,
    mut now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = fetch_job_unlocked(&mut tx, job_id).await?;
    if !existing.pending || existing.verifier_request_json != expected_request_json {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    let commit_res = settle_decomposition(repo, commit_req, &existing, &mut sp, || {
        now += started.elapsed().as_secs_f64();
        now
    })
    .await;
    match commit_res {
        Ok(outcome) => {
            let result_json = format_decomposition_job_result(Ok(&outcome), verifier_worker_id);
            if let Some(settled) = update_pending_job(
                &mut sp,
                job_id,
                Some(expected_request_json),
                &result_json,
                now,
            )
            .await?
            {
                record_external_verification_run(&mut sp, &settled, &result_json, now).await?;
                sp.commit().await?;
                tx.commit().await?;
                return Ok(settled);
            }
            sp.rollback().await?;
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
        Err(err) => {
            sp.rollback().await?;
            // Only business failures settle the job. In particular, propagate
            // 40P01 as Unavailable so a fresh transaction can retry the pending job.
            let msg = match err {
                DataError::InvalidInput(msg)
                | DataError::Conflict(msg)
                | DataError::NotFound(msg) => msg,
                other => return Err(other),
            };
            // Only after rollback: decomposition acquires member and instance
            // locks before its (ordered) node locks.
            lock_job_node(&mut tx, job_id).await?;
            let result_json = format_decomposition_job_result(Err(&msg), verifier_worker_id);
            if let Some(settled) = update_pending_job(
                &mut tx,
                job_id,
                Some(expected_request_json),
                &result_json,
                now,
            )
            .await?
            {
                record_external_verification_run(&mut tx, &settled, &result_json, now).await?;
                tx.commit().await?;
                return Ok(settled);
            }
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
    }
}
