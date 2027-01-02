use super::*;

/// Composition adapter exposing `MetricsExportService` + `HostTelemetry` across
/// the [`MetricsService`] router boundary.
pub struct HostMetricsService {
    metrics: MetricsExportService,
    telemetry: Arc<HostTelemetry>,
}

impl HostMetricsService {
    pub fn new(metrics: MetricsExportService, telemetry: Arc<HostTelemetry>) -> Self {
        Self { metrics, telemetry }
    }
}

#[async_trait]
impl MetricsService for HostMetricsService {
    async fn render_metrics(&self, _now: f64) -> Result<String, DomainError> {
        let runtime = self.telemetry.snapshot();
        let mut body = self.metrics.render_prometheus_metrics(Some(&runtime));
        self.telemetry.lean_imports.append_metrics(&mut body);
        if let Some(points_outbox) = &self.telemetry.points_outbox {
            points_outbox.append_metrics(&mut body);
        }
        Ok(body)
    }
}

/// Composition adapter exposing `AuthService` + `McpService` across the router's
/// [`McpControlService`] boundary.
pub struct HostMcpService<A, N, S> {
    auth: Arc<AuthService<A>>,
    mcp: Arc<McpService<N>>,
    settings: Arc<AdminSettingsService<S>>,
    points: Option<Arc<pm_service::points::PointsRuntime>>,
}

impl<A, N, S: RuntimeSettingsRepository> HostMcpService<A, N, S> {
    pub fn new(
        auth: Arc<AuthService<A>>,
        mcp: Arc<McpService<N>>,
        settings: Arc<AdminSettingsService<S>>,
    ) -> Self {
        Self {
            auth,
            mcp,
            settings,
            points: None,
        }
    }

    pub fn with_points(mut self, points: Arc<pm_service::points::PointsRuntime>) -> Self {
        self.points = Some(points);
        self
    }

    async fn build_session(
        &self,
        auth: AuthContext,
        bearer: Option<&str>,
    ) -> Result<McpSession, DomainError> {
        let mut session = McpSession::from_auth(auth);
        session.points = self.points.clone();
        if session.discovery_role() == "planner" && session.auth.member_id.is_some() {
            session.planner_can_create_tasks = self.settings.planner_permission().await?.value;
        }
        if session.is_instance() {
            if let Some(secret) = bearer {
                session.instance_session = Some(sha256_bearer(secret));
            }
        }
        Ok(session)
    }
}

#[async_trait]
impl<A, N, S> McpControlService for HostMcpService<A, N, S>
where
    S: RuntimeSettingsRepository + 'static,
    A: AuthRepository + Send + Sync + 'static,
    N: NodeWriteRepository + McpProverRepository + Send + Sync + 'static,
{
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<McpSession, DomainError> {
        let bearer = match credentials {
            Credentials::Bearer(secret) => Some(secret),
            Credentials::Anonymous => None,
        };
        let ctx = self.auth.authenticate_mcp(credentials, now).await?;
        self.build_session(ctx, bearer).await
    }

    async fn authenticate_verification_job(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<McpSession, DomainError> {
        self.authenticate_mcp(credentials, now).await
    }

    async fn dispatch_mcp(&self, session: &McpSession, message: &Value, now: f64) -> McpOutcome {
        self.mcp.dispatch(session, message, now).await
    }

    async fn enqueue_verification_job(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.mcp
            .enqueue_verification_job_http(session, args, now)
            .await
    }

    async fn get_verification_job(
        &self,
        session: &McpSession,
        job_id: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.mcp
            .get_verification_job_http(session, job_id, now)
            .await
    }
}

/// Composition adapter exposing `AuthService` + `PlannerWriteService` across the
/// router's [`PlannerControlService`] boundary.
pub struct HostPlannerService<A, P> {
    auth: Arc<AuthService<A>>,
    planner: Arc<PlannerWriteService<P>>,
    backend: String,
}

impl<A, P> HostPlannerService<A, P> {
    pub fn new(
        auth: Arc<AuthService<A>>,
        planner: Arc<PlannerWriteService<P>>,
        backend: impl Into<String>,
    ) -> Self {
        Self {
            auth,
            planner,
            backend: backend.into(),
        }
    }
}

#[async_trait]
impl<A, P> PlannerControlService for HostPlannerService<A, P>
where
    A: AuthRepository + Send + Sync + 'static,
    P: PlannerWriteRepository + RuntimeSettingsRepository + TaskRepository + Send + Sync + 'static,
{
    fn default_backend(&self) -> &str {
        &self.backend
    }

    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.auth.authenticate_strict(credentials, now).await
    }

    async fn task_credits(&self, task_id: &str) -> Result<Value, DomainError> {
        self.planner.task_credits(task_id).await
    }

    async fn create_task(
        &self,
        actor: &PlannerActor,
        input: CreateTaskInput,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.planner.create_task(actor, input).await
    }

    async fn create_authenticated_task(
        &self,
        auth: &AuthContext,
        input: CreateTaskInput,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.planner.create_authenticated_task(auth, input).await
    }

    async fn update_task_policy(
        &self,
        actor: &PlannerActor,
        input: UpdateTaskPolicyInput,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.planner.update_task_policy(actor, input).await
    }

    async fn verify_node_in_task(&self, task_id: &str, node_id: &str) -> Result<(), DomainError> {
        self.planner.verify_node_in_task(task_id, node_id).await
    }

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        self.planner
            .set_node_guidance(actor, node_id, guidance, expected)
            .await
    }

    async fn set_node_routing(
        &self,
        actor: &PlannerActor,
        input: SetNodeRoutingInput,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        self.planner.set_node_routing(actor, input).await
    }

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        self.planner
            .force_release_node(actor, node_id, reason, expected_lease_epoch, now)
            .await
    }

    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        self.planner.review_count_counterexample(actor, req).await
    }

    async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        self.planner.list_replan_proposals(task_id, status).await
    }

    async fn approve_replan_proposal(
        &self,
        actor: &PlannerActor,
        task_id: &str,
        proposal_id: &str,
        review_note: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.planner
            .approve_replan_proposal(actor, Some(task_id), proposal_id, review_note, now)
            .await
    }

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        task_id: &str,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        self.planner
            .reject_replan_proposal_for_task(actor, Some(task_id), input, now)
            .await
    }
}

/// Composition adapter exposing `AdminSettingsService` across the router's
/// [`SettingsControlService`] boundary (#416 B admin settings surface).
pub(super) struct HostSettingsService {
    settings: Arc<AdminSettingsService<PgRepositories>>,
    catalog: Arc<CatalogWriter>,
}

pub(super) struct CatalogWriter {
    admin_live_cache: Arc<AdminLiveCache>,
    repo: PgRepositories,
    registry: Arc<ServiceRegistry<PgRepositories, PgSystemRepository>>,
    public_live_cache: Arc<[SnapshotCache; 5]>,
    live_coalescer: Arc<InFlightLiveCoalescer>,
    member_overrides: Arc<MemberOverrideIndex>,
    leaderboard_cache: Arc<LeaderboardCache>,
    dispatch_coalescer: Arc<InFlightCoalescer<DispatchCoalesceKey, Value>>,
    writes: tokio::sync::Mutex<()>,
}

impl CatalogWriter {
    pub(super) fn new(
        repo: PgRepositories,
        read: &RegistryService<PgRepositories, PgSystemRepository>,
        admin_live_cache: Arc<AdminLiveCache>,
    ) -> Self {
        Self {
            admin_live_cache,
            repo,
            registry: read.registry.clone(),
            public_live_cache: read.public_live_cache.clone(),
            live_coalescer: read.live_coalescer.clone(),
            member_overrides: read.member_overrides.clone(),
            leaderboard_cache: read.leaderboard_cache.clone(),
            dispatch_coalescer: read.dispatch_coalescer.clone(),
            writes: Default::default(),
        }
    }

    pub(super) async fn reload(&self, path: PathBuf) -> Result<Arc<TierSnapshot>, DomainError> {
        let _guard = self.writes.lock().await;
        let _slot = catalog_slot_guard()?;
        let file =
            tokio::task::spawn_blocking(move || tier_file::load(&path, &TierConfig::default()))
                .await
                .map_err(|_| DomainError::Internal("tier file reader failed".into()))?
                .map_err(DomainError::BadRequest)?;
        let data = self
            .repo
            .reload_model_rules(&file.tier_overrides, &file.member_tier_overrides)
            .await
            .map_err(pm_data::DataError::into_domain)?;
        Ok(self.publish(data))
    }

    fn publish(&self, data: pm_data::TierSnapshot) -> Arc<TierSnapshot> {
        let members = data.member_tier_overrides.keys().cloned().collect();
        let next = TierSnapshot::prepare(TierConfig::new(data));
        self.member_overrides.record(next.digest.clone(), members);
        let snapshot = self.registry.tier_resolver.publish(next);
        for cache in self.public_live_cache.iter() {
            cache.invalidate();
        }
        self.live_coalescer.invalidate();
        self.admin_live_cache.invalidate();
        self.leaderboard_cache.invalidate();
        self.dispatch_coalescer.invalidate();
        snapshot
    }
}

fn admin_row(row: &pm_data::ModelTierRow) -> Value {
    serde_json::json!({"model_id":row.model_id, "tier":row.tier, "aliases":row.aliases, "version":row.version})
}

impl HostSettingsService {
    pub(super) fn new(
        settings: Arc<AdminSettingsService<PgRepositories>>,
        catalog: Arc<CatalogWriter>,
    ) -> Self {
        Self { settings, catalog }
    }

    async fn change(
        &self,
        actor: &str,
        id: String,
        version: String,
        update: Option<pm_data::ModelTierRow>,
    ) -> Result<Value, DomainError> {
        let validate_catalog_name = |name: &str| {
            if self
                .catalog
                .registry
                .live
                .contains_configured_credential(name)
            {
                return Err("invalid model name".to_string());
            }
            pm_service::live::tiers::validate_catalog_name(name)
        };
        // Legacy override keys can be stricter to query than to import.
        // Deletion matches an existing canonical DB key without redirecting aliases.
        if let Some(row) = &update {
            validate_catalog_name(&id).map_err(DomainError::BadRequest)?;
            if !matches!(row.tier.as_str(), "S" | "A" | "B" | "C" | "U") {
                return Err(DomainError::BadRequest(
                    "tier must be S, A, B, C or U".into(),
                ));
            }
            let mut names = std::collections::HashSet::from([&id]);
            for alias in &row.aliases {
                validate_catalog_name(alias).map_err(DomainError::BadRequest)?;
                if !names.insert(alias) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate model name: {alias}"
                    )));
                }
            }
        }

        // Keep commit and publication together even if the HTTP request is cancelled.
        let writer = self.catalog.clone();
        let actor = actor.to_owned();
        tokio::spawn(async move {
            let _guard = writer.writes.lock().await;
            let _slot = catalog_slot_guard()?;
            let snapshot = match &update {
                Some(row) => writer.repo.put_model_tier(&actor, row).await,
                None => writer.repo.delete_model_tier(&actor, &id, &version).await,
            }
            .map_err(pm_data::DataError::into_domain)?;
            let saved = snapshot
                .models
                .iter()
                .find(|row| row.model_id == id)
                .map(admin_row);
            writer.publish(snapshot);
            match (update, saved) {
                (Some(_), Some(row)) => Ok(row),
                (None, None) => Ok(Value::Null),
                _ => Err(DomainError::Internal(
                    "model catalog refresh mismatch".into(),
                )),
            }
        })
        .await
        .map_err(|_| DomainError::Internal("model catalog update interrupted".into()))?
    }
}

#[async_trait]
impl SettingsControlService for HostSettingsService {
    fn admin_model_tiers(&self) -> Value {
        let snapshot = self.catalog.registry.live.tier_snapshot();
        serde_json::json!({"models":snapshot.models().iter().map(admin_row).collect::<Vec<_>>()})
    }

    async fn put_model_tier(
        &self,
        actor: &str,
        model_id: String,
        tier: String,
        aliases: Vec<String>,
        version: String,
    ) -> Result<Value, DomainError> {
        let row = pm_data::ModelTierRow {
            model_id: model_id.clone(),
            tier,
            aliases,
            source: "override".into(),
            version: version.clone(),
        };
        self.change(actor, model_id, version, Some(row)).await
    }

    async fn delete_model_tier(
        &self,
        actor: &str,
        model_id: String,
        version: String,
    ) -> Result<(), DomainError> {
        self.change(actor, model_id, version, None)
            .await
            .map(|_| ())
    }

    async fn planner_permission(&self) -> Result<AdminSetting, DomainError> {
        self.settings.planner_permission().await
    }

    async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting<Value>>, DomainError> {
        self.settings.list_settings().await
    }

    async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
    ) -> Result<AdminSetting<Value>, DomainError> {
        self.settings.set(name, expected, value).await
    }
}

// Keep the shared directory lock through database commit and local publication.
// receive.py takes the exclusive lock before booting standby, through rollback
// or retirement. Single-slot and development hosts have no slot configured.
fn catalog_slot_guard() -> Result<Option<std::fs::File>, DomainError> {
    #[cfg(target_os = "linux")]
    if let Some(slot) = std::env::var_os("PROOFMESH_HOST_SLOT") {
        return lock_catalog_slot(
            std::path::Path::new("/opt/proofmesh/production"),
            &slot.to_string_lossy(),
        )
        .map(Some);
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
fn lock_catalog_slot(base: &std::path::Path, slot: &str) -> Result<std::fs::File, DomainError> {
    use std::os::fd::AsRawFd;
    let paused = || {
        DomainError::ServiceUnavailable("model catalog writes paused during host cutover".into())
    };
    let dir = std::fs::File::open(base).map_err(|_| paused())?;
    // SAFETY: dir owns the descriptor for the entire call. Close releases flock.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0
        || !matches!(slot, "blue" | "green")
        || std::fs::read_to_string(base.join("host-slot"))
            .map_err(|_| paused())?
            .trim()
            != slot
    {
        return Err(paused());
    }
    Ok(dir)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn catalog_writes_drain_before_warmup_and_follow_active_slot() {
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let marker = base.join("host-slot");
    std::fs::write(&marker, "blue\n").unwrap();
    let writer = lock_catalog_slot(base, "blue").unwrap();
    let deploy = std::fs::File::open(base).unwrap();
    // SAFETY: deploy owns the descriptor until dropped.
    let freeze = || unsafe { libc::flock(deploy.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_ne!(freeze(), 0);
    drop(writer);
    assert_eq!(freeze(), 0);
    for slot in ["blue", "green"] {
        std::fs::write(&marker, slot).unwrap();
        for host in ["blue", "green"] {
            assert!(matches!(
                lock_catalog_slot(base, host),
                Err(DomainError::ServiceUnavailable(_))
            ));
        }
    }
    drop(deploy);
    assert!(lock_catalog_slot(base, "blue").is_err());
    assert!(lock_catalog_slot(base, "green").is_ok());
}
