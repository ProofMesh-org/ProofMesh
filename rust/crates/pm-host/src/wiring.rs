//! Composition root: PostgreSQL pool -> `pm-data` -> `pm-service` -> `pm-router`.
//!
//! Only this module wires the layers together; `pm-router` never sees a
//! database or an HTTP client.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{DomainError, RuntimeInfo, TaskQuery};
use pm_router::{build_router, now_seconds, AppState, FallbackHandler, ReadService, RuntimeFlags};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::tiers::TierConfig;
use pm_service::live::LiveSnapshot;
use pm_service::ServiceRegistry;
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

/// Builds the real service graph: PostgreSQL pool → `pm-data` → `pm-service`.
///
/// The pool is opened eagerly, so an unreachable database fails startup
/// instead of leaving a host that reports itself as wired while serving 503s.
pub async fn build_host_service(config: &HostConfig) -> Result<Arc<dyn ReadService>, String> {
    match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let repositories = PgRepositories::new(pool.clone());
            let system = PgSystemRepository::new(pool, runtime_info(config));
            let registry = ServiceRegistry::new(
                repositories,
                system,
                token_config(config),
                TierConfig {
                    tier_overrides: config.tier_overrides.clone(),
                    member_tier_overrides: config.member_tier_overrides.clone(),
                },
            );
            Ok(Arc::new(RegistryService::new(
                Arc::new(registry),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            )))
        }
        None if config.allow_unwired => Ok(Arc::new(UnwiredReadService)),
        None => {
            Err("PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into())
        }
    }
}

/// Builds the fully wired router used by both `main` and the host tests.
///
/// Every `RouteGroup` has a handler in this build (`pm_router::WIRED_GROUPS`
/// equals `RouteGroup::ALL`); adding a seventh group means adding its handler
/// and its `WIRED_GROUPS` entry together, and
/// `every_wired_group_is_registered_by_build_router` in `pm-router` fails if
/// the handler is missing.
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    // Validate the upstream before opening a pool so a typo cannot cost a
    // database connection attempt first.
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let service = build_host_service(config).await?;
    let state = AppState::new(service)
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
