use super::super::helpers::{
    decode_external_job, find_external_job_by_key_in_tx, SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::{DataError, PgRepositories};
use pm_domain::ExternalVerificationJobRecord;

pub(in crate::repo::external_verifier) async fn find_external_job_by_key(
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

pub(in crate::repo::external_verifier) async fn get_external_job(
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

pub(in crate::repo::external_verifier) async fn list_pending_external_jobs(
    repo: &PgRepositories,
    limit: i64,
    columns: &'static str,
) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let sql = format!(
        "SELECT {columns}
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

pub(in crate::repo::external_verifier) async fn external_job_clock_now(
    repo: &PgRepositories,
    caller_now: f64,
) -> Result<f64, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let checked_at = crate::lease_clock::lease_now(&mut tx, caller_now).await?;
    tx.commit().await?;
    Ok(checked_at)
}

pub(in crate::repo::external_verifier) async fn touch_external_job(
    repo: &PgRepositories,
    job_id: &str,
    now: f64,
    confirmed: bool,
) -> Result<(), DataError> {
    let mut tx = if confirmed {
        repo.pool.begin_read_write().await?
    } else {
        // This queue rotation only advances updated_at. A concurrent ACK may
        // have changed the row while we were waiting for it.
        repo.pool.begin_read_committed_write().await?
    };
    let locked: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM external_verification_jobs WHERE job_id = $1 AND pending = TRUE FOR UPDATE",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_some() {
        let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
        sqlx::query(
            "UPDATE external_verification_jobs
             SET updated_at = GREATEST(updated_at, $2),
                 unconfirmed_since = CASE WHEN $3 THEN NULL ELSE unconfirmed_since END,
                 unconfirmed_probes = CASE WHEN $3 THEN 0 ELSE unconfirmed_probes END
             WHERE job_id = $1 AND pending = TRUE",
        )
        .bind(job_id)
        .bind(checked_at)
        .bind(confirmed)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(in crate::repo::external_verifier) async fn claim_replan_resend(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    now: f64,
    cutoff: f64,
) -> Result<bool, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let locked: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM external_verification_jobs WHERE job_id = $1 FOR UPDATE")
            .bind(&job.job_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        tx.commit().await?;
        return Ok(false);
    }
    // Sample the primary clock strictly after taking the row lock so a skewed
    // Host clock or lock wait can neither claim early nor bypass the single
    // resend and recovery-window bounds.
    let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
    let grace_secs = (now - cutoff).max(super::super::REPLAN_DISPATCH_TIMEOUT_SECS);
    let pg_cutoff = checked_at - grace_secs;
    let claim = sqlx::query(
        "UPDATE external_verification_jobs
         SET replan_resend_at = $2, updated_at = GREATEST(updated_at, $2)
         WHERE job_id = $1 AND pending AND verifier_request_id LIKE 'pending-%'
           AND operation IN ('propose_replan', 'replan_node')
           AND verifier_request_json = $3
           AND replan_resend_at IS NULL
           AND created_at < $4
           AND $2 - created_at <= $5",
    )
    .bind(&job.job_id)
    .bind(checked_at)
    .bind(&job.verifier_request_json)
    .bind(pg_cutoff)
    .bind(super::super::REPLAN_RECOVERY_SECS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(claim.rows_affected() == 1)
}
