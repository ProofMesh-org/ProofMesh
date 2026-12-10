//! Composition root: PostgreSQL pool -> `pm-data` -> `pm-service` -> `pm-router`.
//!
//! Only this module wires the layers together; `pm-router` never sees a
//! database or an HTTP client.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{
    AccountAdminRepository, PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository,
    SchemaMigrationRepository,
};
use pm_domain::{
    AdminMemberTokenRecord, CreateInviteInput, CreatedInvite, DomainError, InviteRecord,
    MaintenanceState, MigrationCheckReport, MigrationDefinition, ProverAttachResult,
    ProverConfigureCommand, ProverInstancesSnapshot, ProverPulseResult, PublishNoticeInput,
    RedeemInviteInput, RedeemedToken, RuntimeInfo, SiteNoticeRecord, TaskQuery,
};
use pm_router::{
    build_router, now_seconds, AccountControlService, AppState, FallbackHandler, ReadService,
    RuntimeFlags, UnwiredAccountControlService,
};
use pm_service::account::sha256_hex;
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::tiers::TierConfig;
use pm_service::live::LiveSnapshot;
use pm_service::{
    AdminControlService, InviteTokenService, ProverInstanceService, SchemaMigrationService,
    ServiceRegistry,
};
use serde_json::Value;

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
pub struct RegistryAccountService<R> {
    provers: ProverInstanceService<R>,
    invites: InviteTokenService<R>,
    admin: AdminControlService<R>,
    reserved_members: Vec<String>,
    static_identities: Vec<(String, Vec<String>, String)>,
}

impl<R: Clone + AccountAdminRepository> RegistryAccountService<R> {
    pub fn new(
        repo: R,
        lease_limit: i32,
        reserved_members: Vec<String>,
        static_identities: Vec<(String, Vec<String>, String)>,
    ) -> Self {
        Self {
            provers: ProverInstanceService::new(repo.clone(), lease_limit),
            invites: InviteTokenService::new(repo.clone()),
            admin: AdminControlService::new(repo),
            reserved_members,
            static_identities,
        }
    }
}

fn require_member_id(auth: &AuthContext) -> Result<&str, DomainError> {
    auth.member_id
        .as_deref()
        .ok_or_else(|| DomainError::Unauthorized("member identity required".into()))
}

fn require_admin_role(auth: &AuthContext) -> Result<(), DomainError> {
    if auth.primary_role.as_deref() == Some("admin") || auth.roles.contains("admin") {
        Ok(())
    } else {
        Err(DomainError::Forbidden("admin role required".into()))
    }
}

#[async_trait]
impl<R: Clone + AccountAdminRepository + Send + Sync + 'static> AccountControlService
    for RegistryAccountService<R>
{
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
        self.provers.attach(member, &issuer_hash, slot, now).await
    }

    async fn prover_revoke(
        &self,
        auth: &AuthContext,
        agent_id: &str,
        access_id: &str,
        now: f64,
    ) -> Result<(), DomainError> {
        let member = require_member_id(auth)?;
        self.provers.revoke(member, agent_id, access_id, now).await
    }

    async fn prover_pulse(
        &self,
        session_token: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError> {
        let session_hash = sha256_hex(session_token);
        self.provers.pulse(&session_hash, disconnect, now).await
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

    async fn publish_notice(
        &self,
        auth: &AuthContext,
        input: PublishNoticeInput,
        now: f64,
    ) -> Result<SiteNoticeRecord, DomainError> {
        require_admin_role(auth)?;
        self.admin.publish_notice(input, now).await
    }

    async fn revoke_notice(
        &self,
        auth: &AuthContext,
        notice_id: i64,
        now: f64,
    ) -> Result<i64, DomainError> {
        require_admin_role(auth)?;
        let publisher = auth.member_id.as_deref().unwrap_or("admin");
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

/// Verifies `schema_migrations` at startup without duplicating Python's DDL truth source.
///
/// Fails fast if `schema_migrations` is unreadable, if the baseline row is missing, or if
/// any supplied expected migration checksum drifts from the recorded SHA-256 fingerprint.
pub async fn verify_startup_schema_migrations<R: SchemaMigrationRepository>(
    repo: R,
    expected: &[MigrationDefinition],
) -> Result<MigrationCheckReport, String> {
    let service = SchemaMigrationService::new(repo);
    let report = service
        .verify_startup_migrations(expected, false)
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
            "schema_migrations is missing required versions {:?}; run Python migrations before starting pm-host",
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

/// Builds the real service graph: PostgreSQL pool → `pm-data` → `pm-service`.
///
/// The pool is opened eagerly and `schema_migrations` is checked at startup so
/// an unreachable or unbootstrapped database fails fast.
pub async fn build_host_services(
    config: &HostConfig,
) -> Result<(Arc<dyn ReadService>, Arc<dyn AccountControlService>), String> {
    match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let repositories = PgRepositories::new(pool.clone());
            verify_startup_schema_migrations(repositories.clone(), &[]).await?;
            let system = PgSystemRepository::new(pool, runtime_info(config));
            let static_cfg = token_config(config);
            let mut reserved_members = Vec::new();
            let mut static_identities = Vec::new();
            for member in static_cfg.members.values() {
                reserved_members.push(member.member_id.clone());
                let role = member
                    .roles
                    .iter()
                    .find(|r| !pm_domain::is_verifier_role(r))
                    .or_else(|| member.roles.first())
                    .cloned()
                    .unwrap_or_else(|| "prover".into());
                static_identities.push((role, member.roles.clone(), member.member_id.clone()));
            }
            let account_service: Arc<dyn AccountControlService> =
                Arc::new(RegistryAccountService::new(
                    repositories.clone(),
                    4,
                    reserved_members,
                    static_identities,
                ));
            let registry = ServiceRegistry::new(
                repositories,
                system,
                static_cfg,
                TierConfig {
                    tier_overrides: config.tier_overrides.clone(),
                    member_tier_overrides: config.member_tier_overrides.clone(),
                },
            );
            let read_service: Arc<dyn ReadService> = Arc::new(RegistryService::new(
                Arc::new(registry),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            ));
            Ok((read_service, account_service))
        }
        None if config.allow_unwired => Ok((
            Arc::new(UnwiredReadService),
            Arc::new(UnwiredAccountControlService),
        )),
        None => {
            Err("PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into())
        }
    }
}

/// Builds the Phase 1 read service (kept for existing host tests).
#[allow(dead_code)]
pub async fn build_host_service(config: &HostConfig) -> Result<Arc<dyn ReadService>, String> {
    let (read_service, _) = build_host_services(config).await?;
    Ok(read_service)
}

/// Builds the fully wired router used by both `main` and the host tests.
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let (service, account_service) = build_host_services(config).await?;
    let state = AppState::new(service)
        .with_account_service(account_service)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_fallback_timeout(config.fallback_timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(build_router(state))
}
