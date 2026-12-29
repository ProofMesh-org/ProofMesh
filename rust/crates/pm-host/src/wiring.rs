//! Composition root: PostgreSQL pool -> `pm-data` -> `pm-service` -> `pm-router`.
//!
//! Only this module wires the layers together; `pm-router` never sees a
//! database or an HTTP client.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{
    queue_channel_for_schema, AccountAdminRepository, AuthRepository, ClusterRepository,
    McpProverRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
    PgSystemRepository, PlannerWriteRepository, RuntimeSettingsRepository,
    SchemaMigrationRepository, SystemRepository, TaskRepository,
};
use pm_domain::{
    AdminMemberTokenRecord, AdminSetting, CreatePatInput, CreateTaskInput, CreatedPat, DomainError,
    ForceReleaseNodeResult, GitHubAccountRead, MaintenanceState, MemberPatRecord,
    MigrationCheckReport, MigrationDefinition, PlannerActor, ProverAttachResult,
    ProverConfigureCommand, ProverInstancesSnapshot, ProverPulseResult, PublishNoticeInput,
    RejectReplanProposalInput, RejectReplanProposalResult, ReplanProposalDetail,
    ReviewCountCounterexampleRequest, ReviewCountCounterexampleResult, RuntimeInfo,
    SetNodeGuidanceResult, SetNodeRoutingInput, SetNodeRoutingResult, SiteNoticeRecord,
    TaskPolicyMetadata, TaskQuery, UpdateTaskPolicyInput,
};
use pm_router::{
    build_router, now_seconds, AccountControlService, AppState, LiveResponse, McpControlService,
    MetricsService, PlannerControlService, ReadService, RouterTelemetry, RuntimeFlags,
    SettingsControlService, UnwiredAccountControlService,
};
use pm_service::account::sha256_hex;
use pm_service::account::web::{GitHubOAuthClient, GitHubWebApi, GitHubWebService, WebFlow};
use pm_service::auth::{sha256_bearer, AuthContext, AuthService, Credentials, ReadRoute};
use pm_service::live::tiers::TierConfig;
use pm_service::live::TierSnapshot;
use pm_service::mcp::{McpConfig, McpOutcome, McpSession, RepositoryPlannerTools};
use pm_service::{
    AdminControlService, AdminSettingsService, GitHubAccountService, McpService,
    MetricsExportService, PatTokenService, PlannerWriteService, ProverInstanceService,
    SchemaMigrationService, ServiceRegistry,
};
use serde_json::Value;
use tokio::sync::watch;

use crate::background::{
    spawn_reclaimer_loop, spawn_verifier_reconciler_loop, BackgroundTasks, BackgroundWriters,
    HostTelemetry,
};
use crate::config::{runtime_info, tier_file, token_config, HealthExtras, HostConfig};

/// Adapter from the composition root's `ServiceRegistry` to the router's
/// [`ReadService`] boundary.
pub struct RegistryService<R, S> {
    registry: Arc<ServiceRegistry<R, S>>,
    /// Short-lived cache for the anonymous public snapshot; the Python host
    /// serves the same snapshot for `public_live_cache_seconds`.
    public_live_cache: Arc<[SnapshotCache; 5]>,
    /// Short-lived TTL + SWR + singleflight cache for role-independent `/api/leaderboard`.
    leaderboard_cache: Arc<LeaderboardCache>,
    /// Singleflight coalescer with configurable short TTL + bounded SWR for
    /// authenticated live requests (#890).
    live_coalescer: Arc<InFlightLiveCoalescer>,
    /// Zero-TTL in-flight singleflight coalescer for `/api/tasks`.
    tasks_coalescer: Arc<InFlightCoalescer<TasksCoalesceKey, Vec<Value>>>,
    /// Zero-TTL in-flight singleflight coalescer for `/api/dispatch/queue`.
    dispatch_coalescer: Arc<InFlightCoalescer<DispatchCoalesceKey, Value>>,
    /// Digest-keyed index of members carrying personal model-tier overrides.
    member_overrides: Arc<MemberOverrideIndex>,
    health_extras: HealthExtras,
    settings: Option<Arc<dyn SettingsControlService>>,
}

impl<R, S> RegistryService<R, S> {
    pub fn new(
        registry: Arc<ServiceRegistry<R, S>>,
        public_live_cache_ttl: Duration,
        health_extras: HealthExtras,
    ) -> Self {
        Self {
            registry,
            public_live_cache: Arc::new(std::array::from_fn(|_| {
                SnapshotCache::new(public_live_cache_ttl)
            })),
            leaderboard_cache: Arc::new(LeaderboardCache::new(public_live_cache_ttl)),
            live_coalescer: Arc::new(InFlightLiveCoalescer::default()),
            tasks_coalescer: Arc::new(InFlightCoalescer::default()),
            dispatch_coalescer: Arc::new(InFlightCoalescer::default()),
            member_overrides: Arc::new(MemberOverrideIndex::default()),
            health_extras,
            settings: None,
        }
    }

    pub fn with_settings(mut self, settings: Arc<dyn SettingsControlService>) -> Self {
        self.settings = Some(settings);
        self
    }

    pub(crate) fn with_member_overrides(
        mut self,
        member_overrides: Arc<MemberOverrideIndex>,
    ) -> Self {
        self.member_overrides = member_overrides;
        self
    }

    pub(crate) fn with_private_live_cache_ttl(mut self, ttl: Duration) -> Self {
        self.live_coalescer = Arc::new(InFlightLiveCoalescer::with_ttl(ttl));
        self
    }

    #[cfg(test)]
    pub(crate) fn live_in_flight_len(&self) -> usize {
        self.live_coalescer.in_flight_len()
    }

    #[cfg(test)]
    pub(crate) fn invalidate_live_coalescer(&self) {
        self.live_coalescer.invalidate();
    }

    #[cfg(test)]
    pub(crate) fn invalidate_leaderboard_cache(&self) {
        self.leaderboard_cache.invalidate();
    }

    #[cfg(test)]
    pub(crate) fn tasks_in_flight_len(&self) -> usize {
        self.tasks_coalescer.in_flight_len()
    }

    #[cfg(test)]
    pub(crate) fn dispatch_in_flight_len(&self) -> usize {
        self.dispatch_coalescer.in_flight_len()
    }
}

mod adapters;
mod admin;
mod live_cache;
mod read;
pub use adapters::*;
#[cfg(test)]
pub(crate) use admin::AdminLiveKey;
pub(crate) use admin::{AdminLiveCache, AdminOverviewDeps, AdminOverviewSummary};
pub(crate) use live_cache::{
    live_sections_index, DispatchCoalesceKey, InFlightCoalescer, InFlightLiveCoalescer,
    LeaderboardCache, LiveCoalesceKey, MemberOverrideIndex, PrivateScope, SnapshotCache,
    TasksCoalesceKey,
};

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
}

/// Assembled HTTP router plus spawned background tasks for graceful shutdown.
pub struct HostRuntime {
    pub router: Router,
    pub background: BackgroundTasks,
}

struct ModelTierReload {
    base: TierConfig,
    path: PathBuf,
    lock: tokio::sync::Mutex<()>,
}

impl ModelTierReload {
    async fn read(self: &Arc<Self>) -> Result<(TierSnapshot, BTreeSet<String>), String> {
        let source = self.clone();
        tokio::task::spawn_blocking(move || {
            tier_file::load(&source.path, &source.base).map(|config| {
                let override_members = config.member_tier_overrides.keys().cloned().collect();
                (TierSnapshot::prepare(config), override_members)
            })
        })
        .await
        .map_err(|_| "tier file reader failed".to_owned())?
    }
}

fn tier_metadata(snapshot: &TierSnapshot) -> Value {
    serde_json::json!({
        "version": snapshot.version,
        "digest": snapshot.digest,
        "global_rule_count": snapshot.global_rule_count,
        "member_rule_count": snapshot.member_rule_count,
        "member_count": snapshot.member_count,
    })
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

/// Adapter wiring account/Prover/PAT/GitHub/admin services into `pm-router`.
pub struct RegistryAccountService<R, S> {
    provers: ProverInstanceService<R>,
    pats: PatTokenService<R>,
    github: GitHubAccountService<R>,
    admin: AdminControlService<R>,
    public_live_cache: Arc<[SnapshotCache; 5]>,
    leaderboard_cache: Arc<LeaderboardCache>,
    live_coalescer: Arc<InFlightLiveCoalescer>,
    dispatch_coalescer: Arc<InFlightCoalescer<DispatchCoalesceKey, Value>>,
    member_overrides: Arc<MemberOverrideIndex>,
    static_identities: Vec<(String, Vec<String>, String)>,
    registry: Arc<ServiceRegistry<R, S>>,
    overview: AdminOverviewDeps<R>,
    tier_reload: Option<Arc<ModelTierReload>>,
}

impl<R: Clone + AccountAdminRepository, S> RegistryAccountService<R, S> {
    fn with_points(mut self, points: Arc<pm_service::points::PointsRuntime>) -> Self {
        self.provers = self.provers.with_points(points);
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        repo: R,
        lease_limit: i64,
        static_identities: Vec<(String, Vec<String>, String)>,
        registry: Arc<ServiceRegistry<R, S>>,
        overview: AdminOverviewDeps<R>,
        public_live_cache: Arc<[SnapshotCache; 5]>,
        leaderboard_cache: Arc<LeaderboardCache>,
        live_coalescer: Arc<InFlightLiveCoalescer>,
        dispatch_coalescer: Arc<InFlightCoalescer<DispatchCoalesceKey, Value>>,
        member_overrides: Arc<MemberOverrideIndex>,
        tier_reload: Option<Arc<ModelTierReload>>,
    ) -> Self {
        Self {
            provers: ProverInstanceService::new(repo.clone(), lease_limit),
            pats: PatTokenService::new(repo.clone()),
            github: GitHubAccountService::new(repo.clone()),
            admin: AdminControlService::new(repo),
            public_live_cache,
            leaderboard_cache,
            live_coalescer,
            dispatch_coalescer,
            member_overrides,
            static_identities,
            registry,
            overview,
            tier_reload,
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
    R: Clone
        + AccountAdminRepository
        + AuthRepository
        + ClusterRepository
        + RuntimeSettingsRepository
        + Send
        + Sync
        + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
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
        self.provers.attach(member, &issuer_hash, slot, now).await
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

    async fn list_own_pats(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<MemberPatRecord>, DomainError> {
        let member = require_member_id(auth)?;
        self.pats.list_own_pats(member, now).await
    }

    async fn create_pat(
        &self,
        auth: &AuthContext,
        input: CreatePatInput,
        now: f64,
    ) -> Result<CreatedPat, DomainError> {
        let member = require_member_id(auth)?;
        self.pats.create_pat(member, &auth.roles, input, now).await
    }

    async fn revoke_own_pat(
        &self,
        auth: &AuthContext,
        token_id: &str,
        now: f64,
    ) -> Result<MemberPatRecord, DomainError> {
        let member = require_member_id(auth)?;
        self.pats.revoke_own_pat(member, token_id, now).await
    }

    async fn github_account(
        &self,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        let mut account = self.github.account_read(bearer, body, now).await?;
        if account.verifier_history.is_empty() {
            if let Some(member) = account.member_id.as_deref() {
                account.verifier_history = self.registry.live.member_verifiers(member).await;
            }
        }
        Ok(account)
    }

    async fn manage_github(
        &self,
        auth: &AuthContext,
        body: Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        require_admin_role(auth)?;
        self.github.manage_github(body, now).await
    }

    async fn list_member_tokens(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError> {
        require_admin_role(auth)?;
        self.pats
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
        self.pats.revoke_member_token(token_id, now).await
    }

    async fn set_member_token_trusted(
        &self,
        auth: &AuthContext,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        require_admin_role(auth)?;
        self.pats
            .set_member_token_trusted(token_id, trusted, now)
            .await
    }

    async fn quarantine_verifier_worker(
        &self,
        worker_id: &str,
        member_id: Option<&str>,
        _reason: &str,
        now: f64,
    ) -> Result<usize, DomainError> {
        self.pats
            .demote_quarantined_worker(worker_id, member_id, now)
            .await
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

    async fn admin_node(
        &self,
        auth: &AuthContext,
        node_id: &str,
    ) -> Result<pm_domain::AdminNodeDetail, DomainError> {
        require_admin_role(auth)?;
        self.admin.admin_node(node_id).await
    }

    async fn correct_contributor(
        &self,
        auth: &AuthContext,
        node_id: &str,
        input: pm_domain::ContributorCorrection,
    ) -> Result<pm_domain::ContributorCorrectionResult, DomainError> {
        require_admin_role(auth)?;
        if [&input.contributor, &input.reason]
            .into_iter()
            .any(|s| self.registry.live.contains_configured_credential(s))
        {
            return Err(DomainError::BadRequest(
                "submitted data contains a ProofMesh credential".into(),
            ));
        }
        let actor = auth.member_id.as_deref().unwrap_or("host");
        let result = self
            .admin
            .correct_contributor(node_id, actor, input)
            .await?;
        if result.changed {
            for cache in self.public_live_cache.iter() {
                cache.invalidate();
            }
            self.leaderboard_cache.invalidate();
            self.live_coalescer.invalidate();
            self.overview.admin_live_cache.invalidate();
        }
        Ok(result)
    }

    async fn admin_overview(
        &self,
        auth: &AuthContext,
        now: f64,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        require_admin_role(auth)?;
        admin::assemble_admin_overview(
            &self.overview,
            &self.registry,
            auth,
            now,
            host_started_at,
            online_window_seconds,
        )
        .await
    }

    async fn reload_model_tiers(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        require_admin_role(auth)?;
        let actor = auth.member_id.as_deref().unwrap_or("host");
        let Some(reload) = &self.tier_reload else {
            tracing::warn!(target: "proofmesh.audit", action = "reload_model_tiers", actor,
                "tier file not configured");
            return Err(DomainError::ServiceUnavailable(
                "model tier reload is not configured; set PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE or PROOFMESH_MODEL_TIERS_FILE"
                    .into(),
            ));
        };
        // Serialize from open through publication so a slower read cannot roll back a newer one.
        let _guard = reload.lock.lock().await;
        let (next, override_members) = reload.read().await.map_err(|error| {
            tracing::warn!(target: "proofmesh.audit", action = "reload_model_tiers", actor,
                version = self.registry.live.tier_snapshot().version, %error, "model tier reload failed");
            DomainError::BadRequest(error)
        })?;
        // Record the new digest's member-override keys BEFORE publishing the
        // snapshot so concurrent authenticated live readers never observe an
        // untracked digest during the publish boundary.
        self.member_overrides
            .record(next.digest.clone(), override_members);
        let snapshot = self.registry.tier_resolver.publish(next);
        for cache in self.public_live_cache.iter() {
            cache.invalidate();
        }
        self.leaderboard_cache.invalidate();
        self.live_coalescer.invalidate();
        self.overview.admin_live_cache.invalidate();
        self.dispatch_coalescer.invalidate();
        let metadata = tier_metadata(&snapshot);
        tracing::info!(target: "proofmesh.audit", action = "reload_model_tiers", actor,
            result = %metadata, "model tiers reloaded");
        Ok(metadata)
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

struct WiredServices {
    points: Option<Arc<pm_service::points::PointsRuntime>>,
    projects: Option<Arc<dyn pm_service::projects::ProjectApi>>,
    web: Option<Arc<dyn WebFlow>>,
    read: Arc<dyn ReadService>,
    account: Arc<dyn AccountControlService>,
    metrics: Option<Arc<dyn MetricsService>>,
    mcp: Option<Arc<dyn McpControlService>>,
    planner: Option<Arc<dyn PlannerControlService>>,
    settings: Option<Arc<dyn SettingsControlService>>,
    multi_merge: Option<pm_service::verifier::MultiMergeService>,
    background: BackgroundTasks,
}

pub(crate) fn load_mcp_config(config: &HostConfig) -> Result<McpConfig, String> {
    Ok(McpConfig {
        release_after_submit: config.release_after_submit,
        default_lease_ttl_seconds: config.mcp_lease_ttl.as_secs_f64(),
        max_active_leases_per_member: Some(config.max_active_leases_per_member.unwrap_or(4)),
        max_active_leases_per_planner: config
            .max_active_leases_per_planner
            .unwrap_or(pm_service::mcp::DEFAULT_MAX_ACTIVE_LEASES_PER_PLANNER),
        lease_preemption_enabled: config.lease_preemption_enabled,
        lease_preemption_hold_threshold_seconds: config.lease_preemption_hold_threshold_secs as f64,
        lease_preemption_grace_seconds: config.lease_preemption_grace_secs as f64,
        lease_preemption_claim_window_seconds: config.lease_preemption_claim_window_secs as f64,
        native_decomposition: false,
        ..McpConfig::default()
    })
}

mod runtime;
pub use runtime::build_host_runtime;
#[cfg(test)]
pub use runtime::{build_host_router, build_host_router_with_github};
