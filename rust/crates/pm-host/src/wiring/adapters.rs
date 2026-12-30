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
        Ok(body)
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
pub struct HostSettingsService<S> {
    settings: Arc<AdminSettingsService<S>>,
    repo: S,
    quota: live_cache::TtlCache<pm_domain::ActiveLeaseQuota>,
    scores: live_cache::TtlCache<Arc<std::collections::HashMap<String, u64>>>,
}

impl<S> HostSettingsService<S> {
    pub fn new(settings: Arc<AdminSettingsService<S>>, repo: S) -> Self {
        Self {
            settings,
            repo,
            quota: live_cache::TtlCache::with_swr_window(Duration::from_secs(3), Duration::ZERO),
            scores: live_cache::TtlCache::with_swr_window(
                Duration::from_secs(15),
                Duration::from_secs(15),
            ),
        }
    }
}

#[async_trait]
impl<S: RuntimeSettingsRepository + ClusterRepository + Clone + Send + Sync + 'static>
    pm_service::account::MemberLeaseLimit for HostSettingsService<S>
{
    async fn limit(&self, member: &str) -> Result<i64, DomainError> {
        let settings = self.settings.clone();
        let (quota, _) = self
            .quota
            .get_or_load(async move { settings.lease_quota().await })
            .await?;
        if !quota.requires_score() {
            return Ok(quota.lease_limit(0));
        }
        let repo = self.repo.clone();
        let (scores, _) = self
            .scores
            .get_or_load(async move {
                pm_service::live::member_score_cents(&repo, now_seconds())
                    .await
                    .map(Arc::new)
            })
            .await?;
        let cents = scores
            .get(pm_domain::canonical_member(member))
            .copied()
            .unwrap_or_default();
        Ok(quota.lease_limit(cents))
    }
}

#[async_trait]
impl<S> SettingsControlService for HostSettingsService<S>
where
    S: RuntimeSettingsRepository + Send + Sync + 'static,
{
    async fn planner_can_create_tasks(&self) -> Result<bool, DomainError> {
        Ok(self.settings.planner_permission().await?.value)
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
        let saved = self.settings.set(name, expected, value).await?;
        if matches!(saved, AdminSetting::LeaseQuota(_)) {
            self.quota.invalidate();
        }
        Ok(saved)
    }
}
