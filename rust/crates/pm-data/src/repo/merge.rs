//! Recover terminal Lean tasks after a restart. No transaction spans a verifier RPC.
use super::PgRepositories;
use crate::DataError;
use serde::Deserialize;
use sqlx::Connection;

mod finish;
mod load;
pub mod multi_file;
mod retry;

pub use multi_file::{
    MultiMergeRepository, MultiMergeTopologySnapshot, MULTI_MERGE_EXPORT_FORMAT_VERSION,
};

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
