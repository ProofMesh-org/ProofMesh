use super::{
    load, lock_task_merge_retry, merge_root_node_id, DataError, MergeTask, PgRepositories,
};

impl PgRepositories {
    /// Only the first completion of a still-terminal generation can publish source.
    pub async fn finish_merge(
        &self,
        task: &MergeTask,
        result: Result<(&str, &str), &str>,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, &task.task_id).await?;
        let root_id = result.is_ok().then(|| merge_root_node_id(task)).flatten();
        // Include the root in the ordered pass. Locking it separately for
        // the verification FK can deadlock with a planner holding a smaller child.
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
            && crate::repo::fragment_usage::fragment_usage(&mut tx, &task.task_id, None, &[])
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
}
