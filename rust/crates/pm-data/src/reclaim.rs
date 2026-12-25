//! Multi-instance single-active background lease reclaimer.
//!
//! Coordinates concurrent `pm-host` replicas via PostgreSQL's non-blocking
//! `pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))`
//! so only one leader reclaims expired node leases at a time (disjoint from
//! `migrate.rs`'s 1-arg schema migration lock).
//!
//! Built-in Verifier queue tables were retired in migration 0026 (#985 / #1018);
//! verifier queue reclaim counts stay zero.

use crate::{notify::emit_notify, DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::ReclaimReport;
use sqlx::Row;

#[async_trait]
pub trait LeaseReclaimer: Send + Sync {
    /// Attempt to acquire the schema-scoped advisory lock without blocking and
    /// reclaim all expired node leases.
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError>;
}

#[async_trait]
impl LeaseReclaimer for PgRepositories {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let acquired: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))",
        )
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

        let expired_dispatch_guards = sqlx::query(EXPIRE_DISPATCH_GUARDS)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        let report = ReclaimReport {
            acquired_lock: true,
            expired_nodes,
            expired_dispatch_guards,
        };

        if report.total_reclaimed() > 0 {
            emit_notify(&mut tx, &self.notify_channel, "reclaimed").await?;
        }
        tx.commit().await?;
        Ok(report)
    }
}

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

const EXPIRE_DISPATCH_GUARDS: &str = "
WITH expired AS (
    SELECT guard_id
    FROM pm_project_dispatch_guards
    WHERE active AND expires_at IS NOT NULL AND expires_at <= clock_timestamp()
    ORDER BY guard_id
    FOR UPDATE SKIP LOCKED
)
UPDATE pm_project_dispatch_guards g
SET active = FALSE,
    released_at = COALESCE(g.released_at, clock_timestamp()),
    release_reason = COALESCE(g.release_reason, 'expired')
FROM expired
WHERE g.guard_id = expired.guard_id";
