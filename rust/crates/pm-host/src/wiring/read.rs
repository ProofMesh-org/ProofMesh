use super::*;

#[async_trait]
impl<R, S> ReadService for RegistryService<R, S>
where
    R: Clone
        + pm_data::AuthRepository
        + pm_data::TaskRepository
        + pm_data::ClusterRepository
        + Send
        + Sync
        + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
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
        self.registry
            .live
            .leaderboard(now, online_window_seconds)
            .await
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
        let load = self.registry.live.cluster_live_sections(
            auth,
            now,
            public,
            host_started_at,
            online_window_seconds,
            sections,
        );
        if !public || auth.authenticated() {
            return load.await.map(LiveResponse::from);
        }
        // Anonymous variants must never share a validator or a cached body.
        let index = match sections {
            pm_service::live::LiveSections::Online => 4,
            pm_service::live::LiveSections::Dashboard {
                tasks_summary,
                leaderboards,
            } => usize::from(tasks_summary) + 2 * usize::from(leaderboards),
        };
        let cache = &self.public_live_cache[index];
        let started = std::time::Instant::now();
        let (snapshot, hit) = cache.get_or_load(load).await?;
        if tracing::enabled!(
            target: pm_domain::checkpoint::CHECKPOINT_TARGET,
            tracing::Level::INFO
        ) {
            let ev =
                pm_domain::checkpoint::CheckpointEvent::new("host", "pg_sre", "cache.live.lookup")
                    .outcome(pm_domain::checkpoint::CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .detail_kv("hit", serde_json::json!(hit))
                    .detail_kv("ttl_secs", serde_json::json!(cache.ttl.as_secs_f64()));
            tracing::info!(
                target: pm_domain::checkpoint::CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        Ok(snapshot)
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

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.registry.workbench.list_tasks(auth, now, query).await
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
        let backend = self.registry.live.runtime()?.backend;
        self.registry
            .workbench
            .dispatch_queue(auth, now, query, &backend)
            .await
    }

    async fn patrol_queue(
        &self,
        auth: &AuthContext,
        query: &pm_service::patrol::PatrolQueueQuery,
    ) -> Result<Value, DomainError> {
        self.patrol_service()?.patrol_queue(auth, query).await
    }

    async fn patrol_digest(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        self.patrol_service()?.patrol_digest(auth).await
    }

    async fn patrol_review(
        &self,
        input: &pm_service::patrol::PatrolReviewInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.patrol_service()?.patrol_review(input, now).await
    }

    async fn patrol_run(&self, now: f64) -> Result<Value, DomainError> {
        self.patrol_service()?.patrol_run(now).await
    }

    async fn sync_health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        // The route handler already authorized ReadRoute::SyncHealth.
        self.sync_health_service()?
            .goldbach_sync_health(pm_router::now_seconds())
            .await
            .map_err(pm_data::DataError::into_domain)
    }

    async fn reflux_congestion(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        // The route handler already authorized ReadRoute::RefluxCongestion.
        self.reflux_congestion_service()?
            .reflux_congestion(pm_router::now_seconds())
            .await
            .map_err(pm_data::DataError::into_domain)
    }

    async fn task_breaker(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        // The route handler already authorized ReadRoute::TaskBreaker.
        self.task_breaker_service()?
            .task_breaker(pm_router::now_seconds())
            .await
            .map_err(pm_data::DataError::into_domain)
    }
}
