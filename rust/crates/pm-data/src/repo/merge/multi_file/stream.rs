use super::{decode_header, DataError, PgRepositories, HEADER_SQL};
use pm_domain::{MultiMergeExportFrame, MultiMergeExportNode};
use sqlx::{postgres::PgRow, types::Json, Row};
use tokio::sync::mpsc;

const STREAM_BATCH_SIZE: i64 = 4;
const STREAM_CHANNEL_CAPACITY: usize = 8;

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

impl PgRepositories {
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
}
