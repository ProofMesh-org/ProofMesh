//! Business-logic layer (`pm-service`) for ProofMesh Rust Host.
//!
//! Strictly free of HTTP framework (`axum`/`tower`/`http`) and SQL driver dependencies.
//! Orchestrates domain logic solely through repository traits exposed by `pm-data`.

pub mod account;
pub mod archive;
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
pub use archive::EventOutboxService;
pub use auth::AuthService;
pub use goldbach::{RefluxCongestionService, SyncHealthService, TaskBreakerService};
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
    /// #726 Goldbach sync-health slice. `None` when disabled by capabilities or
    /// unwired; the router answers 404/503 accordingly.
    pub sync_health: Option<std::sync::Arc<SyncHealthService>>,
    /// #726 Goldbach reflux congestion slice. `None` when disabled by
    /// capabilities or unwired; the router answers 404/503 accordingly.
    pub reflux_congestion: Option<std::sync::Arc<RefluxCongestionService>>,
    /// #726 Goldbach task-breaker slice. `None` when disabled by capabilities
    /// or unwired; the router answers 404/503 accordingly.
    pub task_breaker: Option<std::sync::Arc<TaskBreakerService>>,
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

    /// Wires the #726 Goldbach sync-health service slice.
    pub fn with_sync_health(mut self, service: std::sync::Arc<SyncHealthService>) -> Self {
        self.sync_health = Some(service);
        self
    }

    /// Wires the #726 Goldbach reflux congestion service slice.
    pub fn with_reflux_congestion(
        mut self,
        service: std::sync::Arc<RefluxCongestionService>,
    ) -> Self {
        self.reflux_congestion = Some(service);
        self
    }

    /// Wires the #726 Goldbach task-breaker service slice.
    pub fn with_task_breaker(mut self, service: std::sync::Arc<TaskBreakerService>) -> Self {
        self.task_breaker = Some(service);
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
use pm_domain::{DomainError, RuntimeInfo};

/// Control-plane service boundary consumed by `pm-router`.
pub trait HostService: Send + Sync {
    fn is_wired(&self) -> bool;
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
    fn is_wired(&self) -> bool {
        self.repo.is_wired()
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
        assert!(!service.is_wired());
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
        assert!(service.is_wired());
        assert_eq!(service.runtime().expect("runtime"), expected);
    }

    #[derive(Clone)]
    struct StubRegistryRepo;

    #[async_trait::async_trait]
    impl pm_data::AuthRepository for StubRegistryRepo {
        async fn member_token(
            &self,
            _token_hash: &str,
            _now: f64,
        ) -> Result<Option<pm_domain::MemberTokenRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn github_member(
            &self,
            _member_id: &str,
        ) -> Result<Option<pm_domain::GitHubMemberRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn github_session(
            &self,
            _session_hash: &str,
            _now: f64,
        ) -> Result<Option<pm_domain::GitHubSessionRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn prover_instance(
            &self,
            _session_hash: &str,
        ) -> Result<Option<pm_domain::ProverInstanceRecord>, pm_data::DataError> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl pm_data::TaskRepository for StubRegistryRepo {
        async fn task_summaries(
            &self,
            _now: f64,
            _filter: &pm_domain::TaskListFilter,
        ) -> Result<Vec<pm_domain::TaskSummaryRecord>, pm_data::DataError> {
            Ok(Vec::new())
        }
        async fn get_task(
            &self,
            _task_id: &str,
        ) -> Result<Option<pm_domain::TaskRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn task_failure_history(
            &self,
            _task_id: &str,
            _now: f64,
        ) -> Result<Vec<pm_domain::TaskFailureClassRecord>, pm_data::DataError> {
            Ok(Vec::new())
        }
        async fn list_task_nodes(
            &self,
            _task_id: &str,
            _now: f64,
        ) -> Result<Vec<pm_domain::NodeSummaryRecord>, pm_data::DataError> {
            Ok(Vec::new())
        }
        async fn list_task_notes(
            &self,
            _task_id: &str,
            _limit: i64,
            _since_id: Option<i64>,
            _kind: Option<&str>,
            _node_id: Option<&str>,
        ) -> Result<(Vec<pm_domain::TaskNote>, i64), pm_data::DataError> {
            Ok((Vec::new(), 0))
        }
        async fn note_node_task(
            &self,
            _node_id: &str,
        ) -> Result<Option<String>, pm_data::DataError> {
            Ok(None)
        }
    }

    #[test]
    fn service_registry_defaults_goldbach_ops_services_to_none() {
        let registry = ServiceRegistry::new(
            StubRegistryRepo,
            UnwiredRepository,
            crate::auth::StaticTokenConfig::default(),
            crate::live::tiers::TierConfig::default(),
        );
        assert!(registry.sync_health.is_none());
        assert!(registry.reflux_congestion.is_none());
        assert!(registry.task_breaker.is_none());
    }
}
