//! Bound a merge read before transferring proof text. All reads share the
//! REPEATABLE READ snapshot opened by PgPoolHandle::begin_read_only.
use super::{lock_task_merge_retry, DataError, MergeNode, MergeTask, PgRepositories};
use sqlx::{postgres::PgRow, types::Json, PgConnection, Row};

// Leave headroom for declarations, dependencies and whitespace removed by the
// assembler. This is a read budget, independent of the final Lean source limit.
const MERGE_READ_BUDGET: i64 = 16 * 1024 * 1024;
const LOAD_RETRY_SECONDS: f64 = 60.0;

// Only a load deferral for this exact version suppresses the candidate. Normal
// verifier retries are checked later, against the hash of the assembled module.
const NEXT: &str = r#"
 SELECT t.task_id, t.merge_version FROM tasks t
 WHERE t.backend='lean' AND t.merge_mode='single_file'
 AND t.status IN ('ACTIVE','MERGED') AND t.merge_version>0
 AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
             AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED','DECOMPOSED'))
 AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                 AND n.status NOT IN ('VERIFIED','DECOMPOSED','PRUNED'))
 AND NOT EXISTS (SELECT 1 FROM task_merge_retries r WHERE r.task_id=t.task_id
                 AND r.generation LIKE '%:load:' || t.merge_version::text || ':%'
                 AND r.retry_at > EXTRACT(EPOCH FROM statement_timestamp())::float8)
 ORDER BY (t.task_id <= $1), t.task_id LIMIT 1
"#;

// Charge logical bytes, including compressed text, plus allowances for each
// node (192) and each child string (24). Count physical children once, then
// only extra DAG edges. Cast before addition to avoid 32-bit overflow.
const READ_BYTES: &str = r#"
 SELECT (octet_length(t.task_id)::bigint + octet_length(t.module_name)
      + octet_length(t.frozen_statement) + octet_length(t.shared_prelude)
      + octet_length(t.imports) + octet_length(t.allowed_imports)
      + (SELECT coalesce(sum(192::bigint + octet_length(n.node_id)
          + octet_length(n.statement) + octet_length(n.imports) + octet_length(n.depends_on)
          + coalesce(octet_length(CASE WHEN n.status='VERIFIED' THEN n.verified_body ELSE n.glue_proof END),0)
          + octet_length(CASE WHEN n.status='VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END)
          + CASE WHEN n.parent_node_id IS NULL THEN 0 ELSE 24 + octet_length(n.node_id) END),0)
         FROM nodes n WHERE n.task_id=t.task_id AND n.status<>'PRUNED')
      + (SELECT coalesce(sum(24::bigint + octet_length(e.child_id)),0)
         FROM node_edges e
         JOIN nodes child ON child.task_id=e.task_id AND child.node_id=e.child_id
         JOIN nodes parent ON parent.task_id=e.task_id AND parent.node_id=e.parent_id
         WHERE e.task_id=t.task_id AND child.status<>'PRUNED' AND parent.status<>'PRUNED'
           AND child.parent_node_id IS DISTINCT FROM e.parent_id)
      )::bigint
 FROM tasks t WHERE t.task_id=$1
"#;

const TASK: &str = r#"
 SELECT module_name, frozen_statement, shared_prelude,
    CASE WHEN jsonb_typeof(pm_json_extract_jsonb(imports, '$')) = 'array'
         THEN pm_json_extract_jsonb(imports, '$') ELSE '[]'::jsonb END AS imports,
    CASE WHEN jsonb_typeof(pm_json_extract_jsonb(allowed_imports, '$')) = 'array'
         THEN pm_json_extract_jsonb(allowed_imports, '$') ELSE '[]'::jsonb END AS allowed_imports
 FROM tasks WHERE task_id=$1
"#;

const NODES: &str = r#"
 SELECT n.node_id, n.seq, n.version, n.lease_epoch, n.parent_node_id IS NULL AS root, n.statement,
    (SELECT max(v.run_id) FROM verifications v WHERE v.node_id=n.node_id
       AND v.lease_epoch=n.lease_epoch AND v.backend='lean' AND v.ok=1 AND v.guard_ok=1
       AND v.compiler_checked=1 AND v.counts_toward_job_outcome=1
       AND v.tier=CASE WHEN n.status='VERIFIED' THEN 'L1' ELSE 'GLUE' END) AS verification_run,
    CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.imports, '$')) = 'array'
         THEN pm_json_extract_jsonb(n.imports, '$') ELSE '[]'::jsonb END AS imports,
    CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.depends_on, '$')) = 'array'
         THEN pm_json_extract_jsonb(n.depends_on, '$') ELSE '[]'::jsonb END AS deps,
    n.status='DECOMPOSED' AS decomposed,
    CASE WHEN n.status='VERIFIED' THEN n.verified_body ELSE n.glue_proof END AS body,
    CASE WHEN n.status='VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END AS helpers,
    ARRAY(SELECT c.node_id FROM (
        SELECT child.node_id,child.seq FROM nodes child WHERE child.task_id=n.task_id
             AND child.parent_node_id=n.node_id AND child.status<>'PRUNED'
        UNION
        SELECT child.node_id,child.seq FROM node_edges e JOIN nodes child
             ON e.child_id=child.node_id AND e.task_id=child.task_id
             WHERE e.task_id=n.task_id AND e.parent_id=n.node_id AND child.status<>'PRUNED'
    ) c ORDER BY c.seq) AS children
 FROM nodes n WHERE n.task_id=$1 AND n.status<>'PRUNED' ORDER BY n.seq
"#;

pub(super) async fn load_task(
    tx: &mut PgConnection,
    task_id: &str,
    merge_version: i32,
) -> Result<MergeTask, DataError> {
    let bytes: i64 = sqlx::query_scalar(READ_BYTES)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
    if bytes > MERGE_READ_BUDGET {
        return Err(DataError::InvalidInput(format!(
            "merge input estimate {bytes} bytes exceeds read budget {MERGE_READ_BUDGET} bytes"
        )));
    }
    let task = sqlx::query(TASK).bind(task_id).fetch_one(&mut *tx).await?;
    // Decode individual rows directly into the bounded graph. No whole-graph
    // JSONB object or intermediate serde_json::Value is materialized.
    let nodes = sqlx::query(NODES)
        .bind(task_id)
        .try_map(|n: PgRow| {
            Ok(MergeNode {
                id: n.try_get("node_id")?,
                seq: n.try_get("seq")?,
                version: n.try_get("version")?,
                lease_epoch: n.try_get("lease_epoch")?,
                root: n.try_get("root")?,
                verification_run: n.try_get("verification_run")?,
                statement: n.try_get("statement")?,
                imports: n.try_get::<Json<Vec<String>>, _>("imports")?.0,
                deps: n.try_get::<Json<Vec<String>>, _>("deps")?.0,
                decomposed: n.try_get("decomposed")?,
                body: n.try_get("body")?,
                helpers: n.try_get("helpers")?,
                children: n.try_get("children")?,
            })
        })
        .fetch_all(tx)
        .await?;
    Ok(MergeTask {
        task_id: task_id.to_owned(),
        merge_version,
        module_name: task.try_get("module_name")?,
        frozen_statement: task.try_get("frozen_statement")?,
        imports: task.try_get::<Json<Vec<String>>, _>("imports")?.0,
        allowed_imports: task.try_get::<Json<Vec<String>>, _>("allowed_imports")?.0,
        shared_prelude: task.try_get("shared_prelude")?,
        nodes,
    })
}

impl PgRepositories {
    pub(super) async fn read_next_merge_task(
        &self,
        cursor: &mut String,
        defer_failures: bool,
    ) -> Result<Option<MergeTask>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let candidate = sqlx::query_as::<_, (String, i32)>(NEXT)
            .bind(cursor.as_str())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((task_id, version)) = candidate else {
            tx.commit().await?;
            return Ok(None);
        };
        // Even a failed estimate, decode, commit or retry write must yield the
        // next turn to the following candidate.
        *cursor = task_id;
        match load_task(&mut tx, cursor, version).await {
            Ok(task) => {
                tx.commit().await?;
                Ok(Some(task))
            }
            Err(error) if defer_failures => {
                drop(tx);
                if matches!(error, DataError::InvalidInput(_)) {
                    let promoted = self.promote_task_to_multi_file(cursor, version).await?;
                    tracing::info!(
                        task_id = %cursor, merge_version = version, promoted, %error,
                        "task exceeded single-file read budget; promoted to multi_file merge mode"
                    );
                    return Ok(None);
                }
                let reason = match &error {
                    DataError::Decode(_) => "decode",
                    _ => "read",
                };
                tracing::warn!(
                    task_id = %cursor, merge_version = version, reason, %error,
                    retry_seconds = LOAD_RETRY_SECONDS,
                    "whole-task merge input deferred"
                );
                self.defer_merge_load(cursor, version, reason).await?;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    // The retry table has one row per task. Append a versioned reason to the
    // verifier generation, preserving its request identity and attempt across
    // transient read failures. A later replan must fence this write as well.
    async fn defer_merge_load(
        &self,
        task_id: &str,
        version: i32,
        reason: &str,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        lock_task_merge_retry(&mut tx, task_id).await?;
        sqlx::query(
            r#"WITH current_task AS (
                 SELECT task_id FROM tasks t
                 WHERE task_id=$1 AND merge_version=$2 AND backend='lean'
                   AND status IN ('ACTIVE','MERGED')
                   AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                               AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED','DECOMPOSED'))
                   AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id=t.task_id
                                   AND n.status NOT IN ('VERIFIED','DECOMPOSED','PRUNED'))
                 FOR NO KEY UPDATE
               )
               INSERT INTO task_merge_retries AS r (task_id,generation,attempt,retry_at,updated_at)
               SELECT task_id, $3, 1, EXTRACT(EPOCH FROM statement_timestamp())::float8 + $4,
                      EXTRACT(EPOCH FROM statement_timestamp())::float8
               FROM current_task
               ON CONFLICT (task_id) DO UPDATE SET
                   generation=split_part(r.generation, ':load:', 1) || EXCLUDED.generation,
                   retry_at=EXCLUDED.retry_at, updated_at=EXCLUDED.updated_at"#,
        )
        .bind(task_id)
        .bind(version)
        .bind(format!(":load:{version}:{reason}"))
        .bind(LOAD_RETRY_SECONDS)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
