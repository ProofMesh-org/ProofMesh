//! Business-logic layer (`pm-service`) for ProofMesh Rust Host.
//!
//! Strictly free of HTTP framework (`axum`/`tower`/`http`) and SQL driver dependencies.
//! Orchestrates domain logic solely through repository traits exposed by `pm-data`.

//! Reflector, exploration, the Goldbach gateway, administrative mutations, claim,
//! submission and replan state machines, and MCP writes remain in the Python Host
//! via pm-host fallback until Phase 2.

pub mod auth;
pub mod live;
pub mod mcp;
pub mod verifier;
pub mod workbench;
pub use auth::AuthService;
pub use live::LiveService;
pub use mcp::McpService;
pub use verifier::VerifierService;
pub use workbench::WorkbenchService;

use async_trait::async_trait;
use auth::{AuthContext, Credentials, ReadRoute};
use pm_domain::{DomainError, RuntimeInfo, TaskQuery};
use serde_json::Value;

/// Framework-neutral read boundary consumed by the Phase 1 HTTP router.
///
/// This keeps `pm-router` independent of repository traits and `pm-data` while
/// allowing the Host composition root to pass a fully wired registry.
#[async_trait]
pub trait PhaseOneReadService: Send + Sync {
    async fn authorize(
        &self,
        bearer: Option<&str>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError>;
    async fn health_for(&self, auth: &AuthContext) -> Result<Value, DomainError>;
    fn runtime(&self) -> Result<RuntimeInfo, DomainError>;
    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<live::LiveSnapshot, DomainError>;
    fn model_tiers_for(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError>;
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;
}

/// Composition for the Phase 1 read services. Production uses separate system metadata.
pub struct ServiceRegistry<R, S> {
    pub auth: AuthService<R>,
    pub live: LiveService<R, S>,
    pub workbench: WorkbenchService<R>,
}
impl<R: Clone + pm_data::AuthRepository + pm_data::TaskRepository, S> ServiceRegistry<R, S> {
    pub fn with_import_evidence(
        mut self,
        evidence: std::sync::Arc<dyn workbench::ImportEvidence>,
    ) -> Self {
        self.workbench.evidence = evidence.clone();
        self.live.evidence = evidence;
        self
    }

    pub fn new(
        repo: R,
        system: S,
        credentials: auth::StaticTokenConfig,
        tiers: live::tiers::TierConfig,
    ) -> Self {
        let live = LiveService::new(repo.clone(), system, &credentials, tiers);
        Self {
            auth: AuthService::new(repo.clone(), credentials),
            live,
            workbench: WorkbenchService::new(repo),
        }
    }
}

#[async_trait]
impl<R, S> PhaseOneReadService for ServiceRegistry<R, S>
where
    R: Clone + pm_data::AuthRepository + pm_data::TaskRepository + pm_data::ClusterRepository,
    S: pm_data::SystemRepository + Send + Sync,
{
    async fn authorize(
        &self,
        bearer: Option<&str>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        let credentials = bearer.map_or(Credentials::Anonymous, Credentials::Bearer);
        self.auth.authorize(credentials, route, now).await
    }

    async fn health_for(&self, auth: &AuthContext) -> Result<serde_json::Value, DomainError> {
        self.live.health_for(auth).await
    }

    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.live.runtime()
    }

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<live::LiveSnapshot, DomainError> {
        self.live
            .cluster_live(auth, now, public, host_started_at, online_window_seconds)
            .await
    }

    fn model_tiers_for(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<serde_json::Value, DomainError> {
        self.live.model_tiers_for(auth, model_id)
    }

    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<serde_json::Value, DomainError> {
        self.live
            .notice_page(auth, now, true, after_id, unread)
            .await
    }

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<serde_json::Value>, DomainError> {
        self.workbench.list_tasks(auth, now, query).await
    }
}

use pm_data::SystemRepository;
use pm_domain::HealthStatus;

/// Control-plane service boundary consumed by `pm-router`.
pub trait HostService: Send + Sync {
    fn health(&self) -> HealthStatus;
    fn runtime(&self) -> Result<RuntimeInfo, DomainError>;
}

/// Default control-plane service delegating storage access to a `SystemRepository`.
#[derive(Debug, Clone)]
pub struct DefaultHostService<R> {
    repo: R,
}

impl<R> DefaultHostService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }
}

impl<R: SystemRepository> HostService for DefaultHostService<R> {
    fn health(&self) -> HealthStatus {
        let mut status = HealthStatus::skeleton();
        status.db_wired = self.repo.is_wired();
        status
    }

    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.repo.runtime_info().map_err(|err| err.into_domain())
    }
}

#[async_trait]
impl<R: SystemRepository> PhaseOneReadService for DefaultHostService<R> {
    async fn authorize(
        &self,
        _: Option<&str>,
        _: ReadRoute,
        _: f64,
    ) -> Result<AuthContext, DomainError> {
        Err(DomainError::Unauthorized("bearer token required".into()))
    }
    async fn health_for(&self, _: &AuthContext) -> Result<Value, DomainError> {
        let health = self.health();
        serde_json::to_value(health).map_err(|e| DomainError::Internal(e.to_string()))
    }
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        HostService::runtime(self)
    }
    async fn cluster_live(
        &self,
        _: &AuthContext,
        _: f64,
        _: bool,
        _: Option<f64>,
        _: f64,
    ) -> Result<live::LiveSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "cluster live service is not configured".into(),
        ))
    }
    fn model_tiers_for(&self, _: &AuthContext, _: Option<&str>) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "model tier service is not configured".into(),
        ))
    }
    async fn site_notices(
        &self,
        _: &AuthContext,
        _: f64,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "site notice service is not configured".into(),
        ))
    }
    async fn list_tasks(
        &self,
        _: &AuthContext,
        _: f64,
        _: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task catalogue service is not configured".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::{MockSystemRepository, UnwiredRepository};
    use pm_domain::{RuntimeEndpoints, HOST_VERSION, SERVICE_NAME};

    #[test]
    fn unwired_service_reports_unwired_health_and_503_runtime() {
        let service = DefaultHostService::new(UnwiredRepository);
        let health = service.health();
        assert!(health.ok);
        assert!(!health.db_wired);
        assert!(matches!(
            HostService::runtime(&service),
            Err(DomainError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn wired_service_returns_runtime_info() {
        let expected = RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            metacognition: false,
            public_dashboard: true,
            auth_required: true,
            github_login: true,
            client_artifacts_hosted: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let service = DefaultHostService::new(MockSystemRepository::new(expected.clone()));
        assert!(service.health().db_wired);
        assert_eq!(HostService::runtime(&service).expect("runtime"), expected);
    }
}

#[cfg(test)]
mod phase_one_tests;
