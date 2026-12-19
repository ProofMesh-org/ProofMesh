use super::*;

/// Composition adapter exposing `VerifierService` + `AuthService` + `HostTelemetry`
/// across both [`VerifierControlService`] and [`MetricsService`] router boundaries.
pub struct HostVerifierService<A, V> {
    auth: Arc<AuthService<A>>,
    verifier: Arc<VerifierService<V>>,
    telemetry: Arc<HostTelemetry>,
    queue_wakeup: Option<broadcast::Sender<()>>,
}

impl<A, V> HostVerifierService<A, V> {
    pub fn new(
        auth: Arc<AuthService<A>>,
        verifier: Arc<VerifierService<V>>,
        telemetry: Arc<HostTelemetry>,
        queue_wakeup: Option<broadcast::Sender<()>>,
    ) -> Self {
        Self {
            auth,
            verifier,
            telemetry,
            queue_wakeup,
        }
    }
}

#[async_trait]
impl<A, V> MetricsService for HostVerifierService<A, V>
where
    A: Send + Sync + 'static,
    V: MetricsRepository + VerifierWorkerRepository + Send + Sync + 'static,
{
    async fn render_metrics(&self, now: f64) -> Result<String, DomainError> {
        let runtime = self.telemetry.snapshot();
        self.verifier
            .render_prometheus_metrics(Some(&runtime), now)
            .await
    }
}

#[async_trait]
impl<A, V> VerifierControlService for HostVerifierService<A, V>
where
    A: AuthRepository + Send + Sync + 'static,
    V: VerifierQueueRepository + VerifierWorkerRepository + LeaseReclaimer + Send + Sync + 'static,
{
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.auth.authenticate_strict(credentials, now).await
    }

    async fn record_heartbeat(
        &self,
        caller: &WorkerCaller,
        input: &WorkerHeartbeatInput,
        now: f64,
    ) -> Result<WorkerHeartbeatResponse, DomainError> {
        self.verifier.record_heartbeat(caller, input, now).await
    }

    async fn claim_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimJobInput,
        now: f64,
    ) -> Result<Option<ClaimedVerificationJob>, DomainError> {
        self.verifier
            .claim_verification_job(caller, input, now)
            .await
    }

    async fn heartbeat_verification_job(
        &self,
        caller: &WorkerCaller,
        job_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError> {
        self.verifier
            .heartbeat_verification_job(
                caller,
                job_id,
                worker_id,
                lease_epoch,
                lease_ttl_seconds,
                now,
            )
            .await
    }

    async fn complete_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &CompleteJobInput,
        now: f64,
    ) -> Result<ClassifiedOutcome, DomainError> {
        self.verifier
            .complete_verification_job(caller, input, now)
            .await
    }

    async fn claim_module_build_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimBuildInput,
        now: f64,
    ) -> Result<Option<ClaimedModuleBuildJob>, DomainError> {
        self.verifier
            .claim_module_build_job(caller, input, now)
            .await
    }

    async fn heartbeat_module_build_job(
        &self,
        caller: &WorkerCaller,
        build_key: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError> {
        self.verifier
            .heartbeat_module_build_job(
                caller,
                build_key,
                worker_id,
                lease_epoch,
                lease_ttl_seconds,
                now,
            )
            .await
    }

    async fn complete_module_build_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DomainError> {
        self.verifier.complete_module_build_job(caller, req).await
    }

    async fn claim_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimCertificateInput,
        now: f64,
    ) -> Result<Option<ClaimedCertificateJob>, DomainError> {
        self.verifier
            .claim_certificate_job(caller, input, now)
            .await
    }

    async fn heartbeat_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &HeartbeatCertificateInput,
        now: f64,
    ) -> Result<f64, DomainError> {
        self.verifier
            .heartbeat_certificate_job(caller, input, now)
            .await
    }

    async fn complete_certificate_job(
        &self,
        caller: &WorkerCaller,
        req: CompleteCertificateJobRequest,
    ) -> Result<(), DomainError> {
        self.verifier.complete_certificate_job(caller, req).await
    }

    async fn set_worker_cooldown(
        &self,
        caller: &WorkerCaller,
        input: &SetWorkerCooldownInput,
        now: f64,
    ) -> Result<WorkerHealthEventRecord, DomainError> {
        self.verifier.set_worker_cooldown(caller, input, now).await
    }

    async fn list_health_events(
        &self,
        caller: &WorkerCaller,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DomainError> {
        self.verifier
            .list_health_events(caller, after_id, limit)
            .await
    }

    fn subscribe_queue_events(&self) -> Option<broadcast::Receiver<()>> {
        self.queue_wakeup.as_ref().map(broadcast::Sender::subscribe)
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
    ) -> Result<McpAuthOutcome, DomainError> {
        let bearer = match credentials {
            Credentials::Bearer(secret) => Some(secret),
            Credentials::Anonymous => None,
        };
        if let Some(secret) = bearer {
            if self.auth.is_research_delegation(secret) {
                return Ok(McpAuthOutcome::FallbackResearchDelegation);
            }
        }
        let ctx = self.auth.authenticate_mcp(credentials, now).await?;
        Ok(McpAuthOutcome::Session(
            self.build_session(ctx, bearer).await?,
        ))
    }

    async fn authenticate_verification_job(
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

    async fn annotate_handoffs(&self, session: &McpSession, rows: &mut [Value]) {
        self.mcp.annotate_handoffs(session, rows).await;
    }

    async fn dispatch_mcp(&self, session: &McpSession, message: &Value, now: f64) -> McpOutcome {
        self.mcp.dispatch(session, message, now).await
    }

    async fn toolkit_search(
        &self,
        params: &Value,
    ) -> Result<pm_service::mcp::ToolkitSearchOutcome, DomainError> {
        self.mcp.toolkit_catalog_search(params).await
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
}

/// Composition adapter exposing `AdminSettingsService` across the router's
/// [`SettingsControlService`] boundary (#416 B admin settings surface).
pub struct HostSettingsService<S> {
    settings: Arc<AdminSettingsService<S>>,
}

impl<S> HostSettingsService<S> {
    pub fn new(settings: Arc<AdminSettingsService<S>>) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl<S> SettingsControlService for HostSettingsService<S>
where
    S: RuntimeSettingsRepository + Send + Sync + 'static,
{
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
