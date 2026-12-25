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

#[derive(Debug, Clone, PartialEq, Deserialize)]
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
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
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

// One statement so a concurrent replan cannot splice two generations together.
// The cursor wraps even if the oldest task has a long-running verifier job.
const NEXT: &str = r#"
WITH candidate AS (
 SELECT t.* FROM tasks t
 WHERE t.backend='lean' AND t.status IN ('ACTIVE','MERGED') AND t.merge_version>0
 AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
             AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED','DECOMPOSED'))
 AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                 AND n.status NOT IN ('VERIFIED','DECOMPOSED','PRUNED'))
 ORDER BY (t.task_id <= $1), t.task_id LIMIT 1
)
SELECT jsonb_build_object(
 'task_id',t.task_id,'module_name',t.module_name,'merge_version',t.merge_version,'frozen_statement',t.frozen_statement,
 'imports',CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.imports, '$')) = 'array' THEN pm_json_extract_jsonb(t.imports, '$') ELSE '[]'::jsonb END,
 'allowed_imports',CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.allowed_imports, '$')) = 'array' THEN pm_json_extract_jsonb(t.allowed_imports, '$') ELSE '[]'::jsonb END,
 'shared_prelude',t.shared_prelude,'nodes',(
 SELECT coalesce(jsonb_agg(jsonb_build_object(
    'id',n.node_id,'seq',n.seq,'root',n.parent_node_id IS NULL,
    'statement',n.statement,
    'imports',CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.imports, '$')) = 'array' THEN pm_json_extract_jsonb(n.imports, '$') ELSE '[]'::jsonb END,
    'deps',CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.depends_on, '$')) = 'array' THEN pm_json_extract_jsonb(n.depends_on, '$') ELSE '[]'::jsonb END,
    'decomposed',n.status='DECOMPOSED',
    'body',CASE WHEN n.status='VERIFIED' THEN n.verified_body ELSE n.glue_proof END,
    'helpers',CASE WHEN n.status='VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END,
    'children',ARRAY(SELECT c.node_id FROM (
        SELECT child.node_id,child.seq FROM nodes child WHERE child.task_id=t.task_id
             AND child.parent_node_id=n.node_id AND child.status<>'PRUNED'
        UNION
        SELECT child.node_id,child.seq FROM node_edges e JOIN nodes child
             ON e.child_id=child.node_id AND e.task_id=child.task_id
             WHERE e.task_id=t.task_id AND e.parent_id=n.node_id AND child.status<>'PRUNED'
    ) c ORDER BY c.seq)
 ) ORDER BY n.seq),'[]'::jsonb) FROM nodes n WHERE n.task_id=t.task_id AND n.status<>'PRUNED'
)) AS doc FROM candidate t
"#;

// Global lock order `nodes -> tasks`: acquire `FOR KEY SHARE` on the root node
// before `UPDATE tasks` (`FOR NO KEY UPDATE`) so the subsequent `verifications`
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

    pub async fn next_merge_task(&self, after: &str) -> Result<Option<MergeTask>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(NEXT)
            .bind(after)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|row| {
            let doc: serde_json::Value = row.try_get("doc")?;
            serde_json::from_value(doc).map_err(|e| DataError::Decode(e.to_string()))
        })
        .transpose()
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
        let (status, source, error) = match result {
            Ok((source, _)) => ("PREFLIGHT_PASSED", Some(source), None),
            Err(reason) => ("MERGE_FAILED", None, Some(reason)),
        };
        let applied = sqlx::query(
            "UPDATE tasks t SET status=$3,merged_source=$4,merge_error=$5
             WHERE task_id=$1 AND merge_version=$2 AND status IN ('ACTIVE','MERGED') AND backend='lean'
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
            if stored_gen == generation {
                let attempt = u64::try_from(attempt_i64).map_err(|_| {
                    DataError::Decode(format!("invalid merge retry attempt: {attempt_i64}"))
                })?;
                tx.commit().await?;
                if now < retry_at {
                    return Ok(None);
                }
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
    async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError>;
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

    async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError> {
        PgRepositories::finish_merge(self, task, result).await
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
