//! Composition root: PostgreSQL pool -> `pm-data` -> `pm-service` -> `pm-router`.
//!
//! Only this module wires the layers together; `pm-router` never sees a
//! database or an HTTP client.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{
    queue_channel_for_schema, AccountAdminRepository, AuthRepository, ClusterRepository,
    LeaseReclaimer, McpProverRepository, MetricsRepository, NodeWriteRepository, PgOAuthRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository, PlannerWriteRepository,
    RuntimeSettingsRepository, SchemaMigrationRepository, VerifierQueueRepository,
    VerifierWorkerRepository,
};
use pm_domain::{
    AdminMemberTokenRecord, AdminSetting, ClaimBuildInput, ClaimCertificateInput, ClaimJobInput,
    ClaimedCertificateJob, ClaimedModuleBuildJob, ClaimedVerificationJob, ClassifiedOutcome,
    CompleteCertificateJobRequest, CompleteJobInput, CompleteModuleBuildJobRequest,
    CreateInviteInput, CreateTaskInput, CreatedInvite, DeviceActivateSpec, DevicePollOutcome,
    DeviceStartOutcome, DomainError, ForceReleaseNodeResult, GitHubAccountRead, GoldbachCatalogue,
    HealthPolicyConfig, HeartbeatCertificateInput, InviteRecord, IssuedDevice, MaintenanceState,
    MigrationCheckReport, MigrationDefinition, PlannerActor, ProverAttachResult,
    ProverConfigureCommand, ProverInstancesSnapshot, ProverPulseResult, PublishNoticeInput,
    RedeemInviteInput, RedeemedToken, RuntimeInfo, SetNodeGuidanceResult, SetNodeRoutingInput,
    SetNodeRoutingResult, SetWorkerCooldownInput, SiteNoticeRecord, TaskPolicyMetadata, TaskQuery,
    UpdateTaskPolicyInput, WorkerCaller, WorkerHealthEventRecord, WorkerHeartbeatInput,
    WorkerHeartbeatResponse,
};
use pm_router::{
    build_router, now_seconds, AccountControlService, AppState, DeviceFlowControlService,
    FallbackHandler, McpAuthOutcome, McpControlService, MetricsService, PlannerControlService,
    ReadService, RouterTelemetry, RuntimeFlags, SettingsControlService,
    UnwiredAccountControlService, UnwiredDeviceFlowService, VerifierControlService,
};
use pm_service::account::sha256_hex;
use pm_service::account::web::{GitHubWebApi, GitHubWebService, WebFlow};
use pm_service::auth::{sha256_bearer, AuthContext, AuthService, Credentials, ReadRoute};
use pm_service::goldbach::{GoldbachGatewayService, GoldbachGatewaySurface};
use pm_service::live::tiers::TierConfig;
use pm_service::live::LiveSnapshot;
use pm_service::mcp::catalog::{McpRoutingPolicy, DEFAULT_NATIVE_RUST_TOOLS};
use pm_service::mcp::{signatures::SignatureIndex, toolkit::ToolkitCatalog};
use pm_service::mcp::{McpConfig, McpOutcome, McpSession, RepositoryPlannerTools};
use pm_service::oauth::OAuthManager;
use pm_service::research_projects::ResearchProjectCatalog;
use pm_service::{
    AdminControlService, AdminSettingsService, GitHubDeviceFlowService, GitHubDeviceHttpClient,
    InviteTokenService, McpService, PlannerWriteService, ProverInstanceService,
    SchemaMigrationService, ServiceRegistry, VerifierService,
};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

#[cfg(unix)]
use crate::background::{spawn_goldbach_accepted_status_loop, spawn_goldbach_sync_scan_loop};
use crate::background::{
    spawn_goldbach_auto_import_loop, spawn_patrol_loop, spawn_queue_notifier_loop,
    spawn_reclaimer_loop, spawn_reflux_congestion_loop, spawn_task_breaker_loop, BackgroundTasks,
    HostTelemetry,
};
use crate::config::{runtime_info, token_config, HealthExtras, HostConfig};
use crate::fallback::{ProxyFallback, Upstream};
#[cfg(unix)]
use pm_host::host_sync::PublicReader;
use pm_host::proofmesh_report::spawn_proofmesh_report_loop;

/// Adapter from the composition root's `ServiceRegistry` to the router's
/// [`ReadService`] boundary.
pub struct RegistryService<R, S> {
    registry: Arc<ServiceRegistry<R, S>>,
    /// Short-lived cache for the anonymous public snapshot; the Python host
    /// serves the same snapshot for `public_live_cache_seconds`.
    public_live_cache: [SnapshotCache; 5],
    health_extras: HealthExtras,
}

/// One anonymous public view. Concurrent readers share a single in-progress load.
pub(crate) struct SnapshotCache {
    ttl: Duration,
    slot: std::sync::Mutex<Arc<tokio::sync::OnceCell<SnapshotLoad>>>,
}

struct SnapshotLoad {
    completed: std::time::Instant,
    value: Result<LiveSnapshot, DomainError>,
}

impl SnapshotCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            slot: Default::default(),
        }
    }

    /// The generation pointer is only held while picking the cell. An old
    /// reader cannot publish into a newer generation, even if it resumes late.
    /// A cancelled initializer leaves the cell available for another waiter.
    pub(crate) async fn get_or_load(
        &self,
        load: impl std::future::Future<Output = Result<LiveSnapshot, DomainError>>,
    ) -> Result<(LiveSnapshot, bool), DomainError> {
        if self.ttl.is_zero() {
            return load.await.map(|snapshot| (snapshot, false));
        }
        let cell = {
            let mut slot = self.slot.lock().expect("live cache");
            if slot.get().is_some_and(|cached| {
                cached.value.is_err() || cached.completed.elapsed() >= self.ttl
            }) {
                *slot = Arc::default();
            }
            Arc::clone(&slot)
        };
        let mut hit = true;
        let cached = cell
            .get_or_init(|| async {
                hit = false;
                let value = load.await;
                SnapshotLoad {
                    completed: std::time::Instant::now(),
                    value,
                }
            })
            .await;
        cached.value.clone().map(|snapshot| (snapshot, hit))
    }
}

impl<R, S> RegistryService<R, S> {
    pub fn new(
        registry: Arc<ServiceRegistry<R, S>>,
        public_live_cache_ttl: Duration,
        health_extras: HealthExtras,
    ) -> Self {
        Self {
            registry,
            public_live_cache: std::array::from_fn(|_| SnapshotCache::new(public_live_cache_ttl)),
            health_extras,
        }
    }

    /// #725 B-batch E1 (#826, #833) closeout ledger; fail-closed when unwired.
    fn research_closeout_service(
        &self,
    ) -> Result<&pm_service::research_closeout::ResearchCloseoutService, DomainError> {
        self.registry.research_closeout.as_ref().ok_or_else(|| {
            DomainError::ServiceUnavailable("research closeout service is not wired".into())
        })
    }

    /// #642 patrol slice; fail-closed when the host did not wire a patrol
    /// repository (mock registries without patrol candidates).
    fn patrol_service(&self) -> Result<&pm_service::patrol::PatrolService, DomainError> {
        self.registry
            .patrol
            .as_ref()
            .ok_or_else(|| DomainError::ServiceUnavailable("patrol service is not wired".into()))
    }

    /// #726 sync-health slice; fail-closed when the host did not wire a
    /// sync-health repository (mock registries without a Goldbach pool).
    fn sync_health_service(
        &self,
    ) -> Result<&dyn pm_data::GoldbachSyncHealthRepository, DomainError> {
        self.registry
            .sync_health
            .as_ref()
            .ok_or_else(|| {
                DomainError::ServiceUnavailable("goldbach sync health service is not wired".into())
            })
            .map(std::sync::Arc::as_ref)
    }

    /// #726 reflux congestion slice; fail-closed when the host did not wire a
    /// reflux repository (mock registries without a Goldbach pool).
    fn reflux_congestion_service(
        &self,
    ) -> Result<&dyn pm_data::RefluxCongestionRepository, DomainError> {
        self.registry
            .reflux_congestion
            .as_ref()
            .ok_or_else(|| {
                DomainError::ServiceUnavailable(
                    "goldbach reflux congestion service is not wired".into(),
                )
            })
            .map(std::sync::Arc::as_ref)
    }

    /// #726 task-breaker slice; fail-closed when the host did not wire a
    /// breaker repository (mock registries without a Goldbach pool).
    fn task_breaker_service(&self) -> Result<&dyn pm_data::TaskBreakerRepository, DomainError> {
        self.registry
            .task_breaker
            .as_ref()
            .ok_or_else(|| {
                DomainError::ServiceUnavailable("goldbach task breaker service is not wired".into())
            })
            .map(std::sync::Arc::as_ref)
    }
}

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

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
        sections: pm_service::live::LiveSections,
    ) -> Result<LiveSnapshot, DomainError> {
        let load = self.registry.live.cluster_live_sections(
            auth,
            now,
            public,
            host_started_at,
            online_window_seconds,
            sections,
        );
        if !public || auth.authenticated() {
            return load.await;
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

    async fn research_closeout_record_delivery(
        &self,
        auth: &AuthContext,
        input: &pm_domain::research_closeout::CloseoutDeliverySubmission,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.research_closeout_service()?
            .record_delivery(auth, input, now)
            .await
    }

    async fn research_closeout_list_deliveries(
        &self,
        auth: &AuthContext,
        query: &pm_domain::research_closeout::CloseoutDeliveryListQuery,
    ) -> Result<Value, DomainError> {
        self.research_closeout_service()?
            .list_deliveries(auth, query)
            .await
    }

    async fn research_closeout_delivery_blocker(
        &self,
        auth: &AuthContext,
        query: &pm_domain::research_closeout::CloseoutDeliveryBlockerQuery,
    ) -> Result<Value, DomainError> {
        self.research_closeout_service()?
            .delivery_blocker(auth, query)
            .await
    }

    async fn research_closeout_decide_delivery(
        &self,
        auth: &AuthContext,
        input: &pm_domain::research_closeout::CloseoutDeliveryDecision,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.research_closeout_service()?
            .decide_delivery(auth, input, now)
            .await
    }

    fn research_closeout_service(
        &self,
    ) -> Result<&pm_service::research_closeout::ResearchCloseoutService, DomainError> {
        RegistryService::research_closeout_service(self)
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

/// Fail-closed service used when the host is started without PostgreSQL.
pub struct UnwiredReadService;

pub(crate) fn unwired() -> DomainError {
    DomainError::ServiceUnavailable("PostgreSQL repository is not wired".into())
}

#[async_trait]
impl ReadService for UnwiredReadService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        Err(unwired())
    }

    async fn authorize(
        &self,
        _credentials: Credentials<'_>,
        _route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        Err(unwired())
    }

    async fn health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(unwired())
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        _model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
        _sections: pm_service::live::LiveSections,
    ) -> Result<LiveSnapshot, DomainError> {
        Err(unwired())
    }

    async fn leaderboard(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn agent_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Err(unwired())
    }

    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn task_notes(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn patrol_queue(
        &self,
        _auth: &AuthContext,
        _query: &pm_service::patrol::PatrolQueueQuery,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn patrol_digest(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn patrol_review(
        &self,
        _input: &pm_service::patrol::PatrolReviewInput,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn patrol_run(&self, _now: f64) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn sync_health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(unwired())
    }
}

/// Assembled HTTP router plus spawned background tasks for graceful shutdown.
pub struct HostRuntime {
    pub router: Router,
    pub background: BackgroundTasks,
}

/// Builds the PostgreSQL pool configuration from the environment overrides.
pub(crate) fn pool_config(config: &HostConfig, dsn: &str) -> PgPoolConfig {
    let mut pool = PgPoolConfig::new(dsn);
    if let Some(schema) = &config.pg_schema {
        pool = pool.with_schema(schema);
    }
    pool.max_connections = config.pg_max_connections;
    pool.statement_timeout = config.pg_statement_timeout;
    pool
}

/// Adapter wiring Phase 4 account/Prover/invite/admin services into `pm-router`.
pub struct RegistryAccountService<R, S> {
    provers: ProverInstanceService<R>,
    invites: InviteTokenService<R>,
    admin: AdminControlService<R>,
    reserved_members: Vec<String>,
    static_identities: Vec<(String, Vec<String>, String)>,
    registry: Arc<ServiceRegistry<R, S>>,
}

impl<R: Clone + AccountAdminRepository, S> RegistryAccountService<R, S> {
    pub fn new(
        repo: R,
        lease_limit: i64,
        reserved_members: Vec<String>,
        static_identities: Vec<(String, Vec<String>, String)>,
        registry: Arc<ServiceRegistry<R, S>>,
    ) -> Self {
        Self {
            provers: ProverInstanceService::new(repo.clone(), lease_limit),
            invites: InviteTokenService::new(repo.clone()),
            admin: AdminControlService::new(repo),
            reserved_members,
            static_identities,
            registry,
        }
    }
}

fn require_member_id(auth: &AuthContext) -> Result<&str, DomainError> {
    auth.member_id
        .as_deref()
        .ok_or_else(|| DomainError::Unauthorized("member identity required".into()))
}

fn require_admin_role(auth: &AuthContext) -> Result<(), DomainError> {
    if auth.is_host_admin() {
        Ok(())
    } else {
        Err(DomainError::Forbidden("admin role required".into()))
    }
}

// A stopped instance has already released its lease. Give the optional feed
// a short grace period without inheriting the pool or HTTP request timeout.
const STOP_BROADCAST_BUDGET: Duration = Duration::from_millis(100);

async fn attach_prover_broadcasts(
    mut pulse: ProverPulseResult,
    feed: impl Future<Output = Result<Value, DomainError>>,
) -> Result<ProverPulseResult, DomainError> {
    let feed = if pulse.stop {
        match tokio::time::timeout(STOP_BROADCAST_BUDGET, feed).await {
            Ok(feed) => feed,
            Err(_) => Err(DomainError::ServiceUnavailable(
                "prover broadcast time budget elapsed".into(),
            )),
        }
    } else {
        feed.await
    };
    let feed = match feed {
        Ok(feed) => feed,
        Err(error) if pulse.stop => {
            // The stop already committed and invalidated the instance credential.
            tracing::warn!(%error, agent_id = %pulse.agent_id, "prover broadcasts unavailable after stop");
            return Ok(pulse);
        }
        Err(error) => return Err(error),
    };
    if feed["notices"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
        || feed["schedule"]["generation"].as_i64().unwrap_or_default() != 0
    {
        pulse.broadcasts = Some(feed);
    }
    Ok(pulse)
}

#[cfg(test)]
#[tokio::test]
async fn stopped_prover_keeps_committed_result_if_broadcasts_fail_or_stall() {
    let pulse = ProverPulseResult {
        agent_id: "test-agent".into(),
        stop: true,
        enabled: true,
        node_id: None,
        broadcasts: None,
    };
    let error = DomainError::ServiceUnavailable("broadcast query timed out".into());
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Err(error.clone())))
            .await
            .unwrap(),
        pulse,
    );
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::pending())
            .await
            .unwrap(),
        pulse,
    );
    let feed = serde_json::json!({"notices": [], "schedule": {"generation": 1}});
    let stopped_pulse =
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Ok(feed.clone())))
            .await
            .unwrap();
    assert_eq!(stopped_pulse.broadcasts, Some(feed.clone()));

    let running_pulse = ProverPulseResult {
        stop: false,
        ..pulse
    };
    assert_eq!(
        attach_prover_broadcasts(
            running_pulse.clone(),
            std::future::ready(Err(error.clone()))
        )
        .await
        .unwrap_err(),
        error,
    );
    let running_pulse = attach_prover_broadcasts(running_pulse, async {
        tokio::time::sleep(STOP_BROADCAST_BUDGET * 2).await;
        Ok(feed.clone())
    })
    .await
    .unwrap();
    assert_eq!(running_pulse.broadcasts, Some(feed));
}

#[async_trait]
impl<R, S> AccountControlService for RegistryAccountService<R, S>
where
    R: Clone + AccountAdminRepository + AuthRepository + ClusterRepository + Send + Sync + 'static,
    S: Send + Sync + 'static,
{
    async fn join_github(
        &self,
        secret: &str,
        input: pm_domain::GitHubJoinInput,
        open: bool,
        now: f64,
    ) -> Result<pm_domain::GitHubMembership, DomainError> {
        self.invites
            .join_github(secret, input, open, &self.reserved_members, now)
            .await
    }

    async fn redeem_invite(
        &self,
        input: RedeemInviteInput,
        now: f64,
    ) -> Result<RedeemedToken, DomainError> {
        self.invites
            .redeem_invite(input, &self.reserved_members, now)
            .await
    }

    async fn prover_snapshot(
        &self,
        auth: &AuthContext,
        activity: bool,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let member = require_member_id(auth)?;
        self.provers.snapshot(member, activity, now).await
    }

    async fn prover_configure(
        &self,
        auth: &AuthContext,
        cmd: ProverConfigureCommand,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let member = require_member_id(auth)?;
        self.provers.configure(member, cmd, now).await
    }

    async fn prover_attach(
        &self,
        auth: &AuthContext,
        issuer_token: &str,
        slot: i32,
        now: f64,
    ) -> Result<ProverAttachResult, DomainError> {
        let member = require_member_id(auth)?;
        if issuer_token.is_empty() {
            return Err(DomainError::Unauthorized(
                "issuer credential required".into(),
            ));
        }
        let issuer_hash = sha256_hex(issuer_token);
        let issuer = if issuer_token.starts_with(pm_domain::GITHUB_DEVICE_TOKEN_PREFIX) {
            pm_domain::ProverIssuer::Device(&issuer_hash)
        } else {
            pm_domain::ProverIssuer::Other(&issuer_hash)
        };
        self.provers.attach(member, issuer, slot, now).await
    }

    async fn prover_revoke(
        &self,
        auth: &AuthContext,
        agent_id: &str,
        access_id: &str,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let member = require_member_id(auth)?;
        self.provers
            .revoke(member, agent_id, access_id, now)
            .await?;
        self.provers.snapshot(member, false, now).await
    }

    async fn prover_pulse(
        &self,
        session_token: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError> {
        let identity = self
            .registry
            .auth
            .resolve_identity(Credentials::Bearer(session_token), now)
            .await
            .map_err(|err| match err {
                DomainError::Unauthorized(_) => {
                    DomainError::Forbidden("invalid Prover session".into())
                }
                err => err,
            })?;
        if identity.instance_enabled.is_none() {
            return Err(DomainError::Forbidden(
                "Prover instance credential required".into(),
            ));
        }
        let session_hash = sha256_hex(session_token);
        let result = self.provers.pulse(&session_hash, disconnect, now).await?;
        let agent_id = result.agent_id.clone();
        let feed = self.registry.live.prover_broadcasts(&agent_id, now);
        attach_prover_broadcasts(result, feed).await
    }

    async fn list_invites(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<InviteRecord>, DomainError> {
        require_admin_role(auth)?;
        self.invites.list_invites(now).await
    }

    async fn create_invite(
        &self,
        auth: &AuthContext,
        input: CreateInviteInput,
        now: f64,
    ) -> Result<CreatedInvite, DomainError> {
        require_admin_role(auth)?;
        self.invites.create_invite(input, now).await
    }

    async fn revoke_invite(
        &self,
        auth: &AuthContext,
        invite_id: &str,
        now: f64,
    ) -> Result<InviteRecord, DomainError> {
        require_admin_role(auth)?;
        self.invites.revoke_invite(invite_id, now).await
    }

    async fn list_member_tokens(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError> {
        require_admin_role(auth)?;
        self.invites
            .list_member_tokens(&self.static_identities, now)
            .await
    }

    async fn revoke_member_token(
        &self,
        auth: &AuthContext,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        require_admin_role(auth)?;
        self.invites.revoke_member_token(token_id, now).await
    }

    async fn set_member_token_trusted(
        &self,
        auth: &AuthContext,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        require_admin_role(auth)?;
        self.invites
            .set_member_token_trusted(token_id, trusted, now)
            .await
    }

    async fn promote_github_verifier(
        &self,
        auth: &AuthContext,
        input: &pm_domain::PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DomainError> {
        require_admin_role(auth)?;
        let actor = auth.member_id.as_deref().unwrap_or("host");
        self.admin.promote_github_verifier(actor, input, now).await
    }

    async fn publish_notice(
        &self,
        auth: &AuthContext,
        input: PublishNoticeInput,
        now: f64,
    ) -> Result<SiteNoticeRecord, DomainError> {
        require_admin_role(auth)?;
        if [&input.request_key, &input.body]
            .into_iter()
            .map(String::as_str)
            .chain(input.task_id.as_deref())
            .any(|text| self.registry.live.contains_configured_credential(text))
        {
            return Err(DomainError::BadRequest(
                "submitted data contains a ProofMesh credential".into(),
            ));
        }
        self.admin.publish_notice(input, now).await
    }

    async fn revoke_notice(
        &self,
        auth: &AuthContext,
        notice_id: i64,
        now: f64,
    ) -> Result<i64, DomainError> {
        require_admin_role(auth)?;
        let publisher = auth.member_id.as_deref().unwrap_or("host");
        self.admin.revoke_notice(notice_id, publisher, now).await
    }

    async fn set_maintenance(
        &self,
        auth: &AuthContext,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DomainError> {
        require_admin_role(auth)?;
        self.admin.set_maintenance(enabled, now).await
    }
}

/// Verifies `schema_migrations` at startup against the embedded SQL bundle.
///
/// Fails fast if `schema_migrations` is unreadable, if the baseline row is missing, or if
/// any supplied expected migration checksum drifts from the recorded SHA-256 fingerprint.
pub async fn verify_startup_schema_migrations<R: SchemaMigrationRepository>(
    repo: R,
) -> Result<MigrationCheckReport, String> {
    let expected: Vec<_> = pm_data::load_schema_bundle()
        .map_err(|err| format!("invalid embedded migration bundle: {err}"))?
        .migrations
        .into_iter()
        .map(|m| MigrationDefinition {
            version: m.version,
            name: m.name,
            sql: m.sql,
        })
        .collect();
    let service = SchemaMigrationService::new(repo);
    let report = service
        .verify_startup_migrations(&expected, false)
        .await
        .map_err(|err| format!("schema_migrations startup verification failed: {err}"))?;
    if !report.baseline_recorded {
        return Err(
            "schema_migrations baseline (version 0) is missing; bootstrap the PostgreSQL schema via Python first"
                .into(),
        );
    }
    if !report.missing_versions.is_empty() {
        return Err(format!(
            "schema_migrations is missing required versions {:?}; run pm-host --migrate before starting pm-host",
            report.missing_versions
        ));
    }
    tracing::info!(
        highest_version = report.highest_version,
        recorded_count = report.recorded.len(),
        ahead_versions = ?report.ahead_versions,
        "verified PostgreSQL schema_migrations table"
    );
    Ok(report)
}

/// Device-flow boundary (#416 E) over the `pm-service` orchestration. The
/// wrapper exists because the trait lives in `pm-router` while the service
/// type lives in `pm-service` (orphan rule).
pub struct HostDeviceFlowService<R> {
    inner: GitHubDeviceFlowService<R>,
}

impl<R> HostDeviceFlowService<R> {
    pub fn new(inner: GitHubDeviceFlowService<R>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<R> DeviceFlowControlService for HostDeviceFlowService<R>
where
    R: Clone + AccountAdminRepository + AuthRepository + Send + Sync,
{
    async fn device_start(&self) -> Result<DeviceStartOutcome, DomainError> {
        self.inner.device_start().await
    }
    async fn device_poll(
        &self,
        device_code: &str,
        now: f64,
    ) -> Result<DevicePollOutcome, DomainError> {
        self.inner.device_poll(device_code, now).await
    }
    async fn device_activate(
        &self,
        bearer: &str,
        devices: Vec<DeviceActivateSpec>,
        now: f64,
    ) -> Result<BTreeMap<String, IssuedDevice>, DomainError> {
        self.inner.activate_devices(bearer, &devices, now).await
    }
    async fn manage_github(
        &self,
        actor: &str,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.inner.manage(actor, bearer, body, now).await
    }
    async fn github_account(
        &self,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        self.inner.account(bearer, body, now).await
    }
}

/// The `github-device` route group is enabled but no GitHub App credentials
/// are configured: mirrors the Python Host's 404
/// `{"error": "GitHub login is disabled"}` for every `/auth/github/*` route.
pub struct DisabledDeviceFlowService;

macro_rules! device_flow_disabled {
    () => {
        Err(DomainError::NotFound("GitHub login is disabled".into()))
    };
}

#[async_trait]
impl DeviceFlowControlService for DisabledDeviceFlowService {
    async fn manage_github(
        &self,
        _: &str,
        _: &str,
        _: Value,
        _: f64,
    ) -> Result<Value, DomainError> {
        device_flow_disabled!()
    }
    async fn device_start(&self) -> Result<DeviceStartOutcome, DomainError> {
        device_flow_disabled!()
    }
    async fn device_poll(
        &self,
        _device_code: &str,
        _now: f64,
    ) -> Result<DevicePollOutcome, DomainError> {
        device_flow_disabled!()
    }
    async fn device_activate(
        &self,
        _bearer: &str,
        _devices: Vec<DeviceActivateSpec>,
        _now: f64,
    ) -> Result<BTreeMap<String, IssuedDevice>, DomainError> {
        device_flow_disabled!()
    }
    async fn github_account(
        &self,
        _bearer: &str,
        _body: Value,
        _now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        device_flow_disabled!()
    }
}

struct WiredServices {
    web: Option<Arc<dyn WebFlow>>,
    read: Arc<dyn ReadService>,
    account: Arc<dyn AccountControlService>,
    device_flow: Arc<dyn DeviceFlowControlService>,
    metrics: Option<Arc<dyn MetricsService>>,
    verifier: Option<Arc<dyn VerifierControlService>>,
    mcp: Option<Arc<dyn McpControlService>>,
    planner: Option<Arc<dyn PlannerControlService>>,
    settings: Option<Arc<dyn SettingsControlService>>,
    background: BackgroundTasks,
    oauth: Arc<OAuthManager>,
}

pub(crate) fn load_mcp_config(config: &HostConfig) -> Result<McpConfig, String> {
    let mut mcp = McpConfig {
        default_lease_ttl_seconds: config.mcp_lease_ttl.as_secs_f64(),
        max_active_leases_per_member: Some(config.max_active_leases_per_member.unwrap_or(4)),
        forward_scoped_toolkit: config.fallback_upstream.is_some(),
        ..McpConfig::default()
    };
    if config.mcp_fallback_all {
        mcp.routing = McpRoutingPolicy::fallback_all();
        return Ok(mcp);
    }
    if let Some(path) = &config.signature_index {
        mcp.signature_index = Arc::new(SignatureIndex::from_path(path)?);
    }
    if let Some(path) = &config.toolkit_catalog {
        mcp.toolkit_catalog = Arc::new(ToolkitCatalog::from_path(path)?);
    }
    // Only advertise native decomposition when the PG repository dispatches
    // authoritative L1 checks. Mixed deployments can opt into the runner.
    let native_glue = config.runs_native_verification();
    let glue_tools = ["submit_skeleton", "submit_refinement"];
    let extra = if native_glue { &glue_tools[..] } else { &[] };
    mcp.routing = McpRoutingPolicy::new(
        DEFAULT_NATIVE_RUST_TOOLS
            .iter()
            .chain(extra)
            .copied()
            .filter(|tool| match *tool {
                // The upstream still owns task-specific verifier and compiler coverage.
                "get_task_overview" => false,
                "get_allowed_import_signatures" | "search_task_imports" => {
                    config.signature_index.is_some()
                }
                _ => true,
            }),
    );
    Ok(mcp)
}

pub(crate) fn load_research_projects(
    config: &HostConfig,
) -> Result<Arc<ResearchProjectCatalog>, String> {
    match &config.research_projects_file {
        Some(path) => Ok(Arc::new(ResearchProjectCatalog::from_path(path)?)),
        None => Ok(Arc::new(ResearchProjectCatalog::default_725())),
    }
}

/// Builds the full service graph, router, and optional Phase 2 background tasks
/// (single-active `LeaseReclaimer` + `PgQueueNotifier`).
pub async fn build_host_runtime(
    config: &HostConfig,
    #[cfg(unix)] event_archive: Option<Arc<std::sync::Mutex<pm_host::archive::Archive>>>,
) -> Result<HostRuntime, String> {
    build_with_github(
        config,
        #[cfg(unix)]
        event_archive,
        None,
    )
    .await
}

pub(crate) async fn build_with_github(
    config: &HostConfig,
    #[cfg(unix)] event_archive: Option<Arc<std::sync::Mutex<pm_host::archive::Archive>>>,
    github: Option<Arc<dyn GitHubWebApi>>,
) -> Result<HostRuntime, String> {
    #[cfg(unix)]
    if event_archive.is_some() && (!config.background_tasks || config.database_url.is_none()) {
        return Err("event consumer requires PostgreSQL and background tasks".into());
    }
    // Validate the upstream before opening a pool so a typo cannot cost a
    // database connection attempt first.
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let router_telemetry = Arc::new(RouterTelemetry::new());

    let research_projects = load_research_projects(config)?;
    let wired = match &config.database_url {
        Some(dsn) => {
            let mcp_config = load_mcp_config(config)?;
            let baseline_policy = config
                .verifier_baseline_policy
                .as_deref()
                .map(std::fs::read_to_string)
                .transpose()
                .map_err(|err| {
                    format!("failed to read PROOFMESH_VERIFIER_BASELINE_POLICY: {err}")
                })?;
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let channel = queue_channel_for_schema(config.pg_schema.as_deref());
            let repositories = PgRepositories::new(pool.clone())
                .with_notify_channel(channel.clone())
                .with_native_verification(config.runs_native_verification());
            verify_startup_schema_migrations(repositories.clone()).await?;
            let system = PgSystemRepository::new(pool.clone(), runtime_info(config));
            let tokens = token_config(config);
            let legacy = tokens
                .members
                .iter()
                .map(|(token, m)| {
                    (
                        pm_service::account::sha256_hex(token),
                        (m.member_id.clone(), m.roles.clone()),
                    )
                })
                .collect();
            let mut reserved_members = Vec::new();
            let mut static_identities = Vec::new();
            for member in tokens.members.values() {
                reserved_members.push(member.member_id.clone());
                let role = member
                    .roles
                    .iter()
                    .find(|role| !pm_domain::is_verifier_role(role))
                    .or_else(|| member.roles.first())
                    .cloned()
                    .unwrap_or_else(|| "prover".into());
                static_identities.push((role, member.roles.clone(), member.member_id.clone()));
            }
            let registry = Arc::new(
                ServiceRegistry::new(
                    repositories.clone(),
                    system,
                    tokens.clone(),
                    TierConfig {
                        tier_overrides: config.tier_overrides.clone(),
                        member_tier_overrides: config.member_tier_overrides.clone(),
                    },
                )
                .with_research_closeout(Arc::new(repositories.clone()), research_projects.clone())
                .with_research_closeout_extended(Arc::new(repositories.clone()))
                .with_patrol(Arc::new(repositories.clone()))
                .with_sync_health(Arc::new(repositories.clone()))
                .with_reflux_congestion(Arc::new(repositories.clone()))
                .with_task_breaker(Arc::new(repositories.clone())),
            );
            let read: Arc<dyn ReadService> = Arc::new(RegistryService::new(
                registry.clone(),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            ));

            let host_telemetry = Arc::new(HostTelemetry::new(
                router_telemetry.clone(),
                Some(pool.clone()),
            ));
            let (queue_wakeup, background) = if config.background_tasks {
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let mut handles = Vec::new();
                // Always drain previously dispatched native jobs, including after
                // switching back to a compatibility upstream.
                let runner = repositories.clone();
                let mut stop = shutdown_rx.clone();
                handles.push(tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = stop.changed() => break,
                            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                        }
                        for _ in 0..32 {
                            match runner.settle_native_verification(now_seconds()).await {
                                Ok(true) => (),
                                Ok(false) => break,
                                Err(error) => {
                                    tracing::warn!(%error, "native verification settlement failed");
                                    break;
                                }
                            }
                        }
                    }
                }));
                // LISTEN pins a connection until shutdown. A single-slot pool
                // must remain available for requests and timer-driven sweeps.
                let queue_wakeup = if config.pg_max_connections > 1 {
                    let (wakeup_tx, _) = broadcast::channel::<()>(64);
                    handles.push(spawn_queue_notifier_loop(
                        pool.clone(),
                        channel,
                        config.queue_poll_interval,
                        wakeup_tx.clone(),
                        host_telemetry.clone(),
                        shutdown_rx.clone(),
                    ));
                    Some(wakeup_tx)
                } else {
                    tracing::warn!(
                        "one PostgreSQL connection configured; using queue polling without LISTEN"
                    );
                    None
                };
                #[cfg(unix)]
                let consumer = event_archive.map(|sink| {
                    let db = pool.clone();
                    let mut stop = shutdown_rx.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                            }
                            if pm_host::archive::delivery::drain_batch(&db, sink.clone(), 32)
                                .await
                                .is_err()
                            {
                                tracing::warn!("event outbox batch failed");
                            }
                        }
                    })
                });
                let reclaimer_handle = spawn_reclaimer_loop(
                    repositories.clone(),
                    config.reclaim_interval,
                    host_telemetry.clone(),
                    shutdown_rx.clone(),
                );
                handles.push(reclaimer_handle);
                if let Some(interval) = config.patrol_interval {
                    tracing::info!(
                        interval_secs = interval.as_secs(),
                        "background result patrol loop enabled (#642)"
                    );
                    handles.push(spawn_patrol_loop(
                        repositories.clone(),
                        interval,
                        shutdown_rx.clone(),
                    ));
                }
                // #726 slice 2: reflux congestion pass; the loop itself is
                // opt-in via the `reflux_congestion_enabled` switch.
                handles.push(spawn_reflux_congestion_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #726 slice 3: task-breaker pass; the loop itself is opt-in
                // via the `task_breaker_enabled` switch.
                handles.push(spawn_task_breaker_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #726 slice 4: read-only full gaps snapshot auto import. The
                // loop itself is opt-in via `goldbach_auto_import_enabled`;
                // this mount only refreshes discovery health when it runs.
                match (
                    config.goldbach_auto_import_interval,
                    config.goldbach_gaps_file.clone(),
                ) {
                    (Some(interval), Some(gaps_file)) => {
                        tracing::info!(
                            interval_secs = interval.as_secs(),
                            "background goldbach auto import loop enabled (#726 slice 4)"
                        );
                        handles.push(spawn_goldbach_auto_import_loop(
                            pool.clone(),
                            gaps_file,
                            config.goldbach_gaps_revision.clone(),
                            config.goldbach_auto_import_policy.clone(),
                            interval,
                            shutdown_rx.clone(),
                        ));
                    }
                    (None, None) => {}
                    _ => {
                        tracing::warn!(
                            "goldbach auto import loop requires both \
                             PROOFMESH_RUST_GOLDBACH_GAPS_FILE and \
                             PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS; loop not started"
                        );
                    }
                }
                // #507 transport: report staged problem passes to the
                // mainboard receiver; the loop itself is opt-in via the
                // `goldbach_report_enabled` switch.
                handles.push(spawn_proofmesh_report_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #507: accepted-status poller (opt-in; hook switch inside).
                #[cfg(unix)]
                if let (Some(interval), Some(state_dir), Some(cli)) = (
                    config.goldbach_accepted_interval,
                    config.goldbach_state_dir.clone(),
                    config.goldbach_cli.clone(),
                ) {
                    tracing::info!(
                        interval_secs = interval.as_secs(),
                        "background goldbach accepted-status loop enabled (#507)"
                    );
                    handles.push(spawn_goldbach_accepted_status_loop(
                        pool.clone(),
                        cli,
                        state_dir,
                        config.goldbach_site.clone(),
                        interval,
                        shutdown_rx.clone(),
                    ));
                }
                #[cfg(unix)]
                if let Some(interval) = config.goldbach_sync_interval {
                    match &config.goldbach_cli {
                        Some(cli) => match PublicReader::new(cli.clone(), &config.goldbach_site) {
                            Ok(reader) => {
                                tracing::info!(
                                    interval_secs = interval.as_secs(),
                                    "background goldbach gap discovery loop enabled (#726)"
                                );
                                handles.push(spawn_goldbach_sync_scan_loop(
                                    pool.clone(),
                                    reader,
                                    interval,
                                    config.goldbach_sync_staging_allow.clone(),
                                    shutdown_rx.clone(),
                                ));
                            }
                            Err(_) => {
                                tracing::warn!(
                                    "PROOFMESH_RUST_GOLDBACH_CLI is not a usable trusted CLI \
                                     (absolute existing file, see docs/GOLDBACH_SYNC_RECOVERY.md); \
                                     goldbach gap discovery loop not started"
                                );
                            }
                        },
                        None => {
                            tracing::warn!(
                                interval_secs = interval.as_secs(),
                                "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS is set but \
                                 PROOFMESH_RUST_GOLDBACH_CLI is missing; goldbach gap discovery \
                                 loop not started"
                            );
                        }
                    }
                }
                #[cfg(unix)]
                let handles = handles.into_iter().chain(consumer).collect();
                (queue_wakeup, BackgroundTasks::new(shutdown_tx, handles))
            } else {
                if let Some(interval) = config.patrol_interval {
                    tracing::warn!(
                        interval_secs = interval.as_secs(),
                        "PROOFMESH_RUST_PATROL_INTERVAL_SECS is set but background tasks are \
                         disabled (PROOFMESH_RUST_BACKGROUND_TASKS); result patrol loop not started"
                    );
                }
                #[cfg(unix)]
                if let Some(interval) = config.goldbach_sync_interval {
                    tracing::warn!(
                        interval_secs = interval.as_secs(),
                        "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS is set but background tasks \
                         are disabled (PROOFMESH_RUST_BACKGROUND_TASKS); goldbach gap discovery \
                         loop not started"
                    );
                }
                (None, BackgroundTasks::empty())
            };
            #[cfg(not(unix))]
            if config.goldbach_sync_interval.is_some() {
                tracing::warn!(
                    "goldbach gap discovery requires a Unix host (the trusted-CLI reader is a \
                     Unix adapter); PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS has no effect \
                     on this platform"
                );
            }

            let policy = HealthPolicyConfig {
                worker_stale_seconds: config.worker_stale_window.as_secs_f64(),
                job_lease_ttl: config.job_lease_ttl.as_secs_f64(),
                ..Default::default()
            };
            let mut verifier_svc =
                VerifierService::new(repositories.clone(), config.backend.clone(), policy);
            if let Some(baseline_policy) = baseline_policy {
                verifier_svc = verifier_svc.with_selfcheck_baseline(&baseline_policy)?;
            }
            let verifier_svc = Arc::new(verifier_svc);
            let oauth = Arc::new(OAuthManager::with_repository(Arc::new(
                PgOAuthRepository::new(pool.clone()),
            )));
            let auth_svc =
                Arc::new(AuthService::new(repositories.clone(), tokens).with_oauth(oauth.clone()));
            let control = Arc::new(HostVerifierService::new(
                auth_svc.clone(),
                verifier_svc,
                host_telemetry,
                queue_wakeup,
            ));
            let metrics: Arc<dyn MetricsService> = control.clone();
            let verifier: Arc<dyn VerifierControlService> = control;

            let operator_settings = Arc::new(AdminSettingsService::new(
                repositories.clone(),
                config.planner_can_create_tasks,
            ));
            let mut mcp_config = mcp_config.with_planner_tools(Arc::new(
                RepositoryPlannerTools::new(repositories.clone(), &config.backend)
                    .with_workbench(registry.workbench.clone()),
            ));
            mcp_config.model_tiers = registry.live.model_tier_catalog();
            let mcp_svc = Arc::new(McpService::new(repositories.clone(), mcp_config));
            let mcp: Arc<dyn McpControlService> = Arc::new(HostMcpService::new(
                auth_svc.clone(),
                mcp_svc,
                operator_settings.clone(),
            ));

            let account = Arc::new(RegistryAccountService::new(
                repositories.clone(),
                config.max_active_leases_per_member.unwrap_or(4),
                reserved_members,
                static_identities,
                registry,
            ));
            // Device flow (#416 E): real GitHub client when the App
            // credentials are configured, otherwise the fail-closed 404 stub
            // (Python: `github` unset → "GitHub login is disabled").
            let mut web: Option<Arc<dyn WebFlow>> = None;
            let device_flow: Arc<dyn DeviceFlowControlService> = match (
                config.github_client_id.as_deref(),
                config.github_client_secret.as_deref(),
            ) {
                (Some(client_id), Some(secret)) if config.github_login => {
                    let client = GitHubDeviceHttpClient::new(client_id)
                        .map_err(|_| "cannot initialize the GitHub device-flow client")?;
                    let client = Arc::new(client);
                    if let Some(origin) = config.github_origin.as_deref() {
                        web = Some(Arc::new(GitHubWebService::new(
                            repositories.clone(),
                            github.unwrap_or_else(|| client.clone()),
                            client_id,
                            secret,
                            origin,
                        )?));
                    }
                    Arc::new(HostDeviceFlowService::new(
                        GitHubDeviceFlowService::new(repositories.clone(), client)
                            .with_account_config(legacy, config.worker_stale_window.as_secs_f64()),
                    ))
                }
                _ => Arc::new(DisabledDeviceFlowService),
            };
            let host_settings: Arc<dyn SettingsControlService> =
                Arc::new(HostSettingsService::new(operator_settings));
            // The Rust Host always wires the certificate queue next to the
            // verifier module, so kproof submissions keep their source once a
            // ready certificate exists (the Python knob for the same fact was
            // `verifier.certificates` being present).
            let gateway = Arc::new(GoldbachGatewayService::new(
                repositories.clone(),
                repositories.clone(),
                true,
            ));
            let planner_svc = Arc::new(
                PlannerWriteService::new(repositories)
                    .with_planner_can_create_tasks(config.planner_can_create_tasks),
            );
            let planner: Arc<dyn PlannerControlService> = Arc::new(HostPlannerService::new(
                auth_svc,
                planner_svc,
                gateway,
                config.backend.clone(),
            ));

            WiredServices {
                web,
                read,
                account,
                device_flow,
                metrics: Some(metrics),
                verifier: Some(verifier),
                mcp: Some(mcp),
                planner: Some(planner),
                settings: Some(host_settings),
                background,
                oauth,
            }
        }
        None if config.allow_unwired => WiredServices {
            web: None,
            read: Arc::new(UnwiredReadService),
            account: Arc::new(UnwiredAccountControlService),
            device_flow: Arc::new(UnwiredDeviceFlowService),
            metrics: None,
            verifier: None,
            mcp: None,
            planner: None,
            settings: None,
            background: BackgroundTasks::empty(),
            oauth: Arc::new(OAuthManager::new()),
        },
        None => {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }
    };

    let state = AppState::new(wired.read)
        .with_github_web(wired.web)
        .with_traffic(config.traffic)
        .with_account_service(wired.account)
        .with_device_flow_service(wired.device_flow)
        .with_trust_proxy_hops(config.trust_proxy_hops)
        .with_metrics_service(wired.metrics)
        .with_verifier_service(wired.verifier)
        .with_mcp_service(wired.mcp)
        .with_research_projects(research_projects)
        .with_planner_service(wired.planner)
        .with_settings_service(wired.settings)
        .with_oauth(wired.oauth)
        .with_telemetry(router_telemetry)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_fallback_timeout(config.fallback_timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
            open_registration: config.github_login.then_some(config.open_registration),
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(HostRuntime {
        router: build_router(state),
        background: wired.background,
    })
}

#[cfg(test)]
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    build_host_runtime(
        config,
        #[cfg(unix)]
        None,
    )
    .await
    .map(|runtime| runtime.router)
}
