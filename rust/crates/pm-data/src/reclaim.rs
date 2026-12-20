//! Multi-instance single-active background lease and queue reclaimer.
//!
//! Coordinates concurrent `pm-host` replicas via PostgreSQL's non-blocking
//! `pg_try_advisory_xact_lock(hashtext(current_schema()))` — sharing the exact
//! lock key used by Python `proofmesh/db.py` so only one leader reclaims at a time.
//!
//! Respects remaining PostgreSQL triggers (`release_verifier_slot`,
//! `release_certificate_slot`, `release_build_slot`) so `verifier_workers.active_jobs`
//! is never double-decremented; participant budget columns are cleared explicitly
//! inside the reopen transaction (`0019-drop-clear-participant-budget-trigger`).

use crate::{notify::emit_notify, DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::ReclaimReport;
use sqlx::Row;

#[async_trait]
pub trait LeaseReclaimer: Send + Sync {
    /// Attempt to acquire the schema-scoped advisory lock without blocking and
    /// reclaim all expired node leases and verifier/certificate/build jobs.
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError>;
}

#[async_trait]
impl LeaseReclaimer for PgRepositories {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let acquired: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext(current_schema()))")
                .fetch_one(&mut *tx)
                .await?;
        if !acquired {
            tx.commit().await?;
            return Ok(ReclaimReport {
                acquired_lock: false,
                ..Default::default()
            });
        }

        // Capture expired nodes BEFORE updating because REOPEN_EXPIRED_NODES
        // explicitly clears `initial_activity_deadline_at` and other budget columns.
        let expired_node_rows = sqlx::query(SELECT_EXPIRED_NODES)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;

        let mut expired_node_ids = Vec::with_capacity(expired_node_rows.len());
        for row in &expired_node_rows {
            let node_id: String = row.try_get("node_id")?;
            let lease_epoch: i32 = row.try_get("lease_epoch")?;
            let claimed_by: Option<String> = row.try_get("claimed_by")?;
            let outcome: String = row.try_get("outcome")?;
            expired_node_ids.push(node_id.clone());

            sqlx::query(EXPIRE_CONTRIBUTION_SESSION)
                .bind(&outcome)
                .bind(now)
                .bind(&node_id)
                .bind(lease_epoch)
                .execute(&mut *tx)
                .await?;

            if let Some(agent_id) = claimed_by {
                sqlx::query(FAIL_SUBMISSION_ATTEMPT)
                    .bind(now)
                    .bind(&node_id)
                    .bind(lease_epoch)
                    .bind(&agent_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        let expired_nodes = if expired_node_ids.is_empty() {
            0
        } else {
            // Explicitly clear participant budget columns and touch summary changes
            // in the same transaction (migrations 0019 & 0020).
            let reopened = sqlx::query(REOPEN_EXPIRED_NODES)
                .bind(expired_node_ids.as_slice())
                .execute(&mut *tx)
                .await?
                .rows_affected();
            crate::summary_changes::touch_node_summary_changes(&mut tx, &expired_node_ids).await?;
            reopened
        };

        // Lock expired jobs before touching their attempts. Completion and heartbeat
        // transactions update the job first, so this establishes one lock order and
        // prevents a heartbeat commit from stranding an already-expired attempt.
        let job_ids: Vec<String> = sqlx::query_scalar(LOCK_EXPIRED_VERIFICATION_JOBS)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;

        // Mark expired verification attempt rows before updating job status.
        sqlx::query(EXPIRE_VERIFICATION_ATTEMPTS)
            .bind(now)
            .bind(&job_ids)
            .execute(&mut *tx)
            .await?;

        // Requeue retryable expired verification jobs (`release_verifier_slot` handles active_jobs).
        let retried_verification_jobs = sqlx::query(REQUEUE_EXPIRED_VERIFICATION_JOBS)
            .bind(now)
            .bind(&job_ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        // Mark exhausted or queue-expired verification jobs as EXPIRED.
        let expired_verification_jobs = sqlx::query(EXPIRE_EXHAUSTED_VERIFICATION_JOBS)
            .bind(now)
            .bind(&job_ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        // Reclaim expired certificate jobs (`release_certificate_slot` handles active_jobs).
        let expired_certificate_jobs = sqlx::query(EXPIRE_CERTIFICATE_JOBS)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        // Reclaim expired module build jobs (`release_build_slot` handles active_jobs).
        let retried_build_jobs = sqlx::query(REQUEUE_EXPIRED_BUILD_JOBS)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        let failed_build_jobs = sqlx::query(FAIL_EXPIRED_BUILD_JOBS)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        // An abandoned upload may never send another heartbeat. Clean it on the
        // leader's periodic sweep without holding up writers or waking claimers.
        sqlx::query(DELETE_EXPIRED_INVENTORY_PARTS)
            .bind(now)
            .execute(&mut *tx)
            .await?;

        let report = ReclaimReport {
            acquired_lock: true,
            expired_nodes,
            retried_verification_jobs,
            expired_verification_jobs,
            expired_certificate_jobs,
            retried_build_jobs,
            failed_build_jobs,
        };

        if report.total_reclaimed() > 0 {
            emit_notify(&mut tx, &self.notify_channel, "reclaimed").await?;
        }
        tx.commit().await?;
        Ok(report)
    }
}

// Bound both the expiry-index scan and the number of worker-owner locks taken
// per tick. Heartbeats hold this same owner lock through validation and merge.
const DELETE_EXPIRED_INVENTORY_PARTS: &str = "
WITH candidates AS MATERIALIZED (
    SELECT worker_id, part, batch_id, expires_at FROM verifier_inventory_parts
    WHERE expires_at <= $1 ORDER BY expires_at LIMIT 256
), idle AS (
    SELECT c.* FROM candidates c JOIN verifier_worker_owners o USING (worker_id)
    FOR UPDATE OF o SKIP LOCKED
)
DELETE FROM verifier_inventory_parts p USING idle
WHERE p.worker_id = idle.worker_id AND p.part = idle.part AND p.batch_id = idle.batch_id
  AND p.expires_at = idle.expires_at AND p.expires_at <= $1";

const SELECT_EXPIRED_NODES: &str = "
SELECT node_id, lease_epoch, claimed_by,
       CASE WHEN lease_expires_at = initial_activity_deadline_at
            THEN 'EXPIRED_INITIAL_INACTIVITY'
            ELSE 'EXPIRED'
       END AS outcome
FROM nodes
WHERE status = 'LEASED' AND lease_expires_at <= $1
ORDER BY node_id
FOR UPDATE";

const REOPEN_EXPIRED_NODES: &str = "
UPDATE nodes
SET status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0
WHERE node_id = ANY($1)";

const EXPIRE_CONTRIBUTION_SESSION: &str = "
UPDATE contribution_sessions
SET outcome = $1,
    ended_at = $2,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $3 AND lease_epoch = $4 AND outcome = 'ACTIVE'";

const FAIL_SUBMISSION_ATTEMPT: &str = "
UPDATE submission_attempts
SET state = 'FAILED',
    error = 'Lease expired before the submission completed',
    updated_at = $1
WHERE node_id = $2 AND lease_epoch = $3 AND agent_id = $4 AND state IN ('QUEUED', 'RUNNING')";

const LOCK_EXPIRED_VERIFICATION_JOBS: &str = "
SELECT job_id
FROM verification_jobs
WHERE (status = 'CLAIMED' AND lease_expires_at <= $1)
   OR (status = 'QUEUED' AND expires_at <= $1)
ORDER BY job_id
FOR UPDATE";

const EXPIRE_VERIFICATION_ATTEMPTS: &str = "
UPDATE verification_attempts a
SET expired = 1,
    finished_at = $1,
    execution_class = 'TRANSPORT',
    retryable = 1,
    counts_toward_job_outcome = 0,
    duration_seconds = CASE
        WHEN j.started_at IS NOT NULL THEN GREATEST(0.0, $1 - j.started_at)
        ELSE a.duration_seconds
    END
FROM verification_jobs j
WHERE j.job_id = ANY($2)
  AND a.job_id = j.job_id
  AND a.epoch = j.lease_epoch
  AND j.status = 'CLAIMED'
  AND j.lease_expires_at <= $1
  AND a.finished_at IS NULL";

const REQUEUE_EXPIRED_VERIFICATION_JOBS: &str = "
UPDATE verification_jobs
SET status = 'QUEUED',
    worker_id = NULL,
    worker_member_id = NULL,
    worker_admission = NULL,
    claim_id = NULL,
    started_at = NULL,
    lease_expires_at = NULL,
    affinity_until = NULL,
    execution_class = 'TRANSPORT'
WHERE job_id = ANY($2)
  AND status = 'CLAIMED'
  AND lease_expires_at <= $1
  AND attempts - jsonb_array_length(replica_members::jsonb) < max_attempts";

const EXPIRE_EXHAUSTED_VERIFICATION_JOBS: &str = "
UPDATE verification_jobs
SET status = 'EXPIRED',
    source = '',
    completed_at = $1,
    execution_class = 'TRANSPORT'
WHERE job_id = ANY($2)
  AND ((status = 'CLAIMED' AND lease_expires_at <= $1
        AND attempts - jsonb_array_length(replica_members::jsonb) >= max_attempts)
       OR (status = 'QUEUED' AND expires_at <= $1))";

const EXPIRE_CERTIFICATE_JOBS: &str = "
UPDATE certificate_jobs
SET status = CASE WHEN attempts >= 3 THEN 'FAILED' ELSE 'QUEUED' END,
    diagnostic = 'certificate worker lease expired',
    worker_id = NULL,
    worker_admission = NULL,
    lease_expires_at = NULL
WHERE status = 'CLAIMED'
  AND (
      lease_expires_at <= $1
      OR NOT EXISTS (
          SELECT 1 FROM verifier_admissions
          WHERE token_hash = certificate_jobs.worker_admission
            AND expires_at > $1
      )
  )";

const REQUEUE_EXPIRED_BUILD_JOBS: &str = "
UPDATE module_build_jobs
SET status = 'QUEUED',
    worker_id = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE status = 'CLAIMED' AND lease_expires_at <= $1 AND attempts < 3";

const FAIL_EXPIRED_BUILD_JOBS: &str = "
UPDATE module_build_jobs
SET status = 'FAILED',
    diagnostic = 'module build lease expired',
    worker_id = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE status = 'CLAIMED' AND lease_expires_at <= $1 AND attempts >= 3";
