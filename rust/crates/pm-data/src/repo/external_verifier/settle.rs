//! Acyclic savepoint-fenced settlement for `external_verification_jobs`
//! (`BLIND-J5-07`, `C-062`).
//!
//! Global lock order:
//! `github_members -> member_quota -> prover_instances -> nodes (asc) -> tasks -> external_verification_jobs`.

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
         WHERE job_id = $1 AND pending = TRUE
         RETURNING operation",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    if operation
        .as_deref()
        .is_some_and(pm_domain::charges_verification_attempt)
    {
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

/// Hold the leaf, its original dependencies and task through the job CAS.
/// A concurrently edited graph can only yield historical evidence. A proof
/// committed first must surface as a conflict, never be overwritten.
pub(super) async fn complete_refutation_job(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    scope: &pm_domain::RefutationScope,
    mut result: serde_json::Value,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    if job.operation != "verify_refutation" || job.verifier_target != "trusted" {
        return Err(DataError::InvalidInput(
            "expected a strict refutation job".into(),
        ));
    }
    let mut tx = repo.pool.begin_read_write().await?;
    let mut ids = scope.dependency_ids.clone();
    ids.push(job.node_id.clone());
    let locked = sqlx::query_as::<_, (String, String)>(
        "SELECT node_id, depends_on FROM nodes WHERE task_id = $1 AND node_id = ANY($2)
         ORDER BY node_id FOR SHARE",
    )
    .bind(&job.task_id)
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("SELECT 1 FROM tasks WHERE task_id = $1 FOR SHARE")
        .bind(&job.task_id)
        .execute(&mut *tx)
        .await?;
    let dependencies = locked
        .iter()
        .find(|(id, _)| id == &job.node_id)
        .map(|(_, raw)| super::helpers::decode_str_vec(raw))
        .transpose()?;
    let current =
        if locked.len() == ids.len() && dependencies.as_ref() == Some(&scope.dependency_ids) {
            super::helpers::load_leaf_context_in_tx(&mut tx, &job.node_id).await?
        } else {
            None
        };
    let assessment = scope
        .assessment(current.as_ref())
        .map_err(|e| DataError::Decode(e.to_string()))?;
    result["refutation"]["assessment"] = serde_json::json!(assessment);
    let updated = update_pending_job(
        &mut tx,
        &job.job_id,
        Some(&job.verifier_request_json),
        &result.to_string(),
        now,
    )
    .await?;
    let settled = match updated {
        Some(row) => row,
        None => fetch_job_unlocked(&mut tx, &job.job_id).await?,
    };
    tx.commit().await?;
    Ok(settled)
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
    // When refunding a non-final check on infra fault, lock `nodes`
    // BEFORE `external_verification_jobs` (`nodes -> external_verification_jobs`)
    // to keep lock acquisition strictly acyclic with `reserve_external_job`.
    if refund_verify_attempt {
        let Some(existing) = fetch_job_unlocked_opt(&mut tx, job_id).await? else {
            tx.commit().await?;
            return Ok(None);
        };
        if !existing.pending || existing.verifier_request_json != expected_request_json {
            tx.commit().await?;
            return Ok(Some(existing));
        }
        if pm_domain::charges_verification_attempt(&existing.operation) {
            sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
                .bind(&existing.node_id)
                .fetch_optional(&mut *tx)
                .await?;
        }
    }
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
        if refund_verify_attempt && pm_domain::charges_verification_attempt(&settled.operation) {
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

pub(super) async fn expire_missing_replan_job(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    cutoff: f64,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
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
    let existing = fetch_job_unlocked(&mut tx, job_id).await?;
    if !existing.pending {
        tx.commit().await?;
        return Ok(existing);
    }

    let mut sp = tx.begin().await?;
    // Count pool, savepoint and row-lock waits once. Keep the lease decision,
    // contribution session, job and audit on the same logical timestamp.
    let commit_res = execute_commit_verified_proof_in_tx(repo, commit_req, &mut sp, || {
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
            let result_json =
                format_verified_proof_job_result(Err(&msg), submission_id, verifier_worker_id);
            if let Some(settled) =
                update_pending_job(&mut tx, job_id, None, &result_json, now).await?
            {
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
/// lock order `github_members -> member_quota -> prover_instances -> nodes (asc) -> tasks -> external_verification_jobs`.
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
        Err(DataError::InvalidInput(msg) | DataError::Conflict(msg) | DataError::NotFound(msg)) => {
            sp.rollback().await?;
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
        Err(err) => {
            let _ = sp.rollback().await;
            Err(err)
        }
    }
}
