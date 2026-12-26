use super::*;

#[async_trait]
impl<R, S> ReadService for RegistryService<R, S>
where
    R: Clone + AuthRepository + TaskRepository + ClusterRepository + Send + Sync + 'static,
    S: SystemRepository + Send + Sync + 'static,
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
        // Authorization MUST run before any cache or singleflight lookup so
        // unauthenticated, forbidden, or instance-scoped credentials fail
        // immediately without waiting on or reading another caller's flight.
        let route = if public {
            ReadRoute::PublicLive
        } else {
            ReadRoute::PrivateLive
        };
        if !auth.authenticated() && !self.registry.live.runtime()?.public_dashboard {
            return Err(DomainError::Unauthorized("bearer token required".into()));
        }
        auth.authorize(route)?;

        // Anonymous variants must never share a validator or a cached body.
        let index = live_sections_index(sections);
        let started = std::time::Instant::now();
        if !auth.authenticated() {
            let load = self.registry.live.cluster_live_sections(
                auth,
                now,
                public,
                host_started_at,
                online_window_seconds,
                sections,
            );
            let cache = &self.public_live_cache[index];
            let (snapshot, hit) = cache.get_or_load(load).await?;
            emit_live_cache_checkpoint(started, hit, cache.ttl.as_secs_f64(), "public_cache");
            return Ok(snapshot);
        }

        // Authenticated requests use zero-TTL in-flight singleflight coalescing
        // partitioned by sections, active tier digest, and privacy scope (#890).
        let public_effective = public || auth.verifier_only();
        let tier_snapshot = self.registry.live.tier_snapshot();
        let scope = if public_effective {
            PrivateScope::Public
        } else if auth.is_host_admin() {
            PrivateScope::Admin
        } else if let Some(member_id) = auth.member_id.as_deref() {
            if self
                .member_overrides
                .has_personal_override(&tier_snapshot, member_id)
            {
                PrivateScope::PersonalMember(member_id.to_owned())
            } else {
                PrivateScope::SharedMember
            }
        } else {
            PrivateScope::SharedMember
        };
        // For `SharedMember` flights, project with a member-less, non-admin
        // `AuthContext` (`prover`, never `planner` which is host-admin when
        // `member_id` is `None`) so a concurrent `reload_model_tiers` adding a
        // personal override for the flight leader mid-I/O can never leak that
        // override into coalesced followers.
        let shared_member_auth;
        let load_auth = if matches!(scope, PrivateScope::SharedMember) {
            shared_member_auth = AuthContext {
                member_id: None,
                roles: BTreeSet::from(["prover".to_string()]),
                primary_role: Some("prover".to_string()),
                ..Default::default()
            };
            &shared_member_auth
        } else {
            auth
        };
        let load = self.registry.live.cluster_live_sections(
            load_auth,
            now,
            public,
            host_started_at,
            online_window_seconds,
            sections,
        );
        let key = LiveCoalesceKey {
            sections_index: index as u8,
            tier_digest: tier_snapshot.digest.clone(),
            scope,
            online_window_bits: online_window_seconds.to_bits(),
            host_started_bits: host_started_at.map(f64::to_bits),
        };
        let (snapshot, hit) = self.live_coalescer.get_or_load(key, load).await?;
        emit_live_cache_checkpoint(started, hit, 0.0, "singleflight");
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
        let backend = self.registry.live.runtime()?.backend;
        self.registry
            .workbench
            .dispatch_queue(auth, now, query, &backend)
            .await
    }
}

fn emit_live_cache_checkpoint(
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
