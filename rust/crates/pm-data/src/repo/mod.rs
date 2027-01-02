//! Phase 1 read-only host repositories and proof-graph storage.
mod account;
mod auth;
mod cluster;
mod contribution;
mod external_verifier;
mod formal_compute;
mod fragment_usage;
mod live_cache;
mod merge;
pub use merge::{
    MergeLockGuard, MergeNode, MergeRetryRecord, MergeTask, MergeTaskRepository,
    MultiMergeRepository, MultiMergeTopologySnapshot, MULTI_MERGE_EXPORT_FORMAT_VERSION,
};
mod nodes;
mod olean;
pub use olean::{OleanRecord, OleanRepository};
mod planner;
mod planner_flow;
mod points_outbox;
mod points_quotes;
mod projects;
pub use points_outbox::{PendingPointsClaim, PointsRepository};
pub use points_quotes::PointConfirmedLeaseQuoteTarget;
mod rows;
mod split_switches;
use split_switches::split_switches;
mod task_tree;
mod tasks;
mod telemetry;
use crate::{notify::QUEUE_NOTIFY_CHANNEL, DataError, PgPoolHandle, SystemRepository};
pub use account::{AccountAdminRepository, SchemaMigrationRepository};
pub use auth::{AuthRepository, MemberTokenLookup};
pub use cluster::ClusterRepository;
pub use external_verifier::{
    ExternalJobRetention, ExternalVerifierFollowup, ExternalVerifierRepository,
};
pub use formal_compute::{FormalComputeRepository, FORMAL_RECEIPT_MISMATCH};
/// Service policy evaluated against the locked node's task receipts for C/U claims.
pub type SkeletonEligibility<'a> = dyn Fn(&SkeletonHoleReceipt) -> bool + Send + Sync + 'a;

pub(crate) use nodes::first_proof_settle;
pub use nodes::{McpProverRepository, McpReadRepository, NodeWriteRepository};
pub use planner::{planner_quota, PlannerWriteRepository, RuntimeSettingsRepository};
pub use planner_flow::PlannerFlowRepository;
use pm_domain::*;
pub use projects::{ProjectRepository, ProjectRunnerPreflight};
use rows::DecodeRow;
use sqlx::{postgres::PgArguments, query::Query, PgConnection, Postgres};
pub use task_tree::{TreeContext, TreeCursor, TreeNode, TreeOverview};
pub use tasks::{
    compute_pill_counts, CatalogPillCounts, TaskCatalogueRows, TaskCreditRow, TaskRepository,
};

#[derive(Debug, Clone)]
pub struct PgRepositories {
    pub(crate) pool: PgPoolHandle,
    pub(crate) notify_channel: String,
    lease_reclaim_cooldown_secs: u32,
    pmev_max_member_large_inflight: i64,
    pmev_max_global_dag_inflight: i64,
    points_startup_mode: Option<&'static str>,
    live_cache: std::sync::Arc<live_cache::LiveCache>,
    runner_preflight: Option<std::sync::Arc<dyn ProjectRunnerPreflight>>,
}
impl PgRepositories {
    pub fn new(pool: PgPoolHandle) -> Self {
        let read_connections = pool
            .read_pool()
            .unwrap_or_else(|| pool.pool())
            .options()
            .get_max_connections();
        let member_limit = std::env::var("PROOFMESH_PMEV_MAX_MEMBER_LARGE_INFLIGHT")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|&v| v >= 0)
            .unwrap_or(DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT);
        let global_dag_limit = std::env::var("PROOFMESH_PMEV_MAX_GLOBAL_DAG_INFLIGHT")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|&v| v >= 0)
            .unwrap_or(DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT);
        Self {
            pool,
            notify_channel: QUEUE_NOTIFY_CHANNEL.to_string(),
            lease_reclaim_cooldown_secs: 0,
            pmev_max_member_large_inflight: member_limit,
            pmev_max_global_dag_inflight: global_dag_limit,
            points_startup_mode: None,
            live_cache: std::sync::Arc::new(live_cache::LiveCache::new(read_connections)),
            runner_preflight: None,
        }
    }
    pub fn with_pmev_inflight_limits(
        mut self,
        max_member_large_inflight: i64,
        max_global_dag_inflight: i64,
    ) -> Self {
        self.pmev_max_member_large_inflight = max_member_large_inflight.max(0);
        self.pmev_max_global_dag_inflight = max_global_dag_inflight.max(0);
        self
    }

    pub(crate) fn pmev_inflight_limits(&self) -> (i64, i64) {
        (
            self.pmev_max_member_large_inflight,
            self.pmev_max_global_dag_inflight,
        )
    }
    pub fn with_points_startup_mode(mut self, mode: &'static str) -> Self {
        self.points_startup_mode = Some(mode);
        self
    }

    pub(crate) fn points_startup_mode(&self) -> &'static str {
        self.points_startup_mode.unwrap_or("legacy")
    }

    pub(crate) fn points_writer_configured(&self) -> bool {
        self.points_startup_mode.is_some()
    }

    pub fn with_notify_channel(mut self, channel: impl Into<String>) -> Self {
        self.notify_channel = channel.into();
        self
    }

    /// Host supplies its configured window. Standalone repository users keep
    /// the original unrestricted behaviour until they opt in.
    pub fn with_lease_reclaim_cooldown(mut self, seconds: u32) -> Self {
        self.lease_reclaim_cooldown_secs = seconds;
        self
    }

    pub fn with_runner_preflight(mut self, policy: impl ProjectRunnerPreflight + 'static) -> Self {
        self.runner_preflight = Some(std::sync::Arc::new(policy));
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
