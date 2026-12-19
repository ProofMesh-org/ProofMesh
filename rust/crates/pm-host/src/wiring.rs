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
    FallbackHandler, LiveResponse, McpAuthOutcome, McpControlService, MetricsService,
    PlannerControlService, ReadService, RouterTelemetry, RuntimeFlags, SettingsControlService,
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
    value: Result<LiveResponse, DomainError>,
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
    ) -> Result<(LiveResponse, bool), DomainError> {
        if self.ttl.is_zero() {
            return load.await.map(|snapshot| (snapshot.into(), false));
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
                let value = load.await.and_then(LiveResponse::shared);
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

mod adapters;
mod read;
pub use adapters::*;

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
    ) -> Result<LiveResponse, DomainError> {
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
mod tests;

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

    async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        self.admin.maintenance_enabled().await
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
    projects: Option<Arc<dyn pm_service::projects::ProjectApi>>,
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

mod runtime;
#[cfg(test)]
pub use runtime::build_host_router;
pub use runtime::build_host_runtime;
#[cfg(test)]
pub(crate) use runtime::build_with_github;
