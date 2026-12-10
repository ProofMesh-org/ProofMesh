//! Service boundaries consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route and Phase 2 verifier/metrics route is expressed here as
//! an object-safe trait implemented in the composition root (`pm-host`).

use async_trait::async_trait;
use pm_domain::{
    ClaimBuildInput, ClaimCertificateInput, ClaimJobInput, ClaimedCertificateJob,
    ClaimedModuleBuildJob, ClaimedVerificationJob, ClassifiedOutcome,
    CompleteCertificateJobRequest, CompleteJobInput, CompleteModuleBuildJobRequest, DomainError,
    RuntimeInfo, SetWorkerCooldownInput, TaskQuery, WorkerCaller, WorkerHealthEventRecord,
    WorkerHeartbeatInput, WorkerHeartbeatResponse,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use serde_json::Value;

/// Read-only service surface behind the Phase 1 routes and `/metrics` authorization.
#[async_trait]
pub trait ReadService: Send + Sync {
    /// Runtime metadata, used by `GET /api/runtime`.
    fn runtime(&self) -> Result<RuntimeInfo, DomainError>;

    /// Resolves credentials and enforces the route's access policy.
    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    /// Authenticated health payload for `GET /api/health`.
    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError>;

    /// Model tier catalogue for `GET /api/models/tiers`.
    fn model_tiers(&self, auth: &AuthContext, model_id: Option<&str>)
        -> Result<Value, DomainError>;

    /// Dashboard snapshot for `GET /api/cluster/live`.
    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError>;

    /// Broadcast feed for `GET /api/site-notices`.
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;
}

/// Prometheus metrics exposition boundary consumed by `GET /metrics`.
#[async_trait]
pub trait MetricsService: Send + Sync {
    async fn render_metrics(&self, now: f64) -> Result<String, DomainError>;
}

/// Phase 2 Verifier control-plane boundary consumed by `/api/verifiers/*` and
/// `/api/admin/verifiers/*`.
#[async_trait]
pub trait VerifierControlService: Send + Sync {
    /// Strict credential resolution for verifier and admin control endpoints.
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    async fn record_heartbeat(
        &self,
        caller: &WorkerCaller,
        input: &WorkerHeartbeatInput,
        now: f64,
    ) -> Result<WorkerHeartbeatResponse, DomainError>;

    async fn claim_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimJobInput,
        now: f64,
    ) -> Result<Option<ClaimedVerificationJob>, DomainError>;

    async fn heartbeat_verification_job(
        &self,
        caller: &WorkerCaller,
        job_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &CompleteJobInput,
        now: f64,
    ) -> Result<ClassifiedOutcome, DomainError>;

    async fn claim_module_build_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimBuildInput,
        now: f64,
    ) -> Result<Option<ClaimedModuleBuildJob>, DomainError>;

    async fn heartbeat_module_build_job(
        &self,
        caller: &WorkerCaller,
        build_key: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_module_build_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DomainError>;

    async fn claim_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimCertificateInput,
        now: f64,
    ) -> Result<Option<ClaimedCertificateJob>, DomainError>;

    async fn heartbeat_certificate_job(
        &self,
        caller: &WorkerCaller,
        task_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_certificate_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteCertificateJobRequest,
    ) -> Result<(), DomainError>;

    async fn set_worker_cooldown(
        &self,
        caller: &WorkerCaller,
        input: &SetWorkerCooldownInput,
        now: f64,
    ) -> Result<WorkerHealthEventRecord, DomainError>;

    async fn list_health_events(
        &self,
        caller: &WorkerCaller,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DomainError>;

    /// Optional wakeup channel fed by PostgreSQL `LISTEN/NOTIFY` for long-poll claims.
    fn subscribe_queue_events(&self) -> Option<tokio::sync::broadcast::Receiver<()>> {
        None
    }
}
