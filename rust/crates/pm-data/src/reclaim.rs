//! Multi-instance single-active background lease reclaimer.
//!
//! Each batch holds PostgreSQL's non-blocking, schema-scoped transaction
//! advisory lock (disjoint from the 1-arg schema migration lock). Committing
//! releases both the row locks and leadership before the next batch.
//!
//! Built-in Verifier queue tables were retired in migration 0026 (#985 / #1018);
//! verifier queue reclaim counts stay zero.

use crate::{notify::emit_notify, DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::ReclaimReport;
use sqlx::PgConnection;

const BATCH_SIZE: usize = 128;

#[async_trait]
pub trait LeaseReclaimer: Send + Sync {
    /// Reclaim available expired leases in batches. On leadership contention
    /// return only this caller's committed counts. A later error leaves earlier
    /// commits intact. The next sweep can safely restart at the beginning.
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError>;
}

#[async_trait]
impl LeaseReclaimer for PgRepositories {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        let mut report = ReclaimReport::default();
        let mut after_node = None;
        let mut after_guard = None;
        loop {
            let mut tx = self.pool.begin_read_write().await?;
            let batch = run_reclaim_batch(
                &mut tx,
                &self.notify_channel,
                now,
                !report.acquired_lock,
                &mut after_node,
                &mut after_guard,
            )
            .await;
            let batch = match batch {
                Ok(batch) => batch,
                Err(err) => {
                    // Dropping the transaction only queues rollback. Finish it before a retry.
                    let _ = tx.rollback().await;
                    return Err(err);
                }
            };
            tx.commit().await?;
            if !batch.acquired_lock {
                return Ok(report);
            }
            report.acquired_lock = true;
            report.expired_nodes += batch.expired_nodes;
            report.expired_dispatch_guards += batch.expired_dispatch_guards;
            if after_node.is_none() && after_guard.is_none() {
                return Ok(report);
            }
        }
    }
}

async fn run_reclaim_batch(
    tx: &mut PgConnection,
    notify_channel: &str,
    now: f64,
    first: bool,
    after_node: &mut Option<String>,
    after_guard: &mut Option<String>,
) -> Result<ReclaimReport, DataError> {
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !acquired {
        return Ok(ReclaimReport::default());
    }

    // Page the two queues independently. A locked prefix or a fresh
    // arrival behind either cursor cannot starve the rest of the sweep.
    let expired_nodes = if first || after_node.is_some() {
        reclaim_nodes(tx, now, after_node).await?
    } else {
        0
    };
    let expired_dispatch_guards = if first || after_guard.is_some() {
        reclaim_guards(tx, after_guard).await?
    } else {
        0
    };
    let superseded_proposals = if first {
        reclaim_stale_proposals(tx, now).await?
    } else {
        0
    };
    if expired_nodes > 0 || expired_dispatch_guards > 0 || superseded_proposals > 0 {
        emit_notify(tx, notify_channel, "reclaimed").await?;
    }
    Ok(ReclaimReport {
        acquired_lock: true,
        expired_nodes,
        expired_dispatch_guards,
    })
}

async fn reclaim_nodes(
    tx: &mut PgConnection,
    now: f64,
    after: &mut Option<String>,
) -> Result<u64, DataError> {
    let checked_at = crate::lease_clock::lease_now(tx, now).await?;
    // Take all node locks before any session lock. The second statement
    // sees the current epochs and sessions of the now-locked nodes.
    let mut ids: Vec<String> = sqlx::query_scalar(SELECT_EXPIRED_NODES)
        .bind(checked_at)
        .bind(after.as_deref())
        .bind(BATCH_SIZE as i64)
        .fetch_all(&mut *tx)
        .await?;
    let reopened = if ids.is_empty() {
        0
    } else {
        sqlx::query_scalar::<_, i64>(REOPEN_EXPIRED_NODES)
            .bind(&ids)
            .bind(checked_at)
            .fetch_one(&mut *tx)
            .await? as u64
    };
    // Advance by inspected nodes even if a busy session deferred every one.
    *after = if ids.len() == BATCH_SIZE {
        ids.pop()
    } else {
        None
    };
    Ok(reopened)
}

async fn reclaim_guards(
    tx: &mut PgConnection,
    after: &mut Option<String>,
) -> Result<u64, DataError> {
    let mut ids: Vec<String> = sqlx::query_scalar(EXPIRE_DISPATCH_GUARDS)
        .bind(after.as_deref())
        .bind(BATCH_SIZE as i64)
        .fetch_all(&mut *tx)
        .await?;
    let released = ids.len();
    *after = if released == BATCH_SIZE {
        ids.pop()
    } else {
        None
    };
    Ok(released as u64)
}

async fn reclaim_stale_proposals(tx: &mut PgConnection, now: f64) -> Result<u64, DataError> {
    let superseded: i64 = sqlx::query_scalar(SUPERSEDE_STALE_PROPOSALS)
        .bind(now)
        .bind(BATCH_SIZE as i64)
        .fetch_one(&mut *tx)
        .await?;
    Ok(superseded.max(0) as u64)
}

const SUPERSEDE_STALE_PROPOSALS: &str = "
WITH stale AS (
    SELECT rp.proposal_id
    FROM replan_proposals rp
    LEFT JOIN nodes n ON n.node_id = rp.target_node_id
    WHERE rp.status = 'PENDING'
      AND (
          n.node_id IS NULL
          OR n.status IN ('VERIFIED', 'PRUNED')
          OR n.version <> rp.target_version
      )
    ORDER BY rp.proposal_id
    LIMIT $2
    FOR UPDATE OF rp SKIP LOCKED
), updated AS (
    UPDATE replan_proposals rp
    SET status = 'SUPERSEDED',
        review_note = CASE
            WHEN rp.review_note = '' THEN 'target node state or version changed'
            ELSE rp.review_note
        END,
        reviewed_at = $1
    FROM stale
    WHERE rp.proposal_id = stale.proposal_id
    RETURNING rp.proposal_id
)
SELECT count(*) FROM updated";

const SELECT_EXPIRED_NODES: &str = "
SELECT node_id
FROM nodes
WHERE status = 'LEASED' AND lease_expires_at <= $1
  AND ($2::text IS NULL OR node_id > $2)
ORDER BY node_id
LIMIT $3
FOR UPDATE SKIP LOCKED";

// A node and all its current ACTIVE sessions form one unit. If a session
// is busy, leave the whole lease for the next sweep. Leases with no session
// are still reclaimable. Capture inactivity before clearing the 0019 budgets.
const REOPEN_EXPIRED_NODES: &str = "
WITH expired AS MATERIALIZED (
    SELECT node_id, lease_epoch,
           CASE WHEN lease_expires_at = initial_activity_deadline_at
                THEN 'EXPIRED_INITIAL_INACTIVITY'
                ELSE 'EXPIRED'
           END AS outcome
    FROM nodes
    WHERE node_id = ANY($1) AND status = 'LEASED' AND lease_expires_at <= $2
), active_sessions AS MATERIALIZED (
    SELECT s.session_id, s.node_id
    FROM contribution_sessions s
    JOIN expired e USING (node_id, lease_epoch)
    WHERE s.outcome = 'ACTIVE'
), locked_sessions AS MATERIALIZED (
    SELECT s.session_id
    FROM contribution_sessions s
    JOIN active_sessions a USING (session_id)
    ORDER BY s.session_id
    FOR UPDATE OF s SKIP LOCKED
), deferred AS (
    SELECT a.node_id
    FROM active_sessions a
    LEFT JOIN locked_sessions l USING (session_id)
    WHERE l.session_id IS NULL
), reopened AS (
    UPDATE nodes n
    SET status = 'OPEN',
        settlement_mode = NULL,
        lease_released_at = n.lease_expires_at,
        lease_started_at = NULL,
        claimed_by = NULL,
        lease_expires_at = NULL,
        initial_activity_deadline_at = NULL,
        session_deadline_at = NULL,
        max_verify_attempts = NULL,
        token_budget = NULL,
        verify_attempts_used = 0
    FROM expired e
    WHERE n.node_id = e.node_id AND n.lease_epoch = e.lease_epoch
      AND NOT EXISTS (SELECT 1 FROM deferred d WHERE d.node_id = n.node_id)
    RETURNING n.node_id, n.lease_epoch, e.outcome
), closed AS (
    UPDATE contribution_sessions s
    SET outcome = r.outcome,
        ended_at = $2,
        active_seconds = GREATEST(0.0, s.last_activity_at - s.started_at)
    FROM reopened r
    WHERE s.node_id = r.node_id AND s.lease_epoch = r.lease_epoch AND s.outcome = 'ACTIVE'
)
SELECT count(*) FROM reopened";

const EXPIRE_DISPATCH_GUARDS: &str = "
WITH expired AS (
    SELECT guard_id
    FROM pm_project_dispatch_guards
    WHERE active AND expires_at IS NOT NULL AND expires_at <= clock_timestamp()
      AND ($1::text IS NULL OR guard_id > $1::text::uuid)
    ORDER BY guard_id
    LIMIT $2
    FOR UPDATE SKIP LOCKED
), released AS (
    UPDATE pm_project_dispatch_guards g
    SET active = FALSE,
        released_at = COALESCE(g.released_at, clock_timestamp()),
        release_reason = COALESCE(g.release_reason, 'expired')
    FROM expired
    WHERE g.guard_id = expired.guard_id
    RETURNING g.guard_id
)
SELECT guard_id::text FROM released ORDER BY released.guard_id";
