//! Phase 1 read-only host repositories and Phase 2 `SKIP LOCKED` verifier queues.
mod account;
mod auth;
mod capacity;
mod cluster;
mod contribution;
mod goldbach;
mod live_cache;
mod metrics;
mod nodes;
mod patrol;
mod planner;
mod projects;
mod rows;
mod tasks;
mod telemetry;
mod verifier_jobs;
mod verifier_workers;
use crate::{notify::QUEUE_NOTIFY_CHANNEL, DataError, PgPoolHandle, SystemRepository};
pub(crate) use account::binding_roles;
pub use account::{AccountAdminRepository, SchemaMigrationRepository};
pub use auth::AuthRepository;
pub use cluster::ClusterRepository;
pub use goldbach::{
    GoldbachCandidate, GoldbachCertificateRow, GoldbachCreditRow, GoldbachEvidenceRepository,
    GoldbachModuleManifest, GoldbachReadRepository, GoldbachTaskSnapshot,
};
pub use metrics::MetricsRepository;
pub use nodes::{McpProverRepository, McpReadRepository, NodeWriteRepository};
pub use patrol::PatrolRepository;
pub use planner::{PlannerWriteRepository, RuntimeSettingsRepository};
use pm_domain::*;
pub use projects::ProjectRepository;
use rows::DecodeRow;
use sqlx::{postgres::PgArguments, query::Query, PgConnection, Postgres};
pub use tasks::TaskRepository;
pub use verifier_jobs::{CompletionDisposition, VerificationReport, VerifierQueueRepository};
pub use verifier_workers::{
    HeartbeatResult, HeartbeatTransition, SelfcheckSnapshot, SelfcheckUpdate,
    VerificationJobContext, VerifierWorkerRepository,
};

pub(crate) use nodes::{
    is_awaiting_worker, is_caller_authorized_for_job, is_implicit_recoverable,
    is_resumable_failed_job, merge_settled_worker_verdict, NodeBudgetSnapshot, WorkerJobVerdict,
};

#[derive(Debug, Clone)]
pub struct PgRepositories {
    pub(crate) pool: PgPoolHandle,
    pub(crate) notify_channel: String,
    pub(crate) native_verification: bool,
    live_cache: std::sync::Arc<live_cache::LiveCache>,
}
impl PgRepositories {
    pub fn new(pool: PgPoolHandle) -> Self {
        Self {
            pool,
            notify_channel: QUEUE_NOTIFY_CHANNEL.to_string(),
            native_verification: false,
            live_cache: Default::default(),
        }
    }
    pub fn with_native_verification(mut self, enabled: bool) -> Self {
        self.native_verification = enabled;
        self
    }
    pub fn with_notify_channel(mut self, channel: impl Into<String>) -> Self {
        self.notify_channel = channel.into();
        self
    }
}

#[derive(Debug, Clone)]
pub struct PgSystemRepository {
    info: RuntimeInfo,
    pool: PgPoolHandle,
}
impl PgSystemRepository {
    pub fn new(pool: PgPoolHandle, info: RuntimeInfo) -> Self {
        Self { info, pool }
    }
    pub async fn health_check(&self) -> Result<(), DataError> {
        self.pool.health_check().await
    }
}
impl SystemRepository for PgSystemRepository {
    fn is_wired(&self) -> bool {
        true
    }
    fn runtime_info(&self) -> Result<RuntimeInfo, DataError> {
        Ok(self.info.clone())
    }
}

type PgQuery<'a> = Query<'a, Postgres, PgArguments>;
async fn list<T: DecodeRow>(
    db: &mut PgConnection,
    query: PgQuery<'_>,
) -> Result<Vec<T>, DataError> {
    query.fetch_all(db).await?.iter().map(T::decode).collect()
}
async fn optional<T: DecodeRow>(
    db: &mut PgConnection,
    query: PgQuery<'_>,
) -> Result<Option<T>, DataError> {
    query
        .fetch_optional(db)
        .await?
        .as_ref()
        .map(T::decode)
        .transpose()
}
pub(crate) fn schedule(latest: Option<&SiteNoticeRecord>, now: f64) -> SchedulePolicyRecord {
    let mut policy = SchedulePolicyRecord {
        mode: "normal".into(),
        ..Default::default()
    };
    if let Some(n) = latest {
        policy.generation = n.id;
        policy.starts_at = Some(n.starts_at);
        policy.expires_at = n.expires_at;
        if !n.expires_at.is_some_and(|end| end <= now) {
            policy.mode = n.action.clone();
            policy.body = Some(n.body.clone());
            policy.deadline = n.deadline;
            policy.task_id = n.task_id.clone();
        }
    }
    policy
}
