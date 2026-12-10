//! Composition root: PostgreSQL pool -> `pm-data` -> `pm-service` -> `pm-router`.
//!
//! Only this module wires the layers together; `pm-router` never sees a
//! database or an HTTP client.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{
    queue_channel_for_schema, AuthRepository, LeaseReclaimer, MetricsRepository, PgPoolConfig,
    PgPoolHandle, PgRepositories, PgSystemRepository, VerifierQueueRepository,
    VerifierWorkerRepository,
};
use pm_domain::{
    ClaimBuildInput, ClaimCertificateInput, ClaimJobInput, ClaimedCertificateJob,
    ClaimedModuleBuildJob, ClaimedVerificationJob, ClassifiedOutcome,
    CompleteCertificateJobRequest, CompleteJobInput, CompleteModuleBuildJobRequest, DomainError,
    HealthPolicyConfig, RuntimeInfo, SetWorkerCooldownInput, TaskQuery, WorkerCaller,
    WorkerHealthEventRecord, WorkerHeartbeatInput, WorkerHeartbeatResponse,
};
use pm_router::{
    build_router, now_seconds, AppState, FallbackHandler, MetricsService, ReadService,
    RouterTelemetry, RuntimeFlags, VerifierControlService,
};
use pm_service::auth::{AuthContext, AuthService, Credentials, ReadRoute};
use pm_service::live::tiers::TierConfig;
use pm_service::live::LiveSnapshot;
use pm_service::{ServiceRegistry, VerifierService};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::background::{
    spawn_queue_notifier_loop, spawn_reclaimer_loop, BackgroundTasks, HostTelemetry,
};
use crate::config::{runtime_info, token_config, HealthExtras, HostConfig};
use crate::fallback::{ProxyFallback, Upstream};

/// Adapter from the composition root's `ServiceRegistry` to the router's
/// [`ReadService`] boundary.
pub struct RegistryService<R, S> {
    registry: Arc<ServiceRegistry<R, S>>,
    /// Short-lived cache for the anonymous public snapshot; the Python host
    /// serves the same snapshot for `public_live_cache_seconds`.
    public_live_cache: SnapshotCache,
    health_extras: HealthExtras,
}

/// Anonymous public snapshot cache mirroring Python's `public_live_cache_seconds`.
pub(crate) struct SnapshotCache {
    ttl: Duration,
    slot: tokio::sync::Mutex<Option<(std::time::Instant, LiveSnapshot)>>,
}

impl SnapshotCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            slot: tokio::sync::Mutex::new(None),
        }
    }

    pub(crate) async fn cached(&self) -> Option<LiveSnapshot> {
        let guard = self.slot.lock().await;
        let (stored_at, snapshot) = guard.as_ref()?;
        (stored_at.elapsed() < self.ttl).then(|| snapshot.clone())
    }

    pub(crate) async fn store(&self, snapshot: LiveSnapshot) {
        *self.slot.lock().await = Some((std::time::Instant::now(), snapshot));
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
            public_live_cache: SnapshotCache::new(public_live_cache_ttl),
            health_extras,
        }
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

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        let cacheable = public && !auth.authenticated();
        if cacheable {
            if let Some(snapshot) = self.public_live_cache.cached().await {
                return Ok(snapshot);
            }
        }
        let snapshot = self
            .registry
            .live
            .cluster_live(auth, now, public, host_started_at, online_window_seconds)
            .await?;
        if cacheable {
            self.public_live_cache.store(snapshot.clone()).await;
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

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.registry.workbench.list_tasks(auth, now, query).await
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
        task_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError> {
        self.verifier
            .heartbeat_certificate_job(
                caller,
                task_id,
                worker_id,
                lease_epoch,
                lease_ttl_seconds,
                now,
            )
            .await
    }

    async fn complete_certificate_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteCertificateJobRequest,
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
    ) -> Result<LiveSnapshot, DomainError> {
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

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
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

struct WiredServices {
    read: Arc<dyn ReadService>,
    metrics: Option<Arc<dyn MetricsService>>,
    verifier: Option<Arc<dyn VerifierControlService>>,
    background: BackgroundTasks,
}

/// Builds the full service graph, router, and optional Phase 2 background tasks
/// (single-active `LeaseReclaimer` + `PgQueueNotifier`).
pub async fn build_host_runtime(config: &HostConfig) -> Result<HostRuntime, String> {
    // Validate the upstream before opening a pool so a typo cannot cost a
    // database connection attempt first.
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let router_telemetry = Arc::new(RouterTelemetry::new());

    let wired = match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let channel = queue_channel_for_schema(config.pg_schema.as_deref());
            let repositories =
                PgRepositories::new(pool.clone()).with_notify_channel(channel.clone());
            let system = PgSystemRepository::new(pool.clone(), runtime_info(config));
            let tokens = token_config(config);
            let registry = Arc::new(ServiceRegistry::new(
                repositories.clone(),
                system,
                tokens.clone(),
                TierConfig {
                    tier_overrides: config.tier_overrides.clone(),
                    member_tier_overrides: config.member_tier_overrides.clone(),
                },
            ));
            let read: Arc<dyn ReadService> = Arc::new(RegistryService::new(
                registry,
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
                let (wakeup_tx, _) = broadcast::channel::<()>(64);
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let notifier_handle = spawn_queue_notifier_loop(
                    pool.clone(),
                    channel,
                    config.queue_poll_interval,
                    wakeup_tx.clone(),
                    host_telemetry.clone(),
                    shutdown_rx.clone(),
                );
                let reclaimer_handle = spawn_reclaimer_loop(
                    repositories.clone(),
                    config.reclaim_interval,
                    Some(wakeup_tx.subscribe()),
                    host_telemetry.clone(),
                    shutdown_rx,
                );
                (
                    Some(wakeup_tx),
                    BackgroundTasks::new(shutdown_tx, vec![notifier_handle, reclaimer_handle]),
                )
            } else {
                (None, BackgroundTasks::empty())
            };

            let policy = HealthPolicyConfig {
                worker_stale_seconds: config.worker_stale_window.as_secs_f64(),
                job_lease_ttl: config.job_lease_ttl.as_secs_f64(),
                ..Default::default()
            };
            let verifier_svc = Arc::new(VerifierService::new(
                repositories.clone(),
                config.backend.clone(),
                policy,
            ));
            let auth_svc = Arc::new(AuthService::new(repositories, tokens));
            let control = Arc::new(HostVerifierService::new(
                auth_svc,
                verifier_svc,
                host_telemetry,
                queue_wakeup,
            ));
            let metrics: Arc<dyn MetricsService> = control.clone();
            let verifier: Arc<dyn VerifierControlService> = control;
            WiredServices {
                read,
                metrics: Some(metrics),
                verifier: Some(verifier),
                background,
            }
        }
        None if config.allow_unwired => WiredServices {
            read: Arc::new(UnwiredReadService),
            metrics: None,
            verifier: None,
            background: BackgroundTasks::empty(),
        },
        None => {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }
    };

    let state = AppState::new(wired.read)
        .with_metrics_service(wired.metrics)
        .with_verifier_service(wired.verifier)
        .with_telemetry(router_telemetry)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_fallback_timeout(config.fallback_timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(HostRuntime {
        router: build_router(state),
        background: wired.background,
    })
}

#[cfg(test)]
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    build_host_runtime(config)
        .await
        .map(|runtime| runtime.router)
}
