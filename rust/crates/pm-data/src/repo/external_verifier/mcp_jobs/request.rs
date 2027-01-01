use super::super::helpers::{decode_external_job, SELECT_EXTERNAL_JOB_COLUMNS};
use crate::repo::nodes::member_quota::{lease_now, lock_claim_gates};
use crate::{DataError, PgRepositories};
use pm_domain::ExternalVerificationJobRecord;

// Lock nodes before jobs, just like abort and settlement. The caller must roll
// this back if its request CAS loses. Never revive a lease that expired during
// the RPC or while waiting for the node lock, or credit a replacement holder.
async fn begin_request_update<'a>(
    repo: &'a PgRepositories,
    job_id: &str,
    request_id: &str,
    now: f64,
) -> Result<(sqlx::Transaction<'a, sqlx::Postgres>, f64), DataError> {
    let started = std::time::Instant::now();
    // While a formal admission is in flight, a replay can update the
    // placeholder between the gate lookup and the job lock. Read its current
    // version after waiting, then apply the original envelope and lease CAS.
    let mut tx = if request_id.starts_with("pmformal-") {
        repo.pool.begin_read_committed_write().await?
    } else {
        repo.pool.begin_read_write().await?
    };
    // Preparing an inline plan retains the placeholder. Its fallback may
    // transition directly to an acknowledged request via plan replacement.
    let target: Option<(String, String, String)> = if request_id.starts_with("pending-") {
        None
    } else {
        // Discover the gate keys via MVCC. Locking the job here would invert
        // the node -> job order used by abort, replacement and settlement.
        sqlx::query_as(
            "SELECT node_id, member_id, agent_id FROM external_verification_jobs
             WHERE job_id = $1 AND pending AND lease_extension_until IS NOT NULL
               AND verifier_request_id LIKE 'pending-%'",
        )
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?
    };
    let Some((node_id, member, agent)) = target else {
        sqlx::query("SELECT 1 FROM external_verification_jobs WHERE job_id = $1 FOR UPDATE")
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
        let checked_at = lease_now(&mut tx, now + started.elapsed().as_secs_f64()).await?;
        return Ok((tx, checked_at));
    };
    lock_claim_gates(&mut tx, &member, &agent, true).await?;
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
        .bind(&node_id)
        .fetch_optional(&mut *tx)
        .await?;
    sqlx::query("SELECT 1 FROM external_verification_jobs WHERE job_id = $1 FOR UPDATE")
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;

    // Only eligibility uses the post-lock clock. A recovered acknowledgement
    // still credits the original submission (j.created_at), never the probe.
    let checked_at = lease_now(&mut tx, now + started.elapsed().as_secs_f64()).await?;
    sqlx::query(
        "WITH credited AS (
            UPDATE nodes n
            SET initial_activity_deadline_at = NULL,
                lease_expires_at = LEAST(n.session_deadline_at,
                    GREATEST(n.lease_expires_at, j.lease_extension_until))
            FROM external_verification_jobs j
            WHERE j.job_id = $1 AND j.pending AND j.lease_extension_until IS NOT NULL
              AND j.verifier_request_id LIKE 'pending-%'
              AND j.node_id = $3 AND j.member_id = $4 AND j.agent_id = $5
              AND (n.lease_member_key IS NULL OR n.lease_member_key = j.member_id)
              AND n.node_id = j.node_id AND n.version = j.node_version
              AND n.lease_epoch = j.lease_epoch AND n.claimed_by = j.agent_id
              AND (n.status = 'LEASED' OR n.verifying_job_id = j.job_id)
              AND n.lease_expires_at > $2
              AND (n.session_deadline_at IS NULL OR n.session_deadline_at > $2)
            RETURNING n.node_id, n.lease_epoch, j.created_at
         )
         UPDATE contribution_sessions s
         SET last_activity_at = GREATEST(s.last_activity_at, c.created_at),
             active_seconds = GREATEST(0.0, GREATEST(s.last_activity_at, c.created_at) - s.started_at)
         FROM credited c
         WHERE s.node_id = c.node_id AND s.lease_epoch = c.lease_epoch AND s.outcome = 'ACTIVE'",
    )
    .bind(job_id)
    .bind(checked_at)
    .bind(node_id)
    .bind(member)
    .bind(agent)
    .execute(&mut *tx)
    .await?;
    Ok((tx, checked_at))
}

pub(in crate::repo::external_verifier) async fn replace_decomposition_plan(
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
             payload_json = $5, updated_at = GREATEST(updated_at, $6)
         WHERE job_id = $1 AND verifier_request_json = $2 AND pending
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let (mut tx, checked_at) = begin_request_update(repo, &job.job_id, request_id, now).await?;
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_json)
        .bind(request_id)
        .bind(request_json)
        .bind(payload_json)
        .bind(checked_at)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    let job = decode_external_job(&row)?;
    tx.commit().await?;
    Ok(Some(job))
}

pub(in crate::repo::external_verifier) async fn attach_external_job_request(
    repo: &PgRepositories,
    job_id: &str,
    verifier_request_id: &str,
    verifier_request_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "UPDATE external_verification_jobs
         SET verifier_request_id = $2, unconfirmed_since = NULL, unconfirmed_probes = 0,
             verifier_request_json = $3,
             updated_at = GREATEST(updated_at, $4)
         WHERE job_id = $1 AND pending = TRUE
           AND verifier_request_id LIKE 'pending-%' AND verifier_request_json = $3
           AND (COALESCE(pm_json_text(verifier_request_json,'$.request_id'), '') NOT LIKE 'pmformal-%'
                OR pm_json_text(verifier_request_json,'$.request_id') = $2)
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let (mut tx, checked_at) = begin_request_update(repo, job_id, verifier_request_id, now).await?;
    let row = sqlx::query(&sql)
        .bind(job_id)
        .bind(verifier_request_id)
        .bind(verifier_request_json)
        .bind(checked_at)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    let job = decode_external_job(&row)?;
    tx.commit().await?;
    Ok(Some(job))
}
