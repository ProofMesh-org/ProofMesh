//! Phase 1 read-only host repositories and Phase 2 `SKIP LOCKED` verifier queues.
mod account;
mod auth;
mod capacity;
mod cluster;
mod contribution;
mod goldbach;
mod metrics;
mod nodes;
mod patrol;
mod planner;
mod research_closeout;
mod research_closeout_ext;
mod rows;
mod tasks;
mod telemetry;
mod verifier_jobs;
mod verifier_workers;
use crate::{notify::QUEUE_NOTIFY_CHANNEL, DataError, PgPoolHandle, SystemRepository};
#[cfg(any(test, feature = "test-utils"))]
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
pub use research_closeout::ResearchCloseoutRepository;
pub use research_closeout_ext::ResearchCloseoutExtendedRepository;
use rows::DecodeRow;
use sqlx::{postgres::PgArguments, query::Query, PgConnection, Postgres};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
pub use tasks::TaskRepository;
pub use verifier_jobs::VerifierQueueRepository;
pub use verifier_workers::{
    HeartbeatResult, HeartbeatTransition, SelfcheckSnapshot, SelfcheckUpdate,
    VerificationJobContext, VerifierWorkerRepository,
};

#[cfg(any(test, feature = "test-utils"))]
pub(crate) use nodes::{
    is_awaiting_worker, is_caller_authorized_for_job, is_implicit_recoverable,
    is_resumable_failed_job, merge_settled_worker_verdict, NodeBudgetSnapshot, WorkerJobVerdict,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedRow<T> {
    pub(crate) ctid: String,
    pub(crate) xmin: String,
    pub(crate) bytes: i64,
    pub(crate) value: T,
}
impl<T> CachedRow<T> {
    pub(crate) fn matches(&self, ctid: &str, xmin: &str, bytes: i64) -> bool {
        self.ctid == ctid && self.xmin == xmin && self.bytes == bytes
    }
}

#[derive(Debug, Default)]
pub(crate) struct LiveReadCache {
    pub(crate) verifier_caps: Mutex<HashMap<String, CachedRow<String>>>,
    pub(crate) node_lines: Mutex<HashMap<String, CachedRow<usize>>>,
}

#[derive(Debug, Clone)]
pub struct PgRepositories {
    pub(crate) pool: PgPoolHandle,
    pub(crate) notify_channel: String,
    pub(crate) native_verification: bool,
    pub(crate) live_cache: Arc<LiveReadCache>,
}
impl PgRepositories {
    pub fn new(pool: PgPoolHandle) -> Self {
        Self {
            pool,
            notify_channel: QUEUE_NOTIFY_CHANNEL.to_string(),
            native_verification: false,
            live_cache: Arc::default(),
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
