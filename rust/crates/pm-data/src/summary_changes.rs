//! Explicit transactional helpers for maintaining `node_summary_changes`.
//!
//! Replaces the retired PostgreSQL `summary_on_insert`, `summary_on_update`,
//! `summary_on_failure`, and `summary_on_failure_update` triggers (migration
//! `0020-drop-summary-change-triggers.sql`).
//!
//! All helpers operate inside the caller's read-write transaction so summary
//! cursor updates commit or roll back atomically with the underlying `nodes`
//! or `negative_cache` mutation. Batch upserts sort by `node_id ASC` to follow
//! the global lock order and prevent cross-transaction deadlocks.

use crate::DataError;
use sqlx::PgConnection;

const UPSERT_NODE_SUMMARY_CHANGE: &str = "
INSERT INTO node_summary_changes(node_id, task_id)
VALUES ($1, $2)
ON CONFLICT (node_id) DO UPDATE
SET task_id = EXCLUDED.task_id,
    change_id = DEFAULT";

const UPSERT_NODE_SUMMARY_CHANGE_BY_ID: &str = "
INSERT INTO node_summary_changes(node_id, task_id)
SELECT node_id, task_id
FROM nodes
WHERE node_id = $1
ON CONFLICT (node_id) DO UPDATE
SET task_id = EXCLUDED.task_id,
    change_id = DEFAULT";

const UPSERT_NODE_SUMMARY_CHANGES_BATCH: &str = "
INSERT INTO node_summary_changes(node_id, task_id)
SELECT node_id, task_id
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
ON CONFLICT (node_id) DO UPDATE
SET task_id = EXCLUDED.task_id,
    change_id = DEFAULT";

/// Upsert a single `node_summary_changes` row when both `node_id` and `task_id`
/// are already known in the active transaction.
pub async fn touch_node_summary_change(
    tx: &mut PgConnection,
    node_id: &str,
    task_id: &str,
) -> Result<(), DataError> {
    sqlx::query(UPSERT_NODE_SUMMARY_CHANGE)
        .bind(node_id)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Upsert a single `node_summary_changes` row by looking up `task_id` from the
/// locked `nodes` row inside the active transaction.
pub async fn touch_node_summary_change_by_id(
    tx: &mut PgConnection,
    node_id: &str,
) -> Result<(), DataError> {
    sqlx::query(UPSERT_NODE_SUMMARY_CHANGE_BY_ID)
        .bind(node_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Upsert `node_summary_changes` for a batch of `node_id`s in deterministic
/// `node_id ASC` lock order. No-op when `node_ids` is empty.
pub async fn touch_node_summary_changes(
    tx: &mut PgConnection,
    node_ids: &[String],
) -> Result<(), DataError> {
    if node_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(UPSERT_NODE_SUMMARY_CHANGES_BATCH)
        .bind(node_ids)
        .execute(&mut *tx)
        .await?;
    Ok(())
}
