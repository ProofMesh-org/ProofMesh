use super::*;
use async_trait::async_trait;
use sqlx::Row;
use std::collections::BTreeMap;

/// One credits aggregation row of `GET /api/tasks/<id>/credits` and MCP `get_task_credits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCreditRow {
    pub contributor: String,
    pub model_id: String,
    pub model_family: String,
    pub harness: String,
    pub harness_version: Option<String>,
    pub verified_leaves: i64,
    pub decompositions: i64,
}

impl DecodeRow for TaskCreditRow {
    fn decode(row: &sqlx::postgres::PgRow) -> Result<Self, DataError> {
        Ok(Self {
            contributor: row.try_get("contributor")?,
            model_id: row.try_get("model_id")?,
            model_family: row.try_get("model_family")?,
            harness: row.try_get("harness")?,
            harness_version: row.try_get("harness_version")?,
            verified_leaves: row.try_get("verified_leaves")?,
            decompositions: row.try_get("decompositions")?,
        })
    }
}

pub type TaskCatalogueRows = (
    Vec<TaskSummaryRecord>,
    BTreeMap<String, Vec<NodeSummaryRecord>>,
    BTreeMap<String, Vec<TaskFailureClassRecord>>,
);

#[async_trait]
pub trait TaskRepository: Send + Sync {
    async fn task_summaries(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError>;
    async fn task_switcher(&self, now: f64) -> Result<Vec<(String, String)>, DataError> {
        Ok(self
            .task_summaries(now, &TaskListFilter::default())
            .await?
            .into_iter()
            .map(|task| (task.task_id, task.module_name))
            .collect())
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, DataError>;
    async fn task_failure_history(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError>;

    async fn task_catalogue(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<TaskCatalogueRows, DataError>;

    /// For filters determined entirely by task columns. Keep the legacy task_id order.
    async fn task_catalogue_page(
        &self,
        now: f64,
        filter: &TaskListFilter,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(TaskCatalogueRows, i64), DataError> {
        let (mut tasks, nodes, failures) = self.task_catalogue(now, filter).await?;
        tasks.retain(|t| status.is_none_or(|s| t.status == s));
        let total = tasks.len() as i64;
        let page = tasks
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect();
        Ok(((page, nodes, failures), total))
    }

    async fn list_task_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError>;

    /// Compact selector rows. Only identity, version, status, pause and lease fields are used.
    async fn editor_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError> {
        let mut rows = self.list_task_nodes(task_id, now).await?;
        rows.retain(|n| n.status != "PRUNED");
        Ok(rows)
    }

    /// The second field is absent when current-version failures were not read.
    async fn list_workbench_nodes(
        &self,
        task_id: &str,
        now: f64,
        _include_failure_history: bool,
    ) -> Result<Vec<(NodeSummaryRecord, Option<bool>)>, DataError> {
        Ok(self
            .list_task_nodes(task_id, now)
            .await?
            .into_iter()
            .map(|node| (node, None))
            .collect())
    }

    async fn tree_overview(
        &self,
        _task_id: &str,
        _now: f64,
        _history: bool,
        _context: bool,
    ) -> Result<TreeOverview, DataError> {
        Err(DataError::Unavailable("task tree is not wired".into()))
    }

    async fn tree_page(
        &self,
        _task_id: &str,
        _now: f64,
        _history: bool,
        _query: &TreePageQuery,
        _cursor: Option<&TreeCursor>,
    ) -> Result<(Vec<TreeNode>, Option<TreeCursor>), DataError> {
        Err(DataError::Unavailable("task tree is not wired".into()))
    }

    async fn tree_path(
        &self,
        _task_id: &str,
        _now: f64,
        _history: bool,
        _node_id: &str,
        _limit: i64,
    ) -> Result<(Vec<TreeNode>, Option<String>), DataError> {
        Err(DataError::Unavailable("task tree is not wired".into()))
    }

    async fn node_detail(
        &self,
        task_id: &str,
        node_id: &str,
    ) -> Result<Option<NodeDetailRecord>, DataError>;

    /// Retired `task_notes()` listing, ascending by note id: the newest
    /// `limit` notes when `since_id` is None, otherwise the next `limit`
    /// after it. `kind` / `node_id` filters mirror the retired dynamic WHERE.
    async fn list_task_notes(
        &self,
        task_id: &str,
        limit: i64,
        since_id: Option<i64>,
        kind: Option<&str>,
        node_id: Option<&str>,
    ) -> Result<(Vec<pm_domain::TaskNote>, i64), DataError>;

    /// The task a node belongs to (retired `validate_note_scope`); None when
    /// the node id is unknown.
    async fn note_node_task(&self, node_id: &str) -> Result<Option<String>, DataError>;

    /// Pending replan proposals attached to a task for `GET /api/tasks/{task_id}` (`C-019`).
    async fn list_pending_replan_proposals(
        &self,
        task_id: &str,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DataError> {
        let _ = task_id;
        Ok(Vec::new())
    }

    /// True when the `tasks` table contains `task_id`.
    async fn task_exists(&self, task_id: &str) -> Result<bool, DataError> {
        Ok(self.get_task(task_id).await?.is_some())
    }

    /// Credits aggregation rows for one task (empty when uncredited).
    async fn task_credit_rows(&self, _task_id: &str) -> Result<Vec<TaskCreditRow>, DataError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl TaskRepository for PgRepositories {
    async fn task_switcher(&self, _now: f64) -> Result<Vec<(String, String)>, DataError> {
        // Same scope and ordering as the unfiltered catalogue, without node aggregates.
        Ok(
            sqlx::query_as("SELECT task_id, module_name FROM tasks ORDER BY task_id")
                .fetch_all(self.pool.pool())
                .await?,
        )
    }

    async fn task_summaries(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = summaries(&mut tx, now, filter).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn task_catalogue(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<TaskCatalogueRows, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let tasks = summaries(&mut tx, now, filter).await?;
        let (nodes, failures) = task_details(&mut tx, now, &tasks, TaskDetails::Catalogue).await?;
        tx.commit().await?;
        Ok((tasks, nodes, failures))
    }
    async fn task_catalogue_page(
        &self,
        now: f64,
        filter: &TaskListFilter,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(TaskCatalogueRows, i64), DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        // Count even on an empty/out-of-range page, in the same snapshot as all details.
        let total = sqlx::query_scalar(CATALOG_COUNT)
            .bind(&filter.managed_member)
            .bind(status)
            .fetch_one(&mut *tx)
            .await?;
        let tasks = run_summaries(
            &mut tx,
            sqlx::query(SUMMARIES)
                .bind(&filter.managed_member)
                .bind(status)
                .bind(now)
                .bind(limit)
                .bind(offset),
        )
        .await?;
        let (nodes, failures) = task_details(&mut tx, now, &tasks, TaskDetails::Catalogue).await?;
        tx.commit().await?;
        Ok(((tasks, nodes, failures), total))
    }
    async fn task_failure_history(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = list(
            &mut tx,
            sqlx::query(FAILURE_HISTORY)
                .bind([task_id].as_slice())
                .bind(now),
        )
        .await?;
        tx.commit().await?;
        Ok(rows)
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(TASK).bind(task_id)).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn list_task_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = list(
            &mut tx,
            sqlx::query(NODES)
                .bind(now)
                .bind([task_id].as_slice())
                .bind(true),
        )
        .await?;
        tx.commit().await?;
        Ok(value)
    }

    async fn list_workbench_nodes(
        &self,
        task_id: &str,
        now: f64,
        include_failure_history: bool,
    ) -> Result<Vec<(NodeSummaryRecord, Option<bool>)>, DataError> {
        // Read the flag in the same snapshot as the version. A bare EXISTS can
        // become a hash of the entire cache under a generic prepared plan.
        // Bound the lookup by (node_id, version) and stop at the first hit.
        let sql = format!(
            "SELECT n.*, CASE WHEN $4 THEN COALESCE((
                 SELECT TRUE FROM negative_cache c
                 WHERE c.node_id = n.node_id AND c.version = n.version LIMIT 1
             ), FALSE) END AS has_failure_history
             FROM ({NODES}) n ORDER BY n.task_id, n.seq"
        );
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(&sql)
            .bind(now)
            .bind([task_id].as_slice())
            .bind(true)
            .bind(include_failure_history)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok((
                    NodeSummaryRecord::decode(row)?,
                    row.try_get("has_failure_history")?,
                ))
            })
            .collect()
    }

    async fn tree_overview(
        &self,
        task_id: &str,
        now: f64,
        history: bool,
        context: bool,
    ) -> Result<TreeOverview, DataError> {
        task_tree::overview(self, task_id, now, history, context).await
    }

    async fn tree_page(
        &self,
        task_id: &str,
        now: f64,
        history: bool,
        query: &TreePageQuery,
        cursor: Option<&TreeCursor>,
    ) -> Result<(Vec<TreeNode>, Option<TreeCursor>), DataError> {
        task_tree::page(self, task_id, now, history, query, cursor).await
    }

    async fn tree_path(
        &self,
        task_id: &str,
        now: f64,
        history: bool,
        node_id: &str,
        limit: i64,
    ) -> Result<(Vec<TreeNode>, Option<String>), DataError> {
        task_tree::path(self, task_id, now, history, node_id, limit).await
    }

    async fn node_detail(
        &self,
        task_id: &str,
        node_id: &str,
    ) -> Result<Option<NodeDetailRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(
            "SELECT task_id, node_id, version, status, planner_guidance, pause_reason, pause_category, imports,
                CASE WHEN status <> 'PRUNED' THEN statement ELSE '' END AS statement,
                CASE WHEN status <> 'PRUNED' THEN depends_on ELSE '[]' END AS depends_on,
                CASE WHEN status = 'VERIFIED' THEN verified_body END AS verified_body,
                CASE WHEN status = 'VERIFIED' AND verified_body IS NOT NULL THEN verified_helpers END AS verified_helpers
             FROM nodes WHERE task_id = $1 AND node_id = $2"
        ).bind(task_id).bind(node_id)).await?;
        tx.commit().await?;
        Ok(value)
    }

    async fn list_task_notes(
        &self,
        task_id: &str,
        limit: i64,
        since_id: Option<i64>,
        kind: Option<&str>,
        node_id: Option<&str>,
    ) -> Result<(Vec<pm_domain::TaskNote>, i64), DataError> {
        // The retired query builds its WHERE dynamically; the fragments are
        // fixed strings and every value stays a bind parameter. Both modes
        // return ascending rows: the newest page is fetched DESC then
        // reversed, matching the retired helper.
        let mut sql = String::from(
            "SELECT note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at FROM task_notes WHERE task_id=$1",
        );
        let mut next = 2;
        if kind.is_some() {
            sql.push_str(&format!(" AND kind=${next}"));
            next += 1;
        }
        if node_id.is_some() {
            sql.push_str(&format!(" AND node_id=${next}"));
            next += 1;
        }
        if since_id.is_some() {
            sql.push_str(&format!(" AND note_id>${next}"));
            next += 1;
        }
        sql.push_str(&format!(
            " ORDER BY note_id {} LIMIT ${next}",
            if since_id.is_some() { "ASC" } else { "DESC" }
        ));
        let mut query = sqlx::query(&sql).bind(task_id);
        if let Some(kind) = kind {
            query = query.bind(kind);
        }
        if let Some(node_id) = node_id {
            query = query.bind(node_id);
        }
        if let Some(since_id) = since_id {
            query = query.bind(since_id);
        }
        let query = query.bind(limit);
        let mut tx = self.pool.begin_read_only().await?;
        let rows = query.fetch_all(&mut *tx).await?;
        // Keep the task-wide high-water mark in the same repeatable-read snapshot.
        let latest = sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(max(note_id), 0) FROM task_notes WHERE task_id=$1",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut notes: Vec<pm_domain::TaskNote> = rows
            .iter()
            .map(|row| {
                Ok(pm_domain::TaskNote {
                    note_id: row.try_get("note_id")?,
                    task_id: row.try_get("task_id")?,
                    node_id: row.try_get("node_id")?,
                    author_member: row.try_get("author_member")?,
                    author_role: row.try_get("author_role")?,
                    kind: row.try_get("kind")?,
                    authority: row.try_get("authority")?,
                    content: row.try_get("content")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect::<Result<_, DataError>>()?;
        if since_id.is_none() {
            notes.reverse();
        }
        Ok((notes, latest))
    }

    async fn note_node_task(&self, node_id: &str) -> Result<Option<String>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = sqlx::query_scalar::<_, String>("SELECT task_id FROM nodes WHERE node_id=$1")
            .bind(node_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(value)
    }

    async fn list_pending_replan_proposals(
        &self,
        task_id: &str,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DataError> {
        super::planner::replanning::proposals::list_replan_proposals_detail(
            self,
            task_id,
            Some("PENDING"),
        )
        .await
        .map_err(|e| match e {
            pm_domain::DomainError::BadRequest(m) => DataError::InvalidInput(m),
            pm_domain::DomainError::Forbidden(m) => DataError::Forbidden(m),
            pm_domain::DomainError::NotFound(m) => DataError::NotFound(m),
            pm_domain::DomainError::Conflict(m) => DataError::Conflict(m),
            pm_domain::DomainError::ServiceUnavailable(m) => DataError::Unavailable(m),
            other => DataError::Query(other.to_string()),
        })
    }

    async fn editor_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError> {
        // The selectors never consume proof text, imports, edges or failure history.
        // Preserve the same effective lease status and ordering as the full overview.
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            "SELECT node_id, version, dispatch_paused, claimed_by, lease_epoch, lease_expires_at,
                    CASE WHEN status = 'LEASED' AND lease_expires_at <= $2 THEN 'OPEN'
                         ELSE status END AS status
             FROM nodes WHERE task_id = $1 AND status != 'PRUNED' ORDER BY seq",
        )
        .bind(task_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(NodeSummaryRecord {
                    node_id: row.try_get("node_id")?,
                    status: row.try_get("status")?,
                    version: row.try_get("version")?,
                    dispatch_paused: row.try_get::<i32, _>("dispatch_paused")? != 0,
                    claimed_by: row.try_get("claimed_by")?,
                    lease_epoch: row.try_get("lease_epoch")?,
                    lease_expires_at: row.try_get("lease_expires_at")?,
                    ..Default::default()
                })
            })
            .collect()
    }

    async fn task_exists(&self, task_id: &str) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let exists = sqlx::query("SELECT 1 FROM tasks WHERE task_id=$1")
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
        tx.commit().await?;
        Ok(exists)
    }

    async fn task_credit_rows(&self, task_id: &str) -> Result<Vec<TaskCreditRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = list(&mut tx, sqlx::query(CREDIT_ROWS).bind(task_id)).await?;
        tx.commit().await?;
        Ok(value)
    }
}

const CREDIT_ROWS: &str = "
SELECT contributor, model_id, COALESCE(model_family, 'unknown') AS model_family,
       COALESCE(harness, 'unknown') AS harness, harness_version,
       COUNT(*) FILTER (WHERE status = 'VERIFIED') AS verified_leaves,
       COUNT(*) FILTER (WHERE status = 'DECOMPOSED') AS decompositions
FROM nodes
WHERE task_id = $1 AND status IN ('VERIFIED', 'DECOMPOSED') AND contributor IS NOT NULL
GROUP BY contributor, model_id, COALESCE(model_family, 'unknown'),
         COALESCE(harness, 'unknown'), harness_version
ORDER BY contributor, model_id, model_family, harness, harness_version";

pub(super) async fn summaries(
    db: &mut PgConnection,
    now: f64,
    filter: &TaskListFilter,
) -> Result<Vec<TaskSummaryRecord>, DataError> {
    run_summaries(
        db,
        sqlx::query(SUMMARIES)
            .bind(&filter.managed_member)
            .bind(None::<&str>)
            .bind(now)
            .bind(None::<i64>)
            .bind(0_i64),
    )
    .await
}

/// Fast summary query for `/api/cluster/live` which does not expose
/// `recent_activity_at` and therefore avoids scanning `task_notes`,
/// `contribution_sessions`, `dispatch_events`, and `external_verification_jobs`.
pub(super) async fn summaries_for_live(
    db: &mut PgConnection,
    now: f64,
) -> Result<Vec<TaskSummaryRecord>, DataError> {
    run_summaries(db, sqlx::query(SUMMARIES_LIVE).bind(now).bind(None::<&str>)).await
}

async fn run_summaries(
    db: &mut PgConnection,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<Vec<TaskSummaryRecord>, DataError> {
    let rows = query.fetch_all(db).await.map_err(|e| match &e {
        sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("22P02" | "22023")) => {
            // Corrupt task JSON (tags / co_planners) reaches workbench and the
            // native MCP list_tasks. Keep the PostgreSQL detail in the
            // internal log only; the wire-facing error is a fixed string
            // (#807 review).
            tracing::warn!(target: "proofmesh.data", error = %e, "task summary JSON conversion failed");
            DataError::Decode("decode failed".into())
        }
        _ => e.into(),
    })?;
    rows.iter().map(TaskSummaryRecord::decode).collect()
}

pub(super) enum TaskDetails {
    Catalogue,
    Live { private: bool },
}

pub(super) async fn task_details(
    db: &mut PgConnection,
    now: f64,
    tasks: &[TaskSummaryRecord],
    view: TaskDetails,
) -> Result<
    (
        BTreeMap<String, Vec<NodeSummaryRecord>>,
        BTreeMap<String, Vec<TaskFailureClassRecord>>,
    ),
    DataError,
> {
    let mut nodes = BTreeMap::new();
    let mut failures = BTreeMap::new();
    let open_tasks: Vec<_> = tasks
        .iter()
        .filter(|t| t.open_nodes > 0)
        .map(|t| t.task_id.as_str())
        .collect();
    if !open_tasks.is_empty() {
        for node in list::<NodeSummaryRecord>(
            db,
            sqlx::query(NODES).bind(now).bind(open_tasks).bind(false),
        )
        .await?
        {
            nodes
                .entry(node.task_id.clone())
                .or_insert_with(Vec::new)
                .push(node);
        }
    }
    if !matches!(view, TaskDetails::Live { private: false }) && !tasks.is_empty() {
        let task_ids: Vec<_> = tasks.iter().map(|t| t.task_id.as_str()).collect();
        for row in sqlx::query(FAILURE_HISTORY)
            .bind(task_ids)
            .bind(now)
            .fetch_all(db)
            .await?
        {
            failures
                .entry(row.try_get::<String, _>("task_id")?)
                .or_insert_with(Vec::new)
                .push(TaskFailureClassRecord::decode(&row)?);
        }
    }
    Ok((nodes, failures))
}

pub(super) const TASK: &str = "
SELECT task_id, module_name, status, backend, owner_planner, co_planners, priority, tags,
    dispatch_enabled, pause_reason, frozen_statement, imports, merged_source, merge_mode, single_file_recovery,
    merged_manifest_json, merge_error, merge_version, allowed_imports, trusted_module_versions,
    shared_prelude, overlay_pins
FROM tasks
WHERE task_id = $1";

// Match the open status visible to a reader after lease reclamation, without
// changing leases. Split OPEN (covered by nodes_open_by_task) and expired
// LEASED (covered by nodes_leased_by_id) so neither branch scans the wide heap.
pub(super) const FAILURE_HISTORY: &str = "
WITH open_or_expired AS (
    SELECT task_id, node_id, version
    FROM nodes
    WHERE task_id = ANY($1::text[]) AND status = 'OPEN'
    UNION ALL
    SELECT task_id, node_id, version
    FROM nodes
    WHERE task_id = ANY($1::text[]) AND status = 'LEASED' AND lease_expires_at <= $2
)
SELECT n.task_id, n.node_id, c.failure_class, count(*) AS count, max(c.id) AS latest_id
FROM open_or_expired n
JOIN negative_cache c ON c.node_id = n.node_id AND c.version = n.version
GROUP BY n.task_id, n.node_id, c.failure_class
ORDER BY n.task_id, n.node_id COLLATE \"C\", c.failure_class COLLATE \"C\"";

// Catalogue solvability uses imports and dependencies, never statement text.
// Keep the shared row shape without transferring large statements for the batch.
// Precompute shared_parents once (hitting nodes_active_summary) instead of a
// per-row correlated EXISTS subquery; stays valid inside FROM ({NODES}) n.
const NODES: &str = "
WITH shared_parents AS (
    SELECT DISTINCT e.task_id, e.parent_id
    FROM node_edges e
    JOIN nodes c ON c.task_id = e.task_id AND c.node_id = e.child_id
    WHERE e.task_id = ANY($2::text[]) AND c.status != 'PRUNED'
)
SELECT n.task_id, n.node_id, n.parent_node_id, CASE WHEN $3 THEN n.statement ELSE '' END AS statement,
    n.imports, n.depends_on, n.version,
    CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN' ELSE n.status END AS status, n.dispatch_paused,
    n.difficulty, n.min_tier, n.preferred_tier, n.claimed_by, n.model_id, n.model_family, n.harness,
    n.lease_expires_at, n.lease_epoch, n.seq,
    (sp.parent_id IS NOT NULL) AS has_active_shared_children
FROM nodes n
LEFT JOIN shared_parents sp ON sp.task_id = n.task_id AND sp.parent_id = n.node_id
WHERE n.task_id = ANY($2::text[])
ORDER BY n.task_id, n.seq";

// A leaf has no active children through either the primary parent or a shared edge.
// Isolate expired leases via nodes_leased_by_id so the active scan reads only
// nodes_active_summary (Index-Only Scan, preserving HOT updates on lease_expires_at).
// Latest activity across task_notes, contribution_sessions, and external_verification_jobs
// uses per-task LATERAL single-row Index-Only probes instead of full history scans.
// Use one visibility predicate for counts, legacy reads and paged reads.
macro_rules! catalog_scope {
    () => {
        "
    WHERE ($1::text IS NULL OR t.owner_planner IS NULL OR t.owner_planner = $1 OR EXISTS (
        SELECT 1 FROM jsonb_array_elements_text(
            CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.co_planners, '$')) = 'array'
                 THEN pm_json_extract_jsonb(t.co_planners, '$')
                 ELSE '[]'::jsonb END
        ) AS planner WHERE planner = $1))
    AND ($2::text IS NULL OR t.status = $2)"
    };
}

const CATALOG_COUNT: &str = concat!("SELECT count(*) FROM tasks t", catalog_scope!());

const SUMMARIES: &str = concat!("
WITH expired_leases AS MATERIALIZED (
    SELECT node_id
    FROM nodes
    WHERE status = 'LEASED' AND lease_expires_at <= $3
), matched_tasks AS MATERIALIZED (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason
    FROM tasks t
", catalog_scope!(), "
    ORDER BY t.task_id LIMIT $4 OFFSET $5
), active AS MATERIALIZED (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.dispatch_paused,
        CASE WHEN n.status = 'LEASED' AND e.node_id IS NOT NULL THEN 'OPEN' ELSE n.status END AS status
    FROM nodes n
    JOIN matched_tasks mt ON mt.task_id = n.task_id
    LEFT JOIN expired_leases e ON e.node_id = n.node_id
    WHERE n.status != 'PRUNED'
), parents AS (
    SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
    UNION
    SELECT edge.task_id, edge.parent_id FROM node_edges edge
    JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
), counts AS (
    SELECT n.task_id,
        count(*) FILTER (WHERE n.status = 'OPEN' AND n.dispatch_paused = 0 AND p.parent_node_id IS NULL) AS open_leaf_nodes,
        count(*) FILTER (WHERE n.status = 'LEASED') AS leased_nodes,
        count(*) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL) AS verified_leaves,
        count(n.node_id) FILTER (WHERE p.parent_node_id IS NULL) AS total_leaves,
        count(*) FILTER (WHERE n.status = 'NEEDS_REPLAN') AS needs_replan_nodes,
        count(*) FILTER (WHERE n.dispatch_paused = 1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count
    FROM active n
    LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
    GROUP BY n.task_id
), listed AS (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason,
        CASE WHEN t.status = 'ACTIVE' AND t.dispatch_enabled = 1 THEN coalesce(c.open_leaf_nodes, 0) ELSE 0 END AS open_nodes,
        coalesce(c.leased_nodes, 0) AS leased_nodes,
        coalesce(c.verified_leaves, 0) AS verified_leaves,
        coalesce(c.total_leaves, 0) AS total_leaves,
        coalesce(c.needs_replan_nodes, 0) AS needs_replan_nodes,
        coalesce(c.paused_count, 0) AS paused_count
    FROM matched_tasks t
    LEFT JOIN counts c USING(task_id)
), dispatches AS (
    SELECT n.task_id, max(d.created_at) AS latest
    FROM dispatch_events d
    JOIN nodes n USING(node_id)
    JOIN matched_tasks mt USING(task_id)
    GROUP BY n.task_id
), proposals AS (
    SELECT rp.task_id, max(rp.created_at) AS latest, count(*) FILTER (WHERE rp.status = 'PENDING') AS pending
    FROM replan_proposals rp
    JOIN matched_tasks mt USING(task_id)
    GROUP BY rp.task_id
)
SELECT listed.*, coalesce(proposals.pending, 0) AS pending_replan_proposals,
    greatest(notes.latest, sessions.latest, dispatches.latest, proposals.latest, jobs.latest) AS recent_activity_at
FROM listed
LEFT JOIN LATERAL (
    SELECT tn.created_at AS latest
    FROM task_notes tn
    WHERE tn.task_id = listed.task_id
    ORDER BY tn.created_at DESC
    LIMIT 1
) notes ON TRUE
LEFT JOIN LATERAL (
    SELECT cs.last_activity_at AS latest
    FROM contribution_sessions cs
    WHERE cs.task_id = listed.task_id
    ORDER BY cs.last_activity_at DESC
    LIMIT 1
) sessions ON TRUE
LEFT JOIN dispatches USING(task_id)
LEFT JOIN proposals USING(task_id)
LEFT JOIN LATERAL (
    SELECT j.updated_at AS latest
    FROM external_verification_jobs j
    WHERE j.task_id = listed.task_id
    ORDER BY j.updated_at DESC
    LIMIT 1
) jobs ON TRUE
ORDER BY listed.task_id");

const SUMMARIES_LIVE: &str = "
WITH expired_leases AS MATERIALIZED (
    SELECT node_id
    FROM nodes
    WHERE status = 'LEASED' AND lease_expires_at <= $1
), active AS MATERIALIZED (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.dispatch_paused,
        CASE WHEN n.status = 'LEASED' AND e.node_id IS NOT NULL THEN 'OPEN' ELSE n.status END AS status
    FROM nodes n
    LEFT JOIN expired_leases e ON e.node_id = n.node_id
    WHERE n.status != 'PRUNED'
), parents AS (
    SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
    UNION
    SELECT edge.task_id, edge.parent_id FROM node_edges edge
    JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
), counts AS (
    SELECT n.task_id,
        count(*) FILTER (WHERE n.status = 'OPEN' AND n.dispatch_paused = 0 AND p.parent_node_id IS NULL) AS open_leaf_nodes,
        count(*) FILTER (WHERE n.status = 'LEASED') AS leased_nodes,
        count(*) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL) AS verified_leaves,
        count(n.node_id) FILTER (WHERE p.parent_node_id IS NULL) AS total_leaves,
        count(*) FILTER (WHERE n.status = 'NEEDS_REPLAN') AS needs_replan_nodes,
        count(*) FILTER (WHERE n.dispatch_paused = 1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count
    FROM active n
    LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
    GROUP BY n.task_id
), listed AS (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason,
        CASE WHEN t.status = 'ACTIVE' AND t.dispatch_enabled = 1 THEN coalesce(c.open_leaf_nodes, 0) ELSE 0 END AS open_nodes,
        coalesce(c.leased_nodes, 0) AS leased_nodes,
        coalesce(c.verified_leaves, 0) AS verified_leaves,
        coalesce(c.total_leaves, 0) AS total_leaves,
        coalesce(c.needs_replan_nodes, 0) AS needs_replan_nodes,
        coalesce(c.paused_count, 0) AS paused_count
    FROM tasks t
    LEFT JOIN counts c USING(task_id)
    WHERE $2::text IS NULL OR t.owner_planner IS NULL OR t.owner_planner = $2
), proposals AS (
    SELECT rp.task_id, count(*) AS pending
    FROM replan_proposals rp
    WHERE rp.status = 'PENDING' AND rp.task_id IN (SELECT task_id FROM listed)
    GROUP BY rp.task_id
)
SELECT listed.*, coalesce(proposals.pending, 0) AS pending_replan_proposals,
    NULL::double precision AS recent_activity_at
FROM listed
LEFT JOIN proposals USING(task_id)
ORDER BY listed.task_id";
