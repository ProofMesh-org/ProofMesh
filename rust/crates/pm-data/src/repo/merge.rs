//! Recover terminal Lean tasks after a restart. No transaction spans a verifier RPC.
use super::PgRepositories;
use crate::DataError;
use serde::Deserialize;
use sqlx::Row;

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

// One statement so a concurrent replan cannot splice two generations together.
// The cursor wraps even if the oldest task has a long-running verifier job.
const NEXT: &str = r#"
WITH candidate AS (
 SELECT t.* FROM tasks t
 WHERE ($2::text IS NULL OR t.task_id=$2) AND t.backend='lean'
 AND t.status IN ('ACTIVE','MERGED') AND t.merge_version>0
 AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
             AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED','DECOMPOSED'))
 AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                 AND n.status NOT IN ('VERIFIED','DECOMPOSED','PRUNED'))
 ORDER BY (t.task_id <= $1), t.task_id LIMIT 1
)
SELECT jsonb_build_object(
 'task_id',t.task_id,'module_name',t.module_name,'merge_version',t.merge_version,'frozen_statement',t.frozen_statement,
 'imports',t.imports::jsonb,'allowed_imports',t.allowed_imports::jsonb,
 'shared_prelude',t.shared_prelude,'nodes',(
 SELECT coalesce(jsonb_agg(jsonb_build_object(
    'id',n.node_id,'seq',n.seq,'version',n.version,'lease_epoch',n.lease_epoch,
    'verification_run',(SELECT max(v.run_id) FROM verifications v WHERE v.node_id=n.node_id
        AND v.lease_epoch=n.lease_epoch AND v.backend='lean' AND v.ok=1 AND v.guard_ok=1
        AND v.compiler_checked=1 AND v.counts_toward_job_outcome=1
        AND v.tier=CASE WHEN n.status='VERIFIED' THEN 'L1' ELSE 'GLUE' END),
    'root',n.parent_node_id IS NULL,
    'statement',n.statement,'imports',n.imports::jsonb,'deps',n.depends_on::jsonb,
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

impl PgRepositories {
    pub async fn next_merge_task(&self, after: &str) -> Result<Option<MergeTask>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(NEXT)
            .bind(after)
            .bind(Option::<&str>::None)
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
        // Fence replan/revocation between the remote checks and publication.
        // A replan may already hold the node before locking the task. NOWAIT
        // aborts this attempt on contention; reconciliation retries from scratch.
        sqlx::query("SELECT task_id FROM tasks WHERE task_id=$1 FOR UPDATE NOWAIT")
            .bind(&task.task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT node_id FROM nodes WHERE task_id=$1 ORDER BY node_id FOR UPDATE NOWAIT",
        )
        .bind(&task.task_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT parent_id FROM node_edges WHERE task_id=$1 ORDER BY parent_id,child_id FOR UPDATE NOWAIT")
            .bind(&task.task_id).execute(&mut *tx).await?;
        let current = sqlx::query(NEXT)
            .bind("")
            .bind(&task.task_id)
            .fetch_optional(&mut *tx)
            .await?;
        // Complete rollback before reporting a stale snapshot. A caller may
        // immediately retry on a different connection using NOWAIT.
        let Some(row) = current else {
            tx.rollback().await?;
            return Ok(false);
        };
        let doc: serde_json::Value = row.try_get("doc")?;
        let fresh: MergeTask =
            serde_json::from_value(doc).map_err(|e| DataError::Decode(e.to_string()))?;
        if fresh != *task {
            tx.rollback().await?;
            return Ok(false);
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
        if let (true, Ok((_, request_id))) = (applied, result) {
            let root = task
                .nodes
                .iter()
                .find(|n| n.root)
                .ok_or_else(|| DataError::Query("missing merge root".into()))?;
            sqlx::query(
                "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,
                duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
                SELECT node_id,lease_epoch,'FULL','lean',1,1,0,'',$2,1 FROM nodes WHERE node_id=$1",
            )
            .bind(&root.id)
            .bind(format!("Trusted full-file Lean preflight {request_id}"))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(applied)
    }
}
