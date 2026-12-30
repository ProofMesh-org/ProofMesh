use super::super::{lock_task_merge_retry, LOCK_MERGE_ROOT_FOR_KEY_SHARE};
use super::{DataError, PgRepositories};
use pm_domain::MERGE_MODE_MULTI_FILE;

// READ COMMITTED refreshes a waiting UPDATE's target row, but not its nodes
// subqueries. Wait here so those predicates see any children the planner added
// without advancing merge_version. Missing tasks remain a conditional miss.
async fn lock_merge_task(db: &mut sqlx::PgConnection, task_id: &str) -> Result<(), DataError> {
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = $1 FOR UPDATE")
        .bind(task_id)
        .execute(db)
        .await?;
    Ok(())
}

impl PgRepositories {
    /// Atomically transitions a terminal Lean task from `single_file` to
    /// `multi_file` when its assembled source exceeds the 2 MiB single-file
    /// verifier limit or the 16 MiB single-file read budget. A recovery
    /// generation must fail closed instead of bypassing the single-file gate.
    pub async fn promote_task_to_multi_file(
        &self,
        task_id: &str,
        merge_version: i32,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        lock_merge_task(&mut tx, task_id).await?;
        let mode = sqlx::query_scalar::<_, String>(
            "UPDATE tasks t
             SET merge_mode = CASE WHEN single_file_recovery THEN merge_mode ELSE $3 END,
                 status = CASE WHEN single_file_recovery THEN 'MERGE_FAILED' ELSE status END,
                 merge_error = CASE WHEN single_file_recovery
                     THEN 'Recovery requires a single-file proof within 2 MiB. Reduce source and retry.'
                     ELSE merge_error END
             WHERE task_id = $1
               AND merge_version = $2
               AND status IN ('ACTIVE', 'MERGED')
               AND backend = 'lean'
               AND merge_mode = 'single_file'
               AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
                           AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED', 'DECOMPOSED'))
               AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
                               AND n.status NOT IN ('VERIFIED', 'DECOMPOSED', 'PRUNED'))
             RETURNING merge_mode",
        )
        .bind(task_id)
        .bind(merge_version)
        .bind(MERGE_MODE_MULTI_FILE)
        .fetch_optional(&mut *tx)
        .await?;
        if mode.is_some() {
            sqlx::query("DELETE FROM task_merge_retries WHERE task_id = $1")
                .bind(task_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(mode.as_deref() == Some(MERGE_MODE_MULTI_FILE))
    }

    /// Atomically records the verified multi-file Lake merge outcome, fenced
    /// by `merge_version`, `frozen_statement`, `module_name`, and terminal
    /// node status while preserving global `nodes -> tasks` lock order.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_multi_file_merge(
        &self,
        task_id: &str,
        merge_version: i32,
        root_node_id: &str,
        frozen_statement: &str,
        module_name: &str,
        outcome: Result<(&str, &str, &str, u64), &str>,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        if outcome.is_ok() {
            sqlx::query(LOCK_MERGE_ROOT_FOR_KEY_SHARE)
                .bind(root_node_id)
                .fetch_optional(&mut *tx)
                .await?;
        }
        lock_merge_task(&mut tx, task_id).await?;
        let (status, manifest_json, error) = match outcome {
            Ok((manifest, _, _, _)) => ("PREFLIGHT_PASSED", Some(manifest), None),
            Err(reason) => ("MERGE_FAILED", None, Some(reason)),
        };
        let applied = sqlx::query(
            "UPDATE tasks t
             SET status = $3,
                 merged_source = NULL,
                 merged_manifest_json = $4,
                 merge_error = $5
             WHERE task_id = $1
               AND merge_version = $2
               AND status IN ('ACTIVE', 'MERGED')
               AND backend = 'lean'
               AND merge_mode = 'multi_file'
               AND frozen_statement = $6
               AND module_name = $7
               AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
                           AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED', 'DECOMPOSED'))
               AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
                               AND n.status NOT IN ('VERIFIED', 'DECOMPOSED', 'PRUNED'))",
        )
        .bind(task_id)
        .bind(merge_version)
        .bind(status)
        .bind(manifest_json)
        .bind(error)
        .bind(frozen_statement)
        .bind(module_name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if applied {
            sqlx::query("DELETE FROM task_merge_retries WHERE task_id = $1")
                .bind(task_id)
                .execute(&mut *tx)
                .await?;
        }
        if let (true, Ok((_, manifest_sha256, worker_id, elapsed_ms))) = (applied, outcome) {
            let duration_ms = i64::try_from(elapsed_ms.min(i64::MAX as u64)).unwrap_or(0);
            sqlx::query(
                "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,
                 duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
                 SELECT node_id,lease_epoch,'FULL','lean',1,1,$2,'',$3,1
                 FROM nodes WHERE node_id = $1",
            )
            .bind(root_node_id)
            .bind(duration_ms)
            .bind(format!(
                "Trusted multi-file Lake merge worker={worker_id} manifest={manifest_sha256}"
            ))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(applied)
    }
}
