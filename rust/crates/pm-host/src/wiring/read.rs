mod live;
mod tasks;

use super::*;

#[async_trait]
impl<R, S> ReadService for RegistryService<R, S>
where
    R: Clone + AuthRepository + TaskRepository + ClusterRepository + Send + Sync + 'static,
    S: SystemRepository + Send + Sync + 'static,
{
    fn redact_value(&self, value: &mut Value) {
        self.registry.live.redact_value(value);
    }

    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.registry.live.runtime()
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.registry.auth.authorize(credentials, route, now).await
    }

    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        let mut payload = self.registry.live.health_for(auth).await?;
        let planner_can_create_tasks = if auth.planner() {
            if auth.is_host_admin() {
                Some(true)
            } else if let Some(settings) = &self.settings {
                let items = settings.list_settings().await?;
                Some(
                    items
                        .get("planner_can_create_tasks")
                        .map(|s| s.value)
                        .unwrap_or(true),
                )
            } else {
                Some(true)
            }
        } else {
            None
        };
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "l1_sandbox".to_string(),
                Value::String(self.health_extras.l1_sandbox.clone()),
            );
            object.insert(
                "unsafe_host_l1".to_string(),
                Value::Bool(self.health_extras.unsafe_host_l1),
            );
            object.insert(
                "metacognition".to_string(),
                Value::Bool(self.health_extras.metacognition),
            );
            if let Some(allowed) = planner_can_create_tasks {
                object.insert("planner_can_create_tasks".to_string(), Value::Bool(allowed));
            }
        }
        Ok(payload)
    }

    fn model_tiers(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry.live.model_tiers_for(auth, model_id)
    }

    async fn leaderboard(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        self.cached_leaderboard(now, online_window_seconds).await
    }

    async fn cluster_verifiers(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<LiveResponse, DomainError> {
        self.registry
            .live
            .cluster_verifiers(auth, now)
            .await
            .map(LiveResponse::from)
    }

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
        sections: pm_service::live::LiveSections,
    ) -> Result<LiveResponse, DomainError> {
        self.cached_cluster_live(
            auth,
            now,
            public,
            host_started_at,
            online_window_seconds,
            sections,
        )
        .await
    }

    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry
            .live
            .notice_page(auth, now, true, after_id, unread)
            .await
    }

    async fn agent_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry
            .live
            .notice_page(auth, now, false, after_id, unread)
            .await
    }

    async fn worker_broadcasts(
        &self,
        recipient: Option<&str>,
        now: f64,
    ) -> Result<Option<Value>, DomainError> {
        Ok(Some(
            self.registry
                .live
                .prover_broadcasts(recipient.unwrap_or_default(), now)
                .await?,
        ))
    }

    async fn task_switcher(&self, auth: &AuthContext, now: f64) -> Result<Vec<Value>, DomainError> {
        self.registry.workbench.task_switcher(auth, now).await
    }

    async fn task_catalog(
        &self,
        auth: &AuthContext,
        now: f64,
        query: pm_domain::CatalogQuery,
    ) -> Result<Value, DomainError> {
        // The legacy singleflight key does not partition by page or directory filters.
        self.registry.workbench.task_catalog(auth, now, query).await
    }

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.coalesced_list_tasks(auth, now, query).await
    }

    async fn task_tree(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        query: &pm_domain::TaskTreeQuery,
    ) -> Result<Value, DomainError> {
        self.registry
            .workbench
            .task_tree(auth, now, task_id, query)
            .await
    }

    async fn node_detail(
        &self,
        auth: &AuthContext,
        task_id: &str,
        node_id: &str,
    ) -> Result<Value, DomainError> {
        self.registry
            .workbench
            .node_detail(auth, task_id, node_id)
            .await
    }

    async fn task_overview(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        self.registry
            .workbench
            .get_task_overview(auth, now, task_id)
            .await
    }

    async fn task_overview_with_options(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        include_proofs: bool,
    ) -> Result<Value, DomainError> {
        self.registry
            .workbench
            .get_task_overview_with_options(auth, now, task_id, include_proofs)
            .await
    }

    async fn task_notes(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        self.registry
            .workbench
            .task_notes(auth, now, task_id, query)
            .await
    }

    async fn dispatch_queue(
        &self,
        auth: &AuthContext,
        now: f64,
        query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        self.coalesced_dispatch_queue(auth, now, query).await
    }
}

pub(super) fn emit_live_cache_checkpoint(
    started: std::time::Instant,
    hit: bool,
    ttl_secs: f64,
    mode: &'static str,
) {
    if tracing::enabled!(
        target: pm_domain::checkpoint::CHECKPOINT_TARGET,
        tracing::Level::INFO
    ) {
        let ev = pm_domain::checkpoint::CheckpointEvent::new("host", "pg_sre", "cache.live.lookup")
            .outcome(pm_domain::checkpoint::CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .detail_kv("hit", serde_json::json!(hit))
            .detail_kv("ttl_secs", serde_json::json!(ttl_secs))
            .detail_kv("mode", serde_json::json!(mode));
        tracing::info!(
            target: pm_domain::checkpoint::CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
}
