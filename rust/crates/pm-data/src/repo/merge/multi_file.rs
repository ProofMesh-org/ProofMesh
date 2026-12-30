//! Streaming PostgreSQL access for automatic multi-file Lean 4 Lake merges.
//!
//! All bulk node reads use keyset-batched `REPEATABLE READ READ ONLY` queries
//! (4 rows per batch) piped over a bounded `tokio::sync::mpsc` channel so
//! gigabyte-scale tasks (such as 1.2 GB `L-erdos-p411`) stream through `pm-host`
//! in O(1) memory without risking OOM on small web servers.

use super::{DataError, PgRepositories};
use pm_domain::{
    MultiMergeExportFrame, MultiMergeExportHeader, MultiMergePendingTask, MultiMergeTopologyNode,
};
use sqlx::{postgres::PgRow, types::Json, Row};
use tokio::sync::mpsc;

mod stream;
mod topology;
mod writes;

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
