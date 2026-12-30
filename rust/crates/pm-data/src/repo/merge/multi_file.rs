//! Streaming PostgreSQL access for automatic multi-file Lean 4 Lake merges.
//!
//! All bulk node reads use keyset-batched `REPEATABLE READ READ ONLY` queries
//! (4 rows per batch) piped over a bounded `tokio::sync::mpsc` channel so
//! gigabyte-scale tasks (such as 1.2 GB `L-erdos-p411`) stream through `pm-host`
//! in O(1) memory without risking OOM on small web servers.

use super::{lock_task_merge_retry, DataError, PgRepositories, LOCK_MERGE_ROOT_FOR_KEY_SHARE};
use pm_domain::{
    MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode, MultiMergePendingTask,
    MultiMergeTopologyNode, MERGE_MODE_MULTI_FILE,
};
use sqlx::{postgres::PgRow, types::Json, Row};
use tokio::sync::mpsc;

const STREAM_BATCH_SIZE: i64 = 4;
const STREAM_CHANNEL_CAPACITY: usize = 8;

/// Multi-file export format version emitted in stream headers.
pub const MULTI_MERGE_EXPORT_FORMAT_VERSION: u32 = 1;

/// Lightweight task header + topology rows returned before streaming node bodies.
#[derive(Debug, Clone)]
pub struct MultiMergeTopologySnapshot {
    pub header: MultiMergeExportHeader,
    pub status: String,
    pub merge_mode: String,
    pub nodes: Vec<MultiMergeTopologyNode>,
}

const LIST_PENDING_MULTI_MERGE: &str = r#"
SELECT t.task_id, t.module_name, t.merge_version, t.status,
       (SELECT COUNT(*)::bigint FROM nodes n
        WHERE n.task_id = t.task_id AND n.status <> 'PRUNED') AS node_count,
       (octet_length(t.shared_prelude)::bigint
        + octet_length(t.frozen_statement)::bigint
        + COALESCE((
            SELECT SUM(
                octet_length(n.statement)::bigint
                + COALESCE(octet_length(CASE WHEN n.status = 'VERIFIED' THEN n.verified_body ELSE n.glue_proof END), 0)
                + octet_length(CASE WHEN n.status = 'VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END)
            )
            FROM nodes n
            WHERE n.task_id = t.task_id AND n.status IN ('VERIFIED', 'DECOMPOSED')
        ), 0))::bigint AS estimated_bytes
FROM tasks t
WHERE t.backend = 'lean'
  AND t.merge_mode = 'multi_file'
  AND t.status IN ('ACTIVE', 'MERGED')
  AND t.merge_version > 0
  AND EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
              AND n.parent_node_id IS NULL AND n.status IN ('VERIFIED', 'DECOMPOSED'))
  AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.task_id = t.task_id
                  AND n.status NOT IN ('VERIFIED', 'DECOMPOSED', 'PRUNED'))
ORDER BY t.priority DESC, t.task_id ASC
LIMIT 100
"#;

const HEADER_SQL: &str = r#"
SELECT task_id, merge_version, status, merge_mode, backend, module_name,
       frozen_statement, shared_prelude,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(imports, '$')) = 'array'
            THEN pm_json_extract_jsonb(imports, '$') ELSE '[]'::jsonb END AS imports,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(allowed_imports, '$')) = 'array'
            THEN pm_json_extract_jsonb(allowed_imports, '$') ELSE '[]'::jsonb END AS allowed_imports
FROM tasks
WHERE task_id = $1
"#;

const TOPOLOGY_SQL: &str = r#"
SELECT n.node_id, n.seq, n.parent_node_id IS NULL AS root, n.statement,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.imports, '$')) = 'array'
            THEN pm_json_extract_jsonb(n.imports, '$') ELSE '[]'::jsonb END AS imports,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.depends_on, '$')) = 'array'
            THEN pm_json_extract_jsonb(n.depends_on, '$') ELSE '[]'::jsonb END AS deps,
       n.status = 'DECOMPOSED' AS decomposed,
       (CASE WHEN n.status = 'VERIFIED' THEN n.verified_body ELSE n.glue_proof END) IS NOT NULL AS has_body,
       ARRAY(SELECT c.node_id FROM (
           SELECT child.node_id, child.seq FROM nodes child
           WHERE child.task_id = n.task_id AND child.parent_node_id = n.node_id AND child.status <> 'PRUNED'
           UNION
           SELECT child.node_id, child.seq FROM node_edges e
           JOIN nodes child ON e.child_id = child.node_id AND e.task_id = child.task_id
           WHERE e.task_id = n.task_id AND e.parent_id = n.node_id AND child.status <> 'PRUNED'
       ) c ORDER BY c.seq) AS children
FROM nodes n
WHERE n.task_id = $1 AND n.status <> 'PRUNED'
ORDER BY n.seq ASC
"#;

const STREAM_NODES_BATCH_SQL: &str = r#"
SELECT n.node_id, n.seq, n.parent_node_id IS NULL AS root, n.statement,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.imports, '$')) = 'array'
            THEN pm_json_extract_jsonb(n.imports, '$') ELSE '[]'::jsonb END AS imports,
       CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.depends_on, '$')) = 'array'
            THEN pm_json_extract_jsonb(n.depends_on, '$') ELSE '[]'::jsonb END AS deps,
       n.status = 'DECOMPOSED' AS decomposed,
       CASE WHEN n.status = 'VERIFIED' THEN n.verified_body ELSE n.glue_proof END AS body,
       CASE WHEN n.status = 'VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END AS helpers,
       ARRAY(SELECT c.node_id FROM (
           SELECT child.node_id, child.seq FROM nodes child
           WHERE child.task_id = n.task_id AND child.parent_node_id = n.node_id AND child.status <> 'PRUNED'
           UNION
           SELECT child.node_id, child.seq FROM node_edges e
           JOIN nodes child ON e.child_id = child.node_id AND e.task_id = child.task_id
           WHERE e.task_id = n.task_id AND e.parent_id = n.node_id AND child.status <> 'PRUNED'
       ) c ORDER BY c.seq) AS children
FROM nodes n
WHERE n.task_id = $1 AND n.status <> 'PRUNED' AND n.seq > $2
ORDER BY n.seq ASC
LIMIT $3
"#;

fn decode_header(
    row: &PgRow,
) -> Result<(MultiMergeExportHeader, String, String, String), DataError> {
    let header = MultiMergeExportHeader {
        format_version: MULTI_MERGE_EXPORT_FORMAT_VERSION,
        task_id: row.try_get("task_id")?,
        merge_version: row.try_get("merge_version")?,
        module_name: row.try_get("module_name")?,
        frozen_statement: row.try_get("frozen_statement")?,
        imports: row.try_get::<Json<Vec<String>>, _>("imports")?.0,
        allowed_imports: row.try_get::<Json<Vec<String>>, _>("allowed_imports")?.0,
        shared_prelude: row.try_get("shared_prelude")?,
    };
    let status: String = row.try_get("status")?;
    let merge_mode: String = row.try_get("merge_mode")?;
    let backend: String = row.try_get("backend")?;
    Ok((header, status, merge_mode, backend))
}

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

    pub async fn list_pending_multi_merge_tasks(
        &self,
    ) -> Result<Vec<MultiMergePendingTask>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(LIST_PENDING_MULTI_MERGE)
            .try_map(|r: PgRow| {
                Ok(MultiMergePendingTask {
                    task_id: r.try_get("task_id")?,
                    module_name: r.try_get("module_name")?,
                    merge_version: r.try_get("merge_version")?,
                    status: r.try_get("status")?,
                    node_count: r.try_get("node_count")?,
                    estimated_bytes: r.try_get("estimated_bytes")?,
                })
            })
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn load_multi_merge_topology(
        &self,
        task_id: &str,
    ) -> Result<Option<MultiMergeTopologySnapshot>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let Some(row) = sqlx::query(HEADER_SQL)
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };
        let (header, status, merge_mode, backend) = decode_header(&row)?;
        if backend != "lean" {
            tx.commit().await?;
            return Err(DataError::InvalidInput(format!(
                "task {task_id} uses non-lean backend {backend:?}"
            )));
        }
        let nodes = sqlx::query(TOPOLOGY_SQL)
            .bind(task_id)
            .try_map(|n: PgRow| {
                Ok(MultiMergeTopologyNode {
                    id: n.try_get("node_id")?,
                    seq: n.try_get("seq")?,
                    root: n.try_get("root")?,
                    statement: n.try_get("statement")?,
                    imports: n.try_get::<Json<Vec<String>>, _>("imports")?.0,
                    deps: n.try_get::<Json<Vec<String>>, _>("deps")?.0,
                    children: n.try_get("children")?,
                    decomposed: n.try_get("decomposed")?,
                    has_body: n.try_get("has_body")?,
                })
            })
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(MultiMergeTopologySnapshot {
            header,
            status,
            merge_mode,
            nodes,
        }))
    }

    /// Streams header followed by all non-PRUNED nodes ordered by `seq` from a
    /// single `REPEATABLE READ READ ONLY` snapshot in bounded memory.
    pub async fn stream_multi_merge_export(
        &self,
        task_id: &str,
        expected_merge_version: Option<i32>,
    ) -> Result<mpsc::Receiver<Result<MultiMergeExportFrame, DataError>>, DataError> {
        let pool = self.pool.clone();
        let task_id_owned = task_id.to_owned();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), DataError>>();
        let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);

        tokio::spawn(async move {
            let mut tx = match pool.begin_read_only().await {
                Ok(tx) => tx,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            let row = match sqlx::query(HEADER_SQL)
                .bind(&task_id_owned)
                .fetch_optional(&mut *tx)
                .await
            {
                Ok(Some(row)) => row,
                Ok(None) => {
                    let _ = tx.commit().await;
                    let _ = ready_tx.send(Err(DataError::NotFound(format!(
                        "task {task_id_owned} not found"
                    ))));
                    return;
                }
                Err(err) => {
                    let _ = tx.commit().await;
                    let _ = ready_tx.send(Err(DataError::from(err)));
                    return;
                }
            };
            let (header, _status, _merge_mode, backend) = match decode_header(&row) {
                Ok(decoded) => decoded,
                Err(err) => {
                    let _ = tx.commit().await;
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            if backend != "lean" {
                let _ = tx.commit().await;
                let _ = ready_tx.send(Err(DataError::InvalidInput(format!(
                    "task {task_id_owned} uses non-lean backend {backend:?}"
                ))));
                return;
            }
            if let Some(expected) = expected_merge_version {
                if header.merge_version != expected {
                    let _ = tx.commit().await;
                    let _ = ready_tx.send(Err(DataError::Conflict(format!(
                        "task {task_id_owned} merge_version {} does not match expected {expected}",
                        header.merge_version
                    ))));
                    return;
                }
            }
            if ready_tx.send(Ok(())).is_err() {
                let _ = tx.commit().await;
                return;
            }
            if sender
                .send(Ok(MultiMergeExportFrame::Header(header)))
                .await
                .is_err()
            {
                let _ = tx.commit().await;
                return;
            }
            let mut last_seq: i64 = 0;
            loop {
                let batch = sqlx::query(STREAM_NODES_BATCH_SQL)
                    .bind(&task_id_owned)
                    .bind(last_seq)
                    .bind(STREAM_BATCH_SIZE)
                    .try_map(|n: PgRow| {
                        Ok(MultiMergeExportNode {
                            id: n.try_get("node_id")?,
                            seq: n.try_get("seq")?,
                            root: n.try_get("root")?,
                            statement: n.try_get("statement")?,
                            imports: n.try_get::<Json<Vec<String>>, _>("imports")?.0,
                            deps: n.try_get::<Json<Vec<String>>, _>("deps")?.0,
                            children: n.try_get("children")?,
                            body: n.try_get("body")?,
                            helpers: n.try_get("helpers")?,
                            decomposed: n.try_get("decomposed")?,
                        })
                    })
                    .fetch_all(&mut *tx)
                    .await;
                match batch {
                    Ok(nodes) if nodes.is_empty() => break,
                    Ok(nodes) => {
                        for node in nodes {
                            last_seq = node.seq;
                            if sender
                                .send(Ok(MultiMergeExportFrame::Node(node)))
                                .await
                                .is_err()
                            {
                                let _ = tx.commit().await;
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = sender.send(Err(DataError::from(err))).await;
                        break;
                    }
                }
            }
            let _ = tx.commit().await;
        });

        ready_rx
            .await
            .map_err(|_| DataError::Query("multi-merge export task terminated early".into()))??;
        Ok(receiver)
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

/// Repository boundary for `/internal/multi-merge/*` endpoints in `pm-service`.
#[async_trait::async_trait]
pub trait MultiMergeRepository: Send + Sync {
    async fn list_pending_multi_merge_tasks(&self)
        -> Result<Vec<MultiMergePendingTask>, DataError>;
    async fn load_multi_merge_topology(
        &self,
        task_id: &str,
    ) -> Result<Option<MultiMergeTopologySnapshot>, DataError>;
    async fn stream_multi_merge_export(
        &self,
        task_id: &str,
        expected_merge_version: Option<i32>,
    ) -> Result<mpsc::Receiver<Result<MultiMergeExportFrame, DataError>>, DataError>;
    #[allow(clippy::too_many_arguments)]
    async fn finish_multi_file_merge(
        &self,
        task_id: &str,
        merge_version: i32,
        root_node_id: &str,
        frozen_statement: &str,
        module_name: &str,
        outcome: Result<(&str, &str, &str, u64), &str>,
    ) -> Result<bool, DataError>;
}

#[async_trait::async_trait]
impl MultiMergeRepository for PgRepositories {
    async fn list_pending_multi_merge_tasks(
        &self,
    ) -> Result<Vec<MultiMergePendingTask>, DataError> {
        PgRepositories::list_pending_multi_merge_tasks(self).await
    }

    async fn load_multi_merge_topology(
        &self,
        task_id: &str,
    ) -> Result<Option<MultiMergeTopologySnapshot>, DataError> {
        PgRepositories::load_multi_merge_topology(self, task_id).await
    }

    async fn stream_multi_merge_export(
        &self,
        task_id: &str,
        expected_merge_version: Option<i32>,
    ) -> Result<mpsc::Receiver<Result<MultiMergeExportFrame, DataError>>, DataError> {
        PgRepositories::stream_multi_merge_export(self, task_id, expected_merge_version).await
    }

    async fn finish_multi_file_merge(
        &self,
        task_id: &str,
        merge_version: i32,
        root_node_id: &str,
        frozen_statement: &str,
        module_name: &str,
        outcome: Result<(&str, &str, &str, u64), &str>,
    ) -> Result<bool, DataError> {
        PgRepositories::finish_multi_file_merge(
            self,
            task_id,
            merge_version,
            root_node_id,
            frozen_statement,
            module_name,
            outcome,
        )
        .await
    }
}
