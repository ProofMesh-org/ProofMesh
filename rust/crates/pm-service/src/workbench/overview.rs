use super::*;

impl<R: TaskRepository> WorkbenchService<R> {
    pub async fn task_switcher(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<Value>, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        let rows = self
            .repo
            .task_switcher(now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(rows
            .into_iter()
            .map(|(task_id, module_name)| json!({ "task_id": task_id, "module_name": module_name }))
            .collect())
    }

    pub async fn node_detail(
        &self,
        auth: &AuthContext,
        task_id: &str,
        node_id: &str,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        let detail = self
            .repo
            .node_detail(task_id, node_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
        Ok(json!(detail))
    }

    pub async fn get_task_overview(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        self.get_task_overview_with_options(auth, now, task_id, true)
            .await
    }

    pub async fn get_task_overview_with_options(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        include_proofs: bool,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        let t = self
            .repo
            .get_task(task_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(task_id.into()))?;
        let include_failure_history = tree::can_read_history(auth);
        let raw_nodes = self
            .repo
            .list_workbench_nodes(task_id, now, include_failure_history)
            .await
            .map_err(DataError::into_domain)?;
        let paused_count = raw_nodes
            .iter()
            .filter(|(n, _)| {
                n.dispatch_paused && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN")
            })
            .count();
        let pruned_nodes_count = raw_nodes
            .iter()
            .filter(|(n, _)| n.status == "PRUNED")
            .count();
        let nodes: Vec<_> = raw_nodes
            .iter()
            .filter(|(n, _)| include_proofs || n.status != "PRUNED")
            .map(|(n, history)| {
                let mut node = tree::node_fields(auth, n, *history);
                node["has_active_shared_children"] = json!(n.has_active_shared_children);
                node["imports"] = json!(n.imports);
                node["depends_on"] = json!(n.depends_on);
                node
            })
            .collect();
        let catalogue_paused = !t.dispatch_enabled && t.pause_reason.is_some();
        let mut view = json!({
            "task_id":t.task_id,"module_name":t.module_name,"status":t.status,"backend":t.backend,
            "owner_planner":t.owner_planner,"co_planners":t.co_planners,"priority":t.priority,"tags":t.tags,
            "catalogue_paused":catalogue_paused,"dispatch_enabled":t.dispatch_enabled,"frozen_statement":t.frozen_statement,
            "shared_prelude":t.shared_prelude,"imports":t.imports,"nodes":nodes,"paused_count":paused_count,
            "pruned_nodes_count":pruned_nodes_count,
            "server_time":now,
        });
        if auth.planner() || auth.roles.contains("prover") {
            let pending = self
                .repo
                .list_pending_replan_proposals(task_id)
                .await
                .map_err(DataError::into_domain)?;
            view["pending_proposals"] = json!(pending);
        }
        view["merge_mode"] = json!(t.merge_mode);
        if auth.planner() {
            if include_proofs {
                view["merged_source"] = json!(t.merged_source);
                view["merged_manifest"] = t
                    .merged_manifest_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
            }
            view["merge_error"] = json!(t.merge_error);
        }
        Ok(view)
    }
}
