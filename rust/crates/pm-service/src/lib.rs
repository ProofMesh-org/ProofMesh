//! Business-logic layer (`pm-service`) for ProofMesh Rust Host.
//!
//! Strictly free of HTTP framework (`axum`/`tower`/`http`) and SQL driver dependencies.
//! Orchestrates domain logic solely through repository traits exposed by `pm-data`.

//! Reflector, exploration, the Goldbach gateway, administrative mutations, claim,
//! submission and replan state machines, and MCP writes remain in the Python Host
//! via pm-host fallback until Phase 2.

pub mod account;
pub mod auth;
pub mod dispatch;
pub mod goldbach;
pub mod live;
pub mod mcp;
pub mod patrol;
pub mod planner;
pub mod verifier;
pub mod workbench;
pub use account::device::{
    available_roles, enrollment_token, GitHubApiError, GitHubDeviceApi, GitHubDeviceAppConfig,
    GitHubDeviceFlowService, GitHubDeviceHttpClient, GitHubProfile, GitHubTokenExchange,
};
pub use account::{
    AdminControlService, GitHubAccountService, InviteTokenService, ProverInstanceService,
    SchemaMigrationService,
};
pub use auth::AuthService;
pub use live::LiveService;
pub use mcp::McpService;
pub use patrol::{run_result_patrol, PatrolRunReport, PatrolStatusUpgrade};
pub use planner::{AdminSettingsService, PlannerWriteService, RuntimeSettingsService};
pub use verifier::VerifierService;
pub use workbench::WorkbenchService;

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
        let live = LiveService::new(repo.clone(), system, &credentials, tiers.clone());
        Self {
            auth: AuthService::new(repo.clone(), credentials),
            live,
            workbench: WorkbenchService::new(repo, tiers),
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

#[cfg(test)]
mod phase_one_tests;
