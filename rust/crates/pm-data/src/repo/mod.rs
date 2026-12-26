//! Phase 1 read-only host repositories and proof-graph storage.
mod account;
mod auth;
mod cluster;
mod contribution;
mod external_verifier;
mod live_cache;
mod merge;
pub use merge::{MergeLockGuard, MergeNode, MergeRetryRecord, MergeTask, MergeTaskRepository};
mod nodes;
mod planner;
mod projects;
mod rows;
mod tasks;
mod telemetry;
use crate::{notify::QUEUE_NOTIFY_CHANNEL, DataError, PgPoolHandle, SystemRepository};
pub use account::{AccountAdminRepository, SchemaMigrationRepository};
pub use auth::AuthRepository;
pub use cluster::ClusterRepository;
pub use external_verifier::ExternalVerifierRepository;
/// Service policy evaluated against the locked node's task receipts for C/U claims.
pub type SkeletonEligibility<'a> = dyn Fn(&SkeletonHoleReceipt) -> bool + Send + Sync + 'a;

pub use nodes::{McpProverRepository, McpReadRepository, NodeWriteRepository};
pub use planner::{PlannerWriteRepository, RuntimeSettingsRepository};
use pm_domain::*;
pub use projects::{ProjectRepository, ProjectRunnerPreflight};
use rows::DecodeRow;
use sqlx::{postgres::PgArguments, query::Query, PgConnection, Postgres};
pub use tasks::{TaskCreditRow, TaskRepository};

#[derive(Debug, Clone)]
pub struct PgRepositories {
    pub(crate) pool: PgPoolHandle,
    pub(crate) notify_channel: String,
    live_cache: std::sync::Arc<live_cache::LiveCache>,
    runner_preflight: Option<std::sync::Arc<dyn ProjectRunnerPreflight>>,
    claim_drain: Option<std::sync::Arc<dyn ClaimDrain>>,
}
impl PgRepositories {
    pub fn new(pool: PgPoolHandle) -> Self {
        Self {
            pool,
            notify_channel: QUEUE_NOTIFY_CHANNEL.to_string(),
            live_cache: Default::default(),
            runner_preflight: None,
            claim_drain: None,
        }
    }
    pub fn with_notify_channel(mut self, channel: impl Into<String>) -> Self {
        self.notify_channel = channel.into();
        self
    }

    pub fn with_runner_preflight(mut self, policy: impl ProjectRunnerPreflight + 'static) -> Self {
        self.runner_preflight = Some(std::sync::Arc::new(policy));
        self
    }

    pub fn with_claim_drain(mut self, drain: Option<std::sync::Arc<dyn ClaimDrain>>) -> Self {
        self.claim_drain = drain;
        self
    }

    fn draining(&self) -> bool {
        self.claim_drain.as_ref().is_some_and(|gate| gate.active())
    }

    fn check_claim_admission(&self) -> Result<(), DataError> {
        if self.draining() {
            return Err(DataError::Conflict("host_draining".into()));
        }
        Ok(())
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
