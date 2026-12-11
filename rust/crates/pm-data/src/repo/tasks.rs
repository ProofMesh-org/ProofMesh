use super::*;
use async_trait::async_trait;
use sqlx::Row;
use std::collections::BTreeMap;

#[async_trait]
pub trait TaskRepository: Send + Sync {
    async fn task_summaries(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError>;
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, DataError>;
    async fn task_failure_history(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError>;

    async fn list_task_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError>;
}

#[async_trait]
impl TaskRepository for PgRepositories {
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
            sqlx::query(NODES).bind(now).bind([task_id].as_slice()),
        )
        .await?;
        tx.commit().await?;
        Ok(value)
    }
}

pub(super) async fn summaries(
    db: &mut PgConnection,
    now: f64,
    filter: &TaskListFilter,
) -> Result<Vec<TaskSummaryRecord>, DataError> {
    let query = sqlx::query(SUMMARIES)
        .bind(now)
        .bind(&filter.managed_member);
    let rows = query.fetch_all(db).await.map_err(|e| match &e {
        sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("22P02" | "22023")) => {
            DataError::Decode(e.to_string())
        }
        _ => e.into(),
    })?;
    rows.iter().map(TaskSummaryRecord::decode).collect()
}

pub(super) async fn live_details(
    db: &mut PgConnection,
    now: f64,
    tasks: &[TaskSummaryRecord],
    private: bool,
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
        for node in
            list::<NodeSummaryRecord>(db, sqlx::query(NODES).bind(now).bind(open_tasks)).await?
        {
            nodes
                .entry(node.task_id.clone())
                .or_insert_with(Vec::new)
                .push(node);
        }
    }
    if private && !tasks.is_empty() {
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
    dispatch_enabled, frozen_statement, imports, merged_source, merge_error, merge_version,
    allowed_imports, trusted_module_versions, shared_prelude, overlay_pins
FROM tasks
WHERE task_id = $1";

// Match the open status visible to a reader after lease reclamation, without
// changing leases. Historical versions remain available to the history API only.
pub(super) const FAILURE_HISTORY: &str = "
SELECT n.task_id,n.node_id,c.failure_class,count(*) AS count,max(c.id) AS latest_id
FROM negative_cache c JOIN nodes n ON n.node_id=c.node_id AND n.version=c.version
WHERE n.task_id=ANY($1::text[]) AND (n.status='OPEN' OR (n.status='LEASED' AND n.lease_expires_at <= $2))
GROUP BY n.task_id,n.node_id,c.failure_class ORDER BY n.task_id, n.node_id COLLATE \"C\", c.failure_class COLLATE \"C\"";

const NODES: &str = "
SELECT task_id, node_id, parent_node_id, statement, imports, depends_on, version,
    CASE WHEN status = 'LEASED' AND lease_expires_at <= $1 THEN 'OPEN' ELSE status END AS status, dispatch_paused,
    difficulty, min_tier, preferred_tier, claimed_by, model_id, model_family, harness,
    lease_expires_at, lease_epoch, seq
FROM nodes
WHERE task_id = ANY($2::text[])
ORDER BY task_id, seq";

// A leaf has no active children through either the primary parent or a shared edge.
const SUMMARIES: &str = "
WITH active AS (
    SELECT task_id, node_id, parent_node_id, dispatch_paused,
        CASE WHEN status = 'LEASED' AND lease_expires_at <= $1 THEN 'OPEN' ELSE status END AS status
    FROM nodes WHERE status != 'PRUNED'
), parents AS (
    SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
    UNION
    SELECT edge.task_id, edge.parent_id FROM node_edges edge
    JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
)
SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners, t.priority, t.tags, t.dispatch_enabled,
    count(*) FILTER (WHERE n.status = 'OPEN' AND n.dispatch_paused = 0 AND t.status = 'ACTIVE' AND t.dispatch_enabled = 1
        AND NOT (t.tags::jsonb ? 'goldbach:catalogue-paused') AND p.parent_node_id IS NULL) AS open_nodes,
    count(*) FILTER (WHERE n.status = 'LEASED') AS leased_nodes,
    count(*) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL) AS verified_leaves,
    count(n.node_id) FILTER (WHERE p.parent_node_id IS NULL) AS total_leaves,
    count(*) FILTER (WHERE n.status = 'NEEDS_REPLAN') AS needs_replan_nodes,
    count(*) FILTER (WHERE n.dispatch_paused = 1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count,
    (SELECT count(*) FROM replan_proposals rp
        WHERE rp.task_id = t.task_id AND rp.status = 'PENDING') AS pending_replan_proposals,
    (SELECT max(activity_at) FROM (
        SELECT created_at AS activity_at FROM task_notes WHERE task_id = t.task_id
        UNION ALL SELECT last_activity_at FROM contribution_sessions WHERE task_id = t.task_id
        UNION ALL SELECT d.created_at FROM dispatch_events d JOIN nodes dn USING(node_id) WHERE dn.task_id = t.task_id
        UNION ALL SELECT created_at FROM replan_proposals WHERE task_id = t.task_id
        UNION ALL SELECT a.updated_at FROM submission_attempts a JOIN nodes an USING(node_id) WHERE an.task_id = t.task_id
    ) recent) AS recent_activity_at
FROM tasks t LEFT JOIN active n USING(task_id)
LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
WHERE $2::text IS NULL OR t.owner_planner = $2 OR EXISTS (
    SELECT 1 FROM jsonb_array_elements_text(t.co_planners::jsonb) AS planner WHERE planner = $2)
GROUP BY t.task_id ORDER BY t.task_id";
