use super::*;
use pm_data::TaskCatalogueRows;
use pm_domain::{CatalogQuery, CatalogSort};

fn scope(auth: &AuthContext, flags: TaskQuery) -> Result<TaskListFilter, DomainError> {
    auth.authorize(ReadRoute::Tasks)?;
    if flags.managed_only && !auth.planner() {
        return Err(DomainError::Forbidden("planner role required".into()));
    }
    Ok(TaskListFilter {
        managed_member: if flags.managed_only && !auth.roles.contains("admin") {
            auth.member_id.clone()
        } else {
            None
        },
    })
}

fn matches(entry: &TaskCatalogueEntry, query: &CatalogQuery) -> bool {
    let t = &entry.task;
    if (query.leased && t.leased_nodes == 0)
        || (query.attention
            && t.needs_replan_nodes == 0
            && t.paused_count == 0
            && t.dispatch_enabled)
    {
        return false;
    }
    let status = match query.status.as_deref() {
        Some("NEEDS_REPLAN") => t.needs_replan_nodes > 0,
        Some("PENDING_PROPOSALS") => t.pending_replan_proposals > 0,
        Some(status) => status == t.status,
        None => true,
    };
    if !status || query.q.is_empty() {
        return status;
    }
    // Match TaskDirectory's literal substring search, including computed tags.
    let mut fields = vec![
        t.task_id.as_str(),
        &t.module_name,
        t.owner_planner.as_deref().unwrap_or_default(),
    ];
    fields.extend(
        t.tags
            .iter()
            .chain(&entry.solvability_tags)
            .map(String::as_str),
    );
    fields.join(" ").to_lowercase().contains(&query.q)
}

impl<R: TaskRepository> WorkbenchService<R> {
    fn entries(
        &self,
        (tasks, nodes, failures): TaskCatalogueRows,
        ready_only: bool,
    ) -> impl Iterator<Item = TaskCatalogueEntry> + '_ {
        tasks.into_iter().filter_map(move |t| {
            let task_nodes = if t.open_nodes > 0 {
                nodes.get(&t.task_id).map(Vec::as_slice).unwrap_or(&[])
            } else {
                &[]
            };
            let history = failures.get(&t.task_id).map(Vec::as_slice).unwrap_or(&[]);
            let entry = summary(t, task_nodes, self.evidence.as_ref(), Some(history));
            (!ready_only || entry.solvability.ready_open_nodes > 0).then_some(entry)
        })
    }

    pub async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        let filter = scope(auth, query)?;
        let rows = self
            .repo
            .task_catalogue(now, &filter)
            .await
            .map_err(DataError::into_domain)?;
        Ok(self
            .entries(rows, query.ready_only)
            .map(|entry| json!(entry))
            .collect())
    }

    pub async fn task_catalog(
        &self,
        auth: &AuthContext,
        now: f64,
        query: CatalogQuery,
    ) -> Result<Value, DomainError> {
        let filter = scope(auth, query.flags)?;
        let offset = query.offset();
        let limit = i64::from(query.limit);
        // Web's default "recent" preserves the original catalogue's unique task_id order.
        let simple = !query.flags.ready_only
            && query.q.is_empty()
            && !query.attention
            && !query.leased
            && query.sort == CatalogSort::Recent
            && !matches!(
                query.status.as_deref(),
                Some("NEEDS_REPLAN" | "PENDING_PROPOSALS")
            );
        let (items, total) = if simple {
            let (rows, total) = self
                .repo
                .task_catalogue_page(now, &filter, query.status.as_deref(), offset, limit)
                .await
                .map_err(DataError::into_domain)?;
            (self.entries(rows, false).collect::<Vec<_>>(), total)
        } else {
            // Readiness and tags depend on live import evidence. Never page before evaluating them.
            let rows = self
                .repo
                .task_catalogue(now, &filter)
                .await
                .map_err(DataError::into_domain)?;
            let mut entries: Vec<_> = self
                .entries(rows, query.flags.ready_only)
                .filter(|entry| matches(entry, &query))
                .collect();
            match query.sort {
                CatalogSort::Recent => (),
                // Stable sort retains task_id as the final tie-breaker.
                CatalogSort::LeasedAsc => entries.sort_by_key(|e| e.task.leased_nodes),
                CatalogSort::LeasedDesc => {
                    entries.sort_by_key(|e| std::cmp::Reverse(e.task.leased_nodes))
                }
            }
            let total = entries.len() as i64;
            (
                entries
                    .into_iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .collect(),
                total,
            )
        };
        Ok(
            json!({"items": items, "page": query.page, "limit": query.limit,
            "total": total, "has_more": offset + limit < total}),
        )
    }
}
