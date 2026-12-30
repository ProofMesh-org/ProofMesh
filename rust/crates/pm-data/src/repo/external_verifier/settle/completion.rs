use super::super::helpers::{
    decode_external_job, record_external_verification_run, SELECT_EXTERNAL_JOB_COLUMNS,
};
use super::{end_failed_proof, fetch_job_unlocked_opt, lock_job_node};
use crate::{DataError, PgRepositories};
use pm_domain::ExternalVerificationJobRecord;

/// Abort a freshly reserved external verification job in canonical lock order
/// (`nodes -> external_verification_jobs`) so it can never AB-BA deadlock with
/// `reserve_external_job`.
pub(in crate::repo::external_verifier) async fn abort_reserved_external_job(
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
    // Deleting the unacknowledged reservation row in the same transaction removes
    // both the pending row and any TOASTed `payload_zst` bytes (note: do not wrap
    // `UPDATE` + `DELETE` on the same row in a single CTE, as PostgreSQL ignores a
    // `DELETE` on a tuple already modified by a sibling `WITH` clause).
    let removed: Option<(String, Option<String>)> = sqlx::query_as(
        "DELETE FROM external_verification_jobs
         WHERE job_id = $1 AND node_id = $2 AND lease_epoch = $3
           AND pending AND verifier_request_id LIKE 'pending-%'
         RETURNING operation, pm_json_text(verifier_request_json, '$.request_id')",
    )
    .bind(job_id)
    .bind(node_id)
    .bind(lease_epoch)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((operation, request_id)) = removed else {
        tx.commit().await?;
        return Ok(());
    };
    if let Some(id) = request_id.filter(|id| id.starts_with("pmformal-")) {
        // An execution decision proves that the center did receive the job.
        // Read after the DELETE acquired the job lock to see any decision
        // committed during the wait, and roll back the tentative deletion.
        let decided: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM formal_compute_decisions WHERE request_id = $1)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if decided {
            tx.rollback().await?;
            return Ok(());
        }
    }
    if operation == "submit_proof" {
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
    if operation == "verify_draft" {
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

pub(in crate::repo::external_verifier) async fn complete_external_job(
    repo: &PgRepositories,
    job_id: &str,
    expected_request_json: &str,
    result_json: &str,
    refund_verify_attempt: bool,
    receipt: Option<&serde_json::Value>,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, job_id).await?;
    let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
    let update_sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE',
             pending = FALSE,
             payload_zst = NULL,
             result_json = COALESCE(result_json, $2),
             updated_at = GREATEST(updated_at, $3)
         WHERE job_id = $1 AND pending = TRUE AND verifier_request_json = $4
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    if let Some(row) = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(checked_at)
        .bind(expected_request_json)
        .fetch_optional(&mut *tx)
        .await?
    {
        let settled = decode_external_job(&row)?;
        crate::repo::formal_compute::verify_decision(&mut tx, &settled, receipt, false, None)
            .await?;
        end_failed_proof(&mut tx, &settled, checked_at).await?;
        if settled.operation == "verify_draft" {
            let refunded =
                refund_verify_attempt && super::followup::refund(&mut tx, &settled).await?;
            super::followup::enqueue(&mut tx, &settled, Some(result_json), refunded, checked_at)
                .await?;
        }
        record_external_verification_run(
            &mut tx,
            &settled,
            settled.result_json.as_deref().unwrap_or(result_json),
            checked_at,
        )
        .await?;
        tx.commit().await?;
        return Ok(Some(settled));
    }
    let existing = fetch_job_unlocked_opt(&mut tx, job_id).await?;
    if let Some(job) = existing
        .as_ref()
        .filter(|j| !j.pending && super::followup::tracked(j))
    {
        if let Some(receipt) = receipt {
            super::record_late_formal(&mut tx, job, receipt).await?;
        } else if let Some((status, digest)) = super::followup::terminal_summary(result_json) {
            crate::repo::formal_compute::verify_decision(&mut tx, job, None, false, None).await?;
            super::followup::record_late(
                &mut tx,
                job_id,
                expected_request_json,
                status,
                &digest,
                checked_at,
            )
            .await?;
        }
    }
    tx.commit().await?;
    Ok(existing)
}

pub(in crate::repo::external_verifier) async fn reconcile_unconfirmed_proof(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, &job.job_id).await?;
    let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
    // A single missing response never expires a protected proof. Require
    // three probes spanning an hour without positive status, even across
    // restarts. Do not shorten the original lease. Fence a concurrent ACK.
    let sql = format!(
        "UPDATE external_verification_jobs j
         SET status = 'DONE', pending = FALSE, payload_zst = NULL, result_json = $4, updated_at = $5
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
        .bind(checked_at)
        .fetch_optional(&mut *tx)
        .await?;
    let record = if let Some(row) = row {
        let settled = decode_external_job(&row)?;
        end_failed_proof(&mut tx, &settled, checked_at).await?;
        super::followup::enqueue(&mut tx, &settled, None, false, checked_at).await?;
        record_external_verification_run(&mut tx, &settled, result_json, checked_at).await?;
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
        .bind(checked_at)
        .bind(&job.verifier_request_id)
        .bind(&job.verifier_request_json)
        .execute(&mut *tx)
        .await?;
        fetch_job_unlocked_opt(&mut tx, &job.job_id).await?
    };
    tx.commit().await?;
    Ok(record)
}

pub(in crate::repo::external_verifier) async fn expire_missing_replan_job(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    cutoff: f64,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, &job.job_id).await?;
    sqlx::query("SELECT 1 FROM external_verification_jobs WHERE job_id = $1 FOR UPDATE")
        .bind(&job.job_id)
        .fetch_optional(&mut *tx)
        .await?;
    let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
    let grace_secs = (now - cutoff).max(super::super::REPLAN_DISPATCH_TIMEOUT_SECS);
    let pg_cutoff = checked_at - grace_secs;
    // Polls rotate updated_at independently of dispatch. Recheck the resend
    // clock, recovery window, and acknowledgement on the row that actually
    // wins the update, using the post-lock primary clock.
    let sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE', pending = FALSE, payload_zst = NULL, result_json = $4,
             updated_at = GREATEST(updated_at, $5)
         WHERE job_id = $1 AND pending AND verifier_request_id LIKE 'pending-%'
           AND operation IN ('propose_replan', 'replan_node')
           AND verifier_request_json = $2
           AND $5 - created_at > $6
           AND COALESCE(replan_resend_at, created_at) < $3
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_json)
        .bind(pg_cutoff)
        .bind(result_json)
        .bind(checked_at)
        .bind(super::super::REPLAN_RECOVERY_SECS)
        .fetch_optional(&mut *tx)
        .await?;
    let record = if let Some(row) = row {
        let settled = decode_external_job(&row)?;
        record_external_verification_run(&mut tx, &settled, result_json, checked_at).await?;
        Some(settled)
    } else {
        fetch_job_unlocked_opt(&mut tx, &job.job_id).await?
    };
    tx.commit().await?;
    Ok(record)
}
