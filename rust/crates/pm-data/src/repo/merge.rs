//! Recover terminal Lean tasks after a restart. No transaction spans a verifier RPC.
use super::PgRepositories;
use crate::DataError;
use serde::Deserialize;
use sqlx::{Connection, Row};

/// Dedicated-connection RAII guard holding the 2-arg schema-scoped
/// `pm_reconcile_merge` session advisory lock.
///
/// Using [`crate::PgPoolHandle::dedicated_connection`] guarantees both lock
/// acquisition and unlock run on the exact same PostgreSQL session without
/// occupying a pool slot; dropping the guard on task cancellation closes the
/// dedicated backend so PostgreSQL releases the lock automatically.
pub struct MergeLockGuard {
    conn: Option<sqlx::PgConnection>,
}

impl MergeLockGuard {
    pub async fn release(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sqlx::query(
                "SELECT pg_advisory_unlock(hashtext('pm_reconcile_merge'), hashtext(current_schema()))",
            )
            .execute(&mut conn)
            .await;
            let _ = conn.close().await;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
pub struct MergeNode {
    pub id: String,
    pub root: bool,
    pub statement: String,
    pub imports: Vec<String>,
    pub deps: Vec<String>,
    pub children: Vec<String>,
    pub body: Option<String>,
    pub helpers: String,
    pub decomposed: bool,
    pub seq: i64,
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub lease_epoch: i32,
    #[serde(default)]
    pub verification_run: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
pub struct MergeTask {
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub allowed_imports: Vec<String>,
    pub shared_prelude: String,
    pub nodes: Vec<MergeNode>,
}

/// Persistent retry/backoff state for whole-task Lean merge preflight (`C-048`, migration 0035).
#[derive(Debug, Clone, PartialEq)]
pub struct MergeRetryRecord {
    pub task_id: String,
    pub generation: String,
    pub attempt: u64,
    pub retry_at: f64,
    pub updated_at: f64,
}

/// Standardized 2-arg schema+task scoped transaction advisory lock serializing
/// `task_merge_retries` mutations and terminal `finish_merge` cleanup per task.
async fn lock_task_merge_retry(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
) -> Result<(), DataError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
             hashtext('pm_reconcile_merge'), \
             hashtext(current_schema() || ':' || $1)\
         )",
    )
    .bind(task_id)
    .execute(tx)
    .await?;
    Ok(())
}

mod load;
pub mod multi_file;
pub use multi_file::{
    MultiMergeRepository, MultiMergeTopologySnapshot, MULTI_MERGE_EXPORT_FORMAT_VERSION,
};

// Global lock order `nodes -> tasks`: acquire `FOR KEY SHARE` on the root node
// before locking the task row so the subsequent `verifications`
// FK check on `nodes(root.id)` cannot invert lock order against Planner
// `nodes FOR UPDATE -> tasks` transactions (`40P01`).
const LOCK_MERGE_ROOT_FOR_KEY_SHARE: &str = "SELECT 1 FROM nodes WHERE node_id = $1 FOR KEY SHARE";

fn merge_root_node_id(task: &MergeTask) -> Option<&str> {
    task.nodes.iter().find(|n| n.root).map(|n| n.id.as_str())
}

impl PgRepositories {
    /// Acquire the 2-arg schema-scoped `pm_reconcile_merge` advisory lock on a
    /// dedicated non-pooled PostgreSQL connection so only one replica runs
    /// whole-task merge reconciliation at a time per schema.
    pub async fn try_acquire_merge_lock(&self) -> Result<Option<MergeLockGuard>, DataError> {
        let mut conn = self.pool.dedicated_connection().await?;
        let acquired: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_lock(hashtext('pm_reconcile_merge'), hashtext(current_schema()))",
        )
        .fetch_one(&mut conn)
        .await?;
        if acquired {
            Ok(Some(MergeLockGuard { conn: Some(conn) }))
        } else {
            let _ = conn.close().await;
            Ok(None)
        }
    }

    /// Inspect the next eligible task without recording a retry on failure.
    pub async fn next_merge_task(&self, after: &str) -> Result<Option<MergeTask>, DataError> {
        self.read_next_merge_task(&mut after.to_owned(), false)
            .await
    }

    /// Only the first completion of a still-terminal generation can publish source.
    pub async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, &task.task_id).await?;
        let root_id = result.is_ok().then(|| merge_root_node_id(task)).flatten();
        if let Some(root_id) = root_id {
            sqlx::query(LOCK_MERGE_ROOT_FOR_KEY_SHARE)
                .bind(root_id)
                .fetch_optional(&mut *tx)
                .await?;
        }
        // Match planner's `nodes -> tasks` lock order. Lock all inputs before
        // the task row, then reload through the bounded loader under this txn.
        sqlx::query("SELECT node_id FROM nodes WHERE task_id=$1 ORDER BY node_id FOR UPDATE")
            .bind(&task.task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT parent_id FROM node_edges WHERE task_id=$1 ORDER BY parent_id,child_id FOR UPDATE")
            .bind(&task.task_id).execute(&mut *tx).await?;
        let current = sqlx::query_as::<_, (i32, bool)>(
            "SELECT merge_version, single_file_recovery FROM tasks WHERE task_id=$1 AND merge_mode='single_file' FOR UPDATE",
        )
        .bind(&task.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current_version, recovery)) = current else {
            tx.rollback().await?;
            return Ok(false);
        };
        let fresh = load::load_task(&mut tx, &task.task_id, current_version).await?;
        if fresh != *task {
            tx.rollback().await?;
            return Ok(false);
        }
        // Rendering can trim stored fragments. Check both measurements
        // under the merge locks before publishing a recovery generation.
        let limit = pm_domain::MAX_TASK_SOURCE_BYTES;
        let stored_over = recovery
            && result.is_ok()
            && super::fragment_usage::fragment_usage(&mut tx, &task.task_id, None, &[])
                .await?
                .is_some_and(|usage| usage.current > limit as u64);
        let result = match result {
            Ok((source, _)) if source.len() > limit => Err("merged proof exceeds 2 MiB"),
            Ok(_) if stored_over => {
                Err("Recovery requires stored fragments within 2 MiB. Reduce source and retry.")
            }
            other => other,
        };
        let (status, source, error) = match result {
            Ok((source, _)) => ("PREFLIGHT_PASSED", Some(source), None),
            Err(reason) => ("MERGE_FAILED", None, Some(reason)),
        };
        let applied = sqlx::query(
            "UPDATE tasks t SET status=$3,merged_source=$4,merged_manifest_json=NULL,merge_error=$5,
                 single_file_recovery=single_file_recovery AND $3 <> 'PREFLIGHT_PASSED'
             WHERE task_id=$1 AND merge_mode='single_file' AND merge_version=$2 AND status IN ('ACTIVE','MERGED') AND backend='lean'
               AND frozen_statement=$6 AND module_name=$7
               AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED','DECOMPOSED'))
               AND NOT EXISTS (SELECT 1 FROM nodes n
                WHERE n.task_id=t.task_id AND n.status NOT IN ('VERIFIED','DECOMPOSED','PRUNED'))",
        )
        .bind(&task.task_id)
        .bind(task.merge_version)
        .bind(status)
        .bind(source)
        .bind(error)
        .bind(&task.frozen_statement)
        .bind(&task.module_name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if applied {
            sqlx::query("DELETE FROM task_merge_retries WHERE task_id = $1")
                .bind(&task.task_id)
                .execute(&mut *tx)
                .await?;
        }
        if let (true, Ok((_, request_id))) = (applied, result) {
            let root_id = root_id.ok_or_else(|| DataError::Query("missing merge root".into()))?;
            sqlx::query(
                "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,
                duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
                SELECT node_id,lease_epoch,'FULL','lean',1,1,0,'',$2,1 FROM nodes WHERE node_id=$1",
            )
            .bind(root_id)
            .bind(format!("Trusted full-file Lean preflight {request_id}"))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(applied)
    }

    /// Check or initialize persistent retry state for `(task_id, generation)` under
    /// the standardized 2-arg schema+task advisory lock. Returns `Ok(None)` when
    /// backoff has not yet elapsed (`now < retry_at`), or `Ok(Some(attempt))` when
    /// ready to poll/enqueue.
    pub async fn prepare_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        now: f64,
    ) -> Result<Option<u64>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        let existing = sqlx::query(
            "SELECT generation, attempt, retry_at \
             FROM task_merge_retries WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            let stored_gen: String = row.try_get("generation")?;
            let attempt_i64: i64 = row.try_get("attempt")?;
            let retry_at: f64 = row.try_get("retry_at")?;
            // A load deferral preserves the verifier generation and attempt.
            // Restore the original key so schedule_merge_retry can match it.
            let verifier_gen = stored_gen
                .split_once(":load:")
                .map_or(stored_gen.as_str(), |(id, _)| id);
            if verifier_gen == generation {
                let attempt = u64::try_from(attempt_i64).map_err(|_| {
                    DataError::Decode(format!("invalid merge retry attempt: {attempt_i64}"))
                })?;
                if now < retry_at {
                    tx.commit().await?;
                    return Ok(None);
                }
                if stored_gen != generation {
                    sqlx::query("UPDATE task_merge_retries SET generation=$2 WHERE task_id=$1")
                        .bind(task_id)
                        .bind(generation)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                return Ok(Some(attempt));
            }
        }
        sqlx::query(
            "INSERT INTO task_merge_retries(task_id, generation, attempt, retry_at, updated_at) \
             VALUES($1, $2, 1, $3, $3) \
             ON CONFLICT (task_id) DO UPDATE \
                 SET generation = EXCLUDED.generation, \
                     attempt = 1, \
                     retry_at = EXCLUDED.retry_at, \
                     updated_at = EXCLUDED.updated_at",
        )
        .bind(task_id)
        .bind(generation)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(1))
    }

    /// Persist the next retry deadline (and optionally incremented attempt counter)
    /// for `(task_id, generation, attempt)` under the per-task advisory lock.
    pub async fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        next_attempt: u64,
        retry_at: f64,
        now: f64,
    ) -> Result<(), DataError> {
        let attempt_i64 = i64::try_from(attempt)
            .map_err(|_| DataError::InvalidInput("merge retry attempt out of range".into()))?;
        let next_i64 = i64::try_from(next_attempt.min(i64::MAX as u64))
            .map_err(|_| DataError::InvalidInput("next merge retry attempt out of range".into()))?;
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        sqlx::query(
            "UPDATE task_merge_retries \
             SET attempt = $4, retry_at = $5, updated_at = $6 \
             WHERE task_id = $1 AND generation = $2 AND attempt = $3",
        )
        .bind(task_id)
        .bind(generation)
        .bind(attempt_i64)
        .bind(next_i64)
        .bind(retry_at)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Remove persisted retry state for `task_id` under the per-task advisory lock.
    pub async fn clear_merge_retry(&self, task_id: &str) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        sqlx::query("DELETE FROM task_merge_retries WHERE task_id = $1")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Repository boundary for whole-task Lean merge reconciliation (`C-055`, `C-048`).
///
/// Inherent methods on [`PgRepositories`] remain intact so integration tests
/// calling them directly continue compiling without change.
#[async_trait::async_trait]
pub trait MergeTaskRepository: Send + Sync {
    async fn try_acquire_merge_lock(&self) -> Result<Option<MergeLockGuard>, DataError>;
    async fn next_merge_task(&self, after: &str) -> Result<Option<MergeTask>, DataError>;
    /// Advance as soon as the candidate is known, including on load failures.
    async fn advance_merge_task(
        &self,
        cursor: &mut String,
    ) -> Result<Option<MergeTask>, DataError> {
        let task = self.next_merge_task(cursor).await?;
        if let Some(task) = &task {
            cursor.clone_from(&task.task_id);
        }
        Ok(task)
    }
    /// Clear retry state atomically only when the generation is still current.
    async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError>;
    /// Automatically promote an oversized task from `single_file` to `multi_file`
    /// unless it requires single-file recovery, in which case fail the merge.
    async fn promote_task_to_multi_file(
        &self,
        _task_id: &str,
        _merge_version: i32,
    ) -> Result<bool, DataError> {
        Ok(false)
    }
    async fn prepare_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        now: f64,
    ) -> Result<Option<u64>, DataError>;
    async fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        next_attempt: u64,
        retry_at: f64,
        now: f64,
    ) -> Result<(), DataError>;
    async fn clear_merge_retry(&self, task_id: &str) -> Result<(), DataError>;
}

#[async_trait::async_trait]
impl MergeTaskRepository for PgRepositories {
    async fn try_acquire_merge_lock(&self) -> Result<Option<MergeLockGuard>, DataError> {
        PgRepositories::try_acquire_merge_lock(self).await
    }

    async fn next_merge_task(&self, after: &str) -> Result<Option<MergeTask>, DataError> {
        PgRepositories::next_merge_task(self, after).await
    }

    async fn advance_merge_task(
        &self,
        cursor: &mut String,
    ) -> Result<Option<MergeTask>, DataError> {
        self.read_next_merge_task(cursor, true).await
    }

    async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError> {
        PgRepositories::finish_merge(self, task, result).await
    }

    async fn promote_task_to_multi_file(
        &self,
        task_id: &str,
        merge_version: i32,
    ) -> Result<bool, DataError> {
        PgRepositories::promote_task_to_multi_file(self, task_id, merge_version).await
    }

    async fn prepare_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        now: f64,
    ) -> Result<Option<u64>, DataError> {
        PgRepositories::prepare_merge_retry(self, task_id, generation, now).await
    }

    async fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        next_attempt: u64,
        retry_at: f64,
        now: f64,
    ) -> Result<(), DataError> {
        PgRepositories::schedule_merge_retry(
            self,
            task_id,
            generation,
            attempt,
            next_attempt,
            retry_at,
            now,
        )
        .await
    }

    async fn clear_merge_retry(&self, task_id: &str) -> Result<(), DataError> {
        PgRepositories::clear_merge_retry(self, task_id).await
    }
}

#[cfg(test)]
mod tests;
