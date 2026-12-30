use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceState {
    pub enabled: bool,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SchedulePolicyRecord {
    pub generation: i64,
    pub mode: String,
    pub task_id: Option<String>,
    pub deadline: Option<f64>,
    pub body: Option<String>,
    pub starts_at: Option<f64>,
    pub expires_at: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeFeedQuery {
    pub audience: String,
    pub after_id: i64,
    pub public_only: bool,
    pub unread_only: bool,
    pub member: Option<String>,
    pub latest: bool,
    /// When true, agent notice reads record `global_receipts` delivery rows.
    /// HTTP `GET /api/notices` keeps this `false` (strictly read-only); MCP
    /// `POST /mcp` (`list_global_notices` / `prover_broadcasts`) sets `true`.
    #[serde(default)]
    pub record_delivery: bool,
}

impl Default for NoticeFeedQuery {
    fn default() -> Self {
        Self {
            audience: "human".into(),
            after_id: 0,
            public_only: false,
            unread_only: false,
            member: None,
            latest: true,
            record_delivery: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteNoticeRecord {
    pub id: i64,
    pub publisher: String,
    pub request_key: String,
    pub audience: String,
    pub body: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub created_at: f64,
    pub starts_at: f64,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemberPresenceRecord {
    pub member_key: String,
    pub role: String,
    pub roles: Vec<String>,
    pub harness: String,
    pub model_id: String,
    pub last_seen_at: f64,
    pub last_action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveLeaseRecord {
    pub node_id: String,
    pub task_id: String,
    pub claimed_by: Option<String>,
    pub model_id: String,
    pub model_family: Option<String>,
    pub harness: Option<String>,
    pub lease_expires_at: f64,
    pub lease_epoch: i32,
    pub member_key: Option<String>,
    pub last_seen_at: Option<f64>,
    pub last_action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecentVerificationRecord {
    pub run_id: i64,
    pub node_id: String,
    pub task_id: String,
    pub tier: String,
    pub backend: String,
    pub ok: bool,
    pub guard_ok: bool,
    pub duration_ms: i64,
    pub peak_rss_mb: Option<f64>,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecentCompletionRecord {
    pub node_id: String,
    pub task_id: String,
    pub member_key: String,
    pub outcome: String,
    pub model_id: String,
    pub harness: String,
    pub ended_at: Option<f64>,
    pub active_seconds: f64,
    pub reported_total_tokens: u128,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterTotalsRecord {
    #[serde(default)]
    pub tasks_total: i64,
    pub tasks_merged: i64,
    pub verification_runs: i64,
    pub verification_runs_passed: i64,
    pub verification_ms_total: f64,
    pub active_seconds_total: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskListFilter {
    pub managed_member: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskSummaryRecord {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
    pub pause_reason: Option<String>,
    pub open_nodes: i64,
    pub leased_nodes: i64,
    pub verified_leaves: i64,
    pub total_leaves: i64,
    pub needs_replan_nodes: i64,
    pub paused_count: i64,
    pub pending_replan_proposals: i64,
    pub recent_activity_at: Option<f64>,
}

fn default_merge_mode() -> String {
    crate::MERGE_MODE_SINGLE_FILE.to_owned()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
    pub pause_reason: Option<String>,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub merged_source: Option<String>,
    #[serde(default = "default_merge_mode")]
    pub merge_mode: String,
    #[serde(default)]
    pub merged_manifest_json: Option<String>,
    pub merge_error: Option<String>,
    pub merge_version: i32,
    pub allowed_imports: Vec<String>,
    pub trusted_module_versions: String,
    pub shared_prelude: String,
    pub overlay_pins: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeDetailRecord {
    #[serde(default)]
    pub statement: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub task_id: String,
    pub node_id: String,
    pub version: i32,
    pub status: String,
    pub planner_guidance: String,
    pub pause_reason: String,
    pub pause_category: String,
    pub imports: Vec<String>,
    pub verified_body: Option<String>,
    pub verified_helpers: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeSummaryRecord {
    /// Internal projection for deciding whether this node is a leaf.
    #[serde(skip)]
    pub has_active_shared_children: bool,
    pub task_id: String,
    pub node_id: String,
    pub parent_node_id: Option<String>,
    pub statement: String,
    pub imports: Vec<String>,
    pub depends_on: Vec<String>,
    pub version: i32,
    pub status: String,
    pub dispatch_paused: bool,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub claimed_by: Option<String>,
    pub model_id: String,
    pub model_family: Option<String>,
    pub harness: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub lease_epoch: i32,
    pub seq: i64,
}

/// One dispatch-eligible task for the queue projection (#416 E dispatch).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DispatchTaskRow {
    pub task_id: String,
    pub module_name: String,
    pub owner_planner: Option<String>,
    pub priority: i32,
    pub tags: Vec<String>,
}

/// One node of a dispatch task, with queue-preview status semantics (an
/// expired, unreclaimed lease reads as OPEN — retired READ_NODE_STATUS) and
/// the ranking inputs the retired `_dispatch_candidates` node loop needs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DispatchNodeRow {
    pub seq: i64,
    pub node_id: String,
    pub parent_node_id: Option<String>,
    pub status: String,
    pub imports: Vec<String>,
    pub lease_expires_at: Option<f64>,
    pub depends_on: Vec<String>,
    pub has_assembly_body: bool,
    pub first_false_family: Option<String>,
    pub first_false_version: Option<i32>,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub version: i32,
    pub dispatch_paused: bool,
    pub has_checkpoint: bool,
    /// Claims only test child presence. Previews carry the ordered IDs below.
    #[serde(default)]
    pub has_unlisted_shared_children: bool,
    pub shared_children: Vec<String>,
}

impl DispatchNodeRow {
    pub fn has_active_shared_children(&self) -> bool {
        self.has_unlisted_shared_children || !self.shared_children.is_empty()
    }
}

/// One skeleton-hole receipt of a task (#416 E dispatch): the retired
/// `_higher_tier_skeleton_holes` reads `$.holes` / `$.author_tier` from the
/// submit_skeleton receipt of the earliest decomposing session per node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkeletonHoleReceipt {
    pub author_tier: Option<String>,
    pub model_id: String,
    pub member_key: String,
    pub holes: serde_json::Value,
}

/// Batched narrow rows used to build dispatch candidates without per-task transactions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DispatchReadBatch {
    pub nodes: std::collections::BTreeMap<String, Vec<DispatchNodeRow>>,
    pub failures: std::collections::BTreeMap<String, Vec<TaskFailureClassRecord>>,
    pub cache_families: std::collections::BTreeMap<String, Vec<(String, String)>>,
    pub holes: std::collections::BTreeMap<String, Vec<SkeletonHoleReceipt>>,
}

/// Current-version failure evidence for one class on one open node.
/// Aggregates contain no participant-authored diagnostics or identities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFailureClassRecord {
    pub node_id: String,
    pub failure_class: String,
    pub count: i64,
    pub latest_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemberTokenRecord {
    pub token_id: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub label: String,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub last_used_at: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubMemberRecord {
    pub github_id: i64,
    pub login: String,
    pub member_id: String,
    pub roles: Vec<String>,
    pub joined_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubSessionRecord {
    pub github_id: i64,
    pub login: String,
    pub expires_at: f64,
    pub member: Option<GitHubMemberRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProverInstanceRecord {
    pub member_id: String,
    pub slot: i32,
    pub agent_id: String,
    pub enabled: bool,
    pub issuer_hash: Option<String>,
    pub last_seen_at: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveUsage {
    pub proof_tokens: u128,
    pub exploration_tokens: u128,
    pub input_tokens: u128,
    pub output_tokens: u128,
    pub notes_count: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterLiveRaw {
    /// Effective node rows for tasks with a dispatchable frontier, from this snapshot.
    #[serde(default)]
    pub task_nodes: std::collections::BTreeMap<String, Vec<NodeSummaryRecord>>,
    /// Current-version failure classes, included only in the private projection.
    #[serde(default)]
    pub task_failures: std::collections::BTreeMap<String, Vec<TaskFailureClassRecord>>,
    #[serde(default)]
    pub contributions: crate::ContributionInputs,
    #[serde(default)]
    pub recent_notes: Vec<crate::TaskNote>,
    pub researchers: Vec<String>,
    pub usage: LiveUsage,
    pub maintenance: MaintenanceState,
    pub schedule: SchedulePolicyRecord,
    pub tasks: Vec<TaskSummaryRecord>,
    pub totals: ClusterTotalsRecord,
    pub presence: Vec<MemberPresenceRecord>,
    pub active_leases: Vec<ActiveLeaseRecord>,
    pub recent_verifications: Vec<RecentVerificationRecord>,
    pub recent_completions: Vec<RecentCompletionRecord>,
}

impl ClusterLiveRaw {
    /// Total task count: prefers materialized `tasks.len()` when task summaries
    /// were loaded (preserving mocks and full projections), otherwise falls
    /// back to the lightweight `totals.tasks_total` count.
    pub fn tasks_total(&self) -> usize {
        if !self.tasks.is_empty() {
            self.tasks.len()
        } else {
            usize::try_from(self.totals.tasks_total.max(0)).unwrap_or(0)
        }
    }
}

/// Notice row with delivery/acknowledgement counters for `GET /api/admin/overview` (#1003).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BroadcastNoticeOverview {
    pub id: i64,
    pub publisher: String,
    pub request_key: String,
    pub audience: String,
    pub body: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub created_at: f64,
    pub starts_at: f64,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
    pub revoked_at: Option<f64>,
    pub revoked_by: Option<String>,
    pub delivered: i64,
    pub acknowledged: i64,
}

/// Active lease entry across proof/exploration/verifier queues for `GET /api/admin/overview`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BroadcastLeaseRecord {
    pub queue: String,
    pub holder: String,
    pub expires_at: f64,
}

/// Bounded broadcast/schedule/lease overview matching `proofmesh/broadcasts.py::overview`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BroadcastOverviewRaw {
    pub schedule: SchedulePolicyRecord,
    pub notices: Vec<BroadcastNoticeOverview>,
    pub leases: Vec<BroadcastLeaseRecord>,
}
