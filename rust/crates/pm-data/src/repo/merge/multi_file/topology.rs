use super::{decode_header, DataError, MultiMergeTopologySnapshot, PgRepositories, HEADER_SQL};
use pm_domain::{MultiMergePendingTask, MultiMergeTopologyNode};
use sqlx::{postgres::PgRow, types::Json, Row};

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

impl PgRepositories {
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
}
