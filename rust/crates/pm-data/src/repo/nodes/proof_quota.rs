//! Job-scoped capacity. READ COMMITTED readers see both slots or neither.
use crate::{DataError, PgRepositories};
use pm_domain::ProofQuota;
use sqlx::Row;

// Single-job callers have already passed job_readable. Listing and mutation
// always require the original authenticated member and any credential scope.
const QUOTA: &str = "
SELECT * FROM (
    SELECT j.job_id, j.node_id, j.agent_id,
           j.verifier_request_id NOT LIKE 'pending-%' AND btrim(j.verifier_request_id) <> ''
             AND j.verifier_request_id IS NOT DISTINCT FROM pm_json_text(j.verifier_request_json, '$.request_id')
             AND j.job_id IS NOT DISTINCT FROM pm_json_text(j.verifier_request_json, '$.delivery_id') AS acknowledged,
           j.quota_released_at IS NOT NULL AS released,
           j.pending AND n.status = 'VERIFYING' AND n.verifying_job_id IS NOT DISTINCT FROM j.job_id
             AND (n.lease_member_key IS NULL OR n.lease_member_key = j.member_id)
             AND n.version = j.node_version AND n.lease_epoch = j.lease_epoch
             AND n.claimed_by IS NOT DISTINCT FROM j.agent_id AND n.task_id = j.task_id AS locked,
           COALESCE(j.member_id = $1 AND j.authenticated_member = $1
             AND ($2::text IS NULL OR j.agent_id = $2)
             AND ($3::text IS NULL OR j.instance_session IS NOT DISTINCT FROM $3), false) AS owner
    FROM external_verification_jobs j JOIN nodes n USING (node_id)
    WHERE j.operation = 'submit_proof' AND j.verifier_target = 'trusted'
      AND (j.job_id = $4 OR ($4::text IS NULL AND j.pending AND j.member_id = $1))
) q WHERE $4 IS NOT NULL OR (owner AND locked)
ORDER BY released, job_id LIMIT 64";

async fn snapshot(
    db: &mut sqlx::PgConnection,
    member: Option<&str>,
    agent: Option<&str>,
    instance: Option<&str>,
    job_id: Option<&str>,
) -> Result<Vec<ProofQuota>, DataError> {
    sqlx::query(QUOTA)
        .bind(member)
        .bind(agent)
        .bind(instance)
        .bind(job_id)
        .fetch_all(db)
        .await?
        .iter()
        .map(|row| {
            Ok(ProofQuota {
                job_id: row.try_get("job_id")?,
                node_id: row.try_get("node_id")?,
                agent_id: row.try_get("agent_id")?,
                acknowledged: row.try_get("acknowledged")?,
                released: row.try_get("released")?,
                locked: row.try_get("locked")?,
                owner: row.try_get("owner")?,
            })
        })
        .collect()
}

pub(super) async fn read(
    repo: &PgRepositories,
    member: Option<&str>,
    agent: Option<&str>,
    instance: Option<&str>,
    job_id: Option<&str>,
) -> Result<Vec<ProofQuota>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = snapshot(&mut tx, member, agent, instance, job_id).await?;
    tx.commit().await?;
    Ok(rows)
}

pub(super) async fn release(
    repo: &PgRepositories,
    member: &str,
    agent: Option<&str>,
    instance: Option<&str>,
    job_id: &str,
    now: f64,
) -> Result<ProofQuota, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Same node-first order as ACK, abort and terminal settlement. Always
    // re-read after waiting: a concurrent winner may have detached the job.
    sqlx::query(
        "SELECT 1 FROM nodes n JOIN external_verification_jobs j USING (node_id)
                 WHERE j.job_id = $1 AND j.authenticated_member = $2 FOR UPDATE OF n",
    )
    .bind(job_id)
    .bind(member)
    .fetch_optional(&mut *tx)
    .await?;
    let mut quota = snapshot(&mut tx, Some(member), agent, instance, Some(job_id))
        .await?
        .pop()
        .ok_or_else(|| DataError::Conflict("requires a final proof job".into()))?;
    if !quota.owner {
        return Err(DataError::Forbidden(
            "proof job belongs to another member or instance".into(),
        ));
    }
    if !quota.acknowledged {
        return Err(DataError::Conflict(
            "Verifier acceptance unconfirmed. Reconcile with get_verification_job first.".into(),
        ));
    }
    if !quota.released && quota.locked {
        let result = sqlx::query(
            "UPDATE external_verification_jobs SET quota_released_at = $2
             WHERE job_id = $1 AND pending AND quota_released_at IS NULL
               AND verifier_request_id NOT LIKE 'pending-%'",
        )
        .bind(job_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(DataError::Conflict("proof quota changed".into()));
        }
        quota.released = true;
    }
    tx.commit().await?;
    Ok(quota)
}
