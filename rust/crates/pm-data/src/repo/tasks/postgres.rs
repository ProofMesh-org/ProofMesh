use super::*;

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
        crate::repo::planner::replanning::proposals::list_replan_proposals_detail(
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
