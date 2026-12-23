//! Business-logic layer (`pm-service`) for ProofMesh Rust Host.
//!
//! Strictly free of HTTP framework (`axum`/`tower`/`http`) and SQL driver dependencies.
//! Orchestrates domain logic solely through repository traits exposed by `pm-data`.

pub mod account;
pub mod auth;
pub mod dispatch;
pub mod goldbach;
pub mod live;
pub mod mcp;
pub mod metrics;
pub mod planner;
pub mod presence;
#[cfg(test)]
mod presence_tests;
pub mod projects;
pub mod verifier;
pub mod workbench;
pub use account::web::{
    GitHubApiError, GitHubOAuthClient, GitHubProfile, GitHubWebApi, GitHubWebService, WebFlow,
};
pub use account::{
    AdminControlService, GitHubAccountService, PatTokenService, ProverInstanceService,
    SchemaMigrationService,
};
pub use auth::AuthService;
pub use live::LiveService;
pub use mcp::McpService;
pub use metrics::MetricsExportService;
pub use planner::{AdminSettingsService, PlannerWriteService, RuntimeSettingsService};
pub use workbench::WorkbenchService;

/// Composition for the Phase 1 read services. Production uses separate system metadata.
pub struct ServiceRegistry<R, S> {
    pub auth: AuthService<R>,
    pub live: LiveService<R, S>,
    pub workbench: WorkbenchService<R>,
    /// #726 Goldbach sync-health slice. `None` when the host did not wire a
    /// sync-health repository (mock registries); the router answers 503 then.
    pub sync_health: Option<std::sync::Arc<dyn pm_data::GoldbachSyncHealthRepository>>,
    /// #726 Goldbach reflux congestion slice. `None` when the host did not
    /// wire a reflux repository (mock registries); the router answers 503 then.
    pub reflux_congestion: Option<std::sync::Arc<dyn pm_data::RefluxCongestionRepository>>,
    /// #726 Goldbach task-breaker slice. `None` when the host did not wire
    /// a breaker repository (mock registries); the router answers 503 then.
    pub task_breaker: Option<std::sync::Arc<dyn pm_data::TaskBreakerRepository>>,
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

    /// Wires the #726 Goldbach sync-health slice. Kept separate from
    /// [`Self::new`] because `GoldbachSyncHealthRepository` is an independent
    /// trait from the registry's base repository bounds.
    pub fn with_sync_health(
        mut self,
        repo: std::sync::Arc<dyn pm_data::GoldbachSyncHealthRepository>,
    ) -> Self {
        self.sync_health = Some(repo);
        self
    }

    /// Wires the #726 Goldbach reflux congestion slice. Kept separate from
    /// [`Self::new`] because `RefluxCongestionRepository` is an independent
    /// trait from the registry's base repository bounds.
    pub fn with_reflux_congestion(
        mut self,
        repo: std::sync::Arc<dyn pm_data::RefluxCongestionRepository>,
    ) -> Self {
        self.reflux_congestion = Some(repo);
        self
    }

    /// Wires the #726 Goldbach task-breaker slice. Kept separate from
    /// [`Self::new`] because `TaskBreakerRepository` is an independent trait
    /// from the registry's base repository bounds.
    pub fn with_task_breaker(
        mut self,
        repo: std::sync::Arc<dyn pm_data::TaskBreakerRepository>,
    ) -> Self {
        self.task_breaker = Some(repo);
        self
    }

    pub fn with_verifier_pool(mut self, config: live::ExternalVerifierPoolConfig) -> Self {
        self.live = self.live.with_verifier_pool(config);
        self
    }

    pub fn with_trusted_verifier_stats(mut self, url: String, token: String) -> Self {
        self.live = self.live.with_trusted_verifier_stats(url, token);
        self
    }

    /// Share one in-memory presence tracker with MCP and live dashboard services (#1093).
    pub fn with_presence_tracker(
        mut self,
        tracker: std::sync::Arc<presence::PresenceTracker>,
    ) -> Self {
        self.live = self.live.with_presence_tracker(tracker);
        self
    }

    pub fn new(
        repo: R,
        system: S,
        credentials: auth::StaticTokenConfig,
        tiers: live::tiers::TierConfig,
    ) -> Self {
        let live = LiveService::new(repo.clone(), system, &credentials, tiers.clone());
        Self {
            auth: AuthService::new(repo.clone(), credentials),
            live,
            workbench: WorkbenchService::new(repo, tiers),
            sync_health: None,
            reflux_congestion: None,
            task_breaker: None,
        }
    }
}
use pm_data::SystemRepository;
use pm_domain::{DomainError, HealthStatus, RuntimeInfo};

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
            service.runtime(),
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
            public_dashboard: true,
            auth_required: true,
            github_login: true,
            endpoints: RuntimeEndpoints::default(),
        };
        let service = DefaultHostService::new(MockSystemRepository::new(expected.clone()));
        assert!(service.health().db_wired);
        assert_eq!(service.runtime().expect("runtime"), expected);
    }
}
