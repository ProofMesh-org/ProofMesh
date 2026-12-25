//! Acyclic savepoint-fenced settlement for `external_verification_jobs`
//! (`BLIND-J5-07`, `C-062`).
//!
//! Global lock order:
//! `github_members -> member_quota -> nodes (asc) -> tasks -> external_verification_jobs`.

use super::helpers::{
    decode_external_job, record_external_verification_run, SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::repo::nodes::{
    execute_commit_decomposition_in_tx, execute_commit_verified_proof_in_tx,
};
use crate::{DataError, PgRepositories};
use pm_domain::{
    format_decomposition_job_result, format_verified_proof_job_result, CommitDecompositionRequest,
    CommitVerifiedProofRequest, ExternalVerificationJobRecord,
};
use sqlx::Acquire;

async fn fetch_job_unlocked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))?;
    decode_external_job(&row)
}

async fn update_pending_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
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
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(now)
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
    let deleted = sqlx::query(
        "DELETE FROM external_verification_jobs
         WHERE job_id = $1 AND pending = TRUE",
    )
    .bind(job_id)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() == 1 {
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

pub(super) async fn complete_external_job(
    repo: &PgRepositories,
    job_id: &str,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let update_sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE',
             pending = FALSE,
             result_json = COALESCE(result_json, $2),
             updated_at = $3
         WHERE job_id = $1 AND pending = TRUE
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    if let Some(row) = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
    {
        let settled = decode_external_job(&row)?;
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

/// Savepoint-fenced leaf-proof settlement following the strictly acyclic lock
/// order `nodes (asc) -> tasks -> external_verification_jobs`.
pub(super) async fn commit_verified_proof_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitVerifiedProofRequest,
    job_id: &str,
    submission_id: &str,
    verifier_worker_id: Option<&str>,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = fetch_job_unlocked(&mut tx, job_id).await?;
    if !existing.pending {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    let commit_res = execute_commit_verified_proof_in_tx(repo, commit_req, &mut sp).await;
    match commit_res {
        Ok(outcome) => {
            let result_json =
                format_verified_proof_job_result(Ok(&outcome), submission_id, verifier_worker_id);
            if let Some(settled) = update_pending_job(&mut sp, job_id, &result_json, now).await? {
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
        Err(DataError::Conflict(msg)) => {
            sp.rollback().await?;
            let result_json =
                format_verified_proof_job_result(Err(&msg), submission_id, verifier_worker_id);
            if let Some(settled) = update_pending_job(&mut tx, job_id, &result_json, now).await? {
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
/// lock order `github_members -> member_quota -> nodes (asc) -> tasks -> external_verification_jobs`.
pub(super) async fn commit_decomposition_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
    job_id: &str,
    verifier_worker_id: Option<&str>,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = fetch_job_unlocked(&mut tx, job_id).await?;
    if !existing.pending {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    let commit_res = execute_commit_decomposition_in_tx(repo, commit_req, &mut sp).await;
    match commit_res {
        Ok(outcome) => {
            let result_json =
                format_decomposition_job_result(Ok(&outcome), verifier_worker_id);
            if let Some(settled) = update_pending_job(&mut sp, job_id, &result_json, now).await? {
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
        Err(DataError::Conflict(msg) | DataError::NotFound(msg)) => {
            sp.rollback().await?;
            let result_json = format_decomposition_job_result(Err(&msg), verifier_worker_id);
            if let Some(settled) = update_pending_job(&mut tx, job_id, &result_json, now).await? {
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
