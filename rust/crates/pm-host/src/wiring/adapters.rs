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
        Ok(self.metrics.render_prometheus_metrics(Some(&runtime)))
    }
}

/// Composition adapter exposing `AuthService` + `McpService` across the router's
/// [`McpControlService`] boundary.
pub struct HostMcpService<A, N, S> {
    auth: Arc<AuthService<A>>,
    mcp: Arc<McpService<N>>,
    settings: Arc<AdminSettingsService<S>>,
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
        }
    }

    async fn build_session(
        &self,
        auth: AuthContext,
        bearer: Option<&str>,
    ) -> Result<McpSession, DomainError> {
        let mut session = McpSession::from_auth(auth);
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
    gateway: Arc<dyn GoldbachGatewaySurface>,
    backend: String,
}

impl<A, P> HostPlannerService<A, P> {
    pub fn new(
        auth: Arc<AuthService<A>>,
        planner: Arc<PlannerWriteService<P>>,
        gateway: Arc<dyn GoldbachGatewaySurface>,
        backend: impl Into<String>,
    ) -> Self {
        Self {
            auth,
            planner,
            gateway,
            backend: backend.into(),
        }
    }
}

#[async_trait]
impl<A, P> PlannerControlService for HostPlannerService<A, P>
where
    A: AuthRepository + Send + Sync + 'static,
    P: PlannerWriteRepository + RuntimeSettingsRepository + Send + Sync + 'static,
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

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
        self.planner.goldbach_catalogue().await
    }

    async fn goldbach_plan(&self) -> Result<Value, DomainError> {
        self.gateway.goldbach_plan().await
    }

    async fn goldbach_gap(
        &self,
        gap: &str,
        submit_format: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.gateway.goldbach_gap(gap, submit_format).await
    }

    async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError> {
        self.gateway.goldbach_report(body).await
    }

    async fn goldbach_certificate(
        &self,
        task_id: &str,
        download: bool,
        viewer: &pm_domain::CertificateViewer,
    ) -> Result<Value, DomainError> {
        self.gateway
            .goldbach_certificate(task_id, download, viewer)
            .await
    }

    async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError> {
        self.gateway.goldbach_credits(task_id).await
    }

    async fn create_task(
        &self,
        actor: &PlannerActor,
        input: CreateTaskInput,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.planner.create_task(actor, input).await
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
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        self.planner
            .set_node_guidance(actor, node_id, guidance)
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
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        self.planner
            .force_release_node(actor, node_id, reason, now)
            .await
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

struct CatalogWriter {
    repo: PgRepositories,
    tiers: TierConfig,
    read: Arc<RegistryService<PgRepositories, PgSystemRepository>>,
    writes: tokio::sync::Mutex<()>,
}

fn admin_row(row: &pm_data::ModelTierRow) -> Value {
    serde_json::json!({"model_id":row.model_id, "tier":row.tier, "aliases":row.aliases})
}

impl HostSettingsService {
    pub(super) fn new(
        settings: Arc<AdminSettingsService<PgRepositories>>,
        repo: PgRepositories,
        tiers: TierConfig,
        read: Arc<RegistryService<PgRepositories, PgSystemRepository>>,
    ) -> Self {
        Self {
            settings,
            catalog: Arc::new(CatalogWriter {
                repo,
                tiers,
                read,
                writes: Default::default(),
            }),
        }
    }

    async fn change(
        &self,
        actor: &str,
        id: String,
        update: Option<pm_data::ModelTierRow>,
    ) -> Result<Value, DomainError> {
        let validate_catalog_name = |name: &str| {
            if self
                .catalog
                .read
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
            let snapshot = match &update {
                Some(row) => writer.repo.put_model_tier(&actor, row).await,
                None => writer.repo.delete_model_tier(&actor, &id).await,
            }
            .map_err(pm_data::DataError::into_domain)?;
            let saved = snapshot
                .models
                .iter()
                .find(|row| row.model_id == id)
                .map(admin_row);
            writer.tiers.publish(snapshot);
            for cache in &writer.read.public_live_cache {
                *cache.slot.lock().expect("live cache") = Arc::default();
            }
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
        let snapshot = self.catalog.tiers.snapshot();
        serde_json::json!({"models":snapshot.models.iter().map(admin_row).collect::<Vec<_>>()})
    }

    async fn put_model_tier(
        &self,
        actor: &str,
        model_id: String,
        tier: String,
        aliases: Vec<String>,
    ) -> Result<Value, DomainError> {
        let row = pm_data::ModelTierRow {
            model_id: model_id.clone(),
            tier,
            aliases,
            source: "override".into(),
        };
        self.change(actor, model_id, Some(row)).await
    }

    async fn delete_model_tier(&self, actor: &str, model_id: String) -> Result<(), DomainError> {
        self.change(actor, model_id, None).await.map(|_| ())
    }

    async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError> {
        self.settings.list_settings().await
    }

    async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
    ) -> Result<AdminSetting, DomainError> {
        self.settings.set(name, expected, value).await
    }
}
