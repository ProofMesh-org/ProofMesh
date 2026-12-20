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
pub struct VerifierWorkerRecord {
    pub worker_id: String,
    pub trusted: bool,
    pub member_id: Option<String>,
    pub backend: String,
    pub worker_version: String,
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub capabilities_json: String,
    /// Derived from stored arrays, never supplied by a heartbeat JSON property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_inventory: Option<LiveInventoryCounts>,
    pub last_heartbeat_at: f64,
    pub memory_tier: String,
    pub available_memory_bytes: Option<i64>,
    pub hardware: Option<serde_json::Value>,
    pub hardware_at: Option<f64>,
    pub jobs_completed: i32,
    pub jobs_failed: i32,
    pub jobs_failed_env: i32,
    pub jobs_failed_resource: i32,
    pub jobs_failed_transport: i32,
    pub total_compile_ms: i64,
    pub cooldown_until: Option<f64>,
    pub manual_cooldown_until: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveInventoryCounts {
    pub modules: usize,
    pub l2_modules: usize,
    pub overlays: usize,
}

impl LiveInventoryCounts {
    pub fn from_capabilities(caps: &serde_json::Value) -> Self {
        let len = |field: &str| caps[field].as_array().map_or(0, Vec::len);
        Self {
            modules: len("modules"),
            l2_modules: len("l2_modules"),
            overlays: len("cached_overlays"),
        }
    }
}

impl VerifierWorkerRecord {
    pub fn inventory_counts(&self, caps: &serde_json::Value) -> LiveInventoryCounts {
        self.live_inventory
            .unwrap_or_else(|| LiveInventoryCounts::from_capabilities(caps))
    }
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
    pub open_nodes: i64,
    pub leased_nodes: i64,
    pub verified_leaves: i64,
    pub total_leaves: i64,
    pub needs_replan_nodes: i64,
    pub paused_count: i64,
    pub pending_replan_proposals: i64,
    pub recent_activity_at: Option<f64>,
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
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub merged_source: Option<String>,
    pub merge_error: Option<String>,
    pub merge_version: i32,
    pub allowed_imports: Vec<String>,
    pub trusted_module_versions: String,
    pub shared_prelude: String,
    pub overlay_pins: String,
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

/// One dispatch-eligible task for the queue projection (#416 E dispatch):
/// the retired `_dispatch_candidates` task row, with the gateway markers the
/// old loop read from task_notes carried as EXISTS flags.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DispatchTaskRow {
    pub task_id: String,
    pub module_name: String,
    pub owner_planner: Option<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub overlay_pins: String,
    pub trusted_module_versions: String,
    pub gateway_created: bool,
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
    pub shared_children: Vec<String>,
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
    pub created_at: f64,
    pub last_used_at: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubPolicyRecord {
    pub enforced: bool,
    pub legacy_deadline: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubMemberRecord {
    pub github_id: i64,
    pub login: String,
    pub member_id: String,
    pub roles: Vec<String>,
    pub joined_at: f64,
    pub legacy_blocked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubSessionRecord {
    pub github_id: i64,
    pub login: String,
    pub expires_at: f64,
    pub member: Option<GitHubMemberRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GitHubDeviceRecord {
    pub id: i64,
    pub github_id: i64,
    pub name: String,
    pub role: String,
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
    pub job_counts: std::collections::BTreeMap<String, i64>,
    pub oldest_queued_at: Option<f64>,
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
    pub capacity: crate::LiveCapacityRaw,
    #[serde(default)]
    pub telemetry: crate::QueueTelemetry,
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
    pub verifiers: Vec<VerifierWorkerRecord>,
    pub recent_verifications: Vec<RecentVerificationRecord>,
    pub recent_completions: Vec<RecentCompletionRecord>,
}

/// Bounded projection backing `GET /api/verifiers` (#1003).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VerifierPoolRaw {
    pub workers: Vec<VerifierWorkerRecord>,
    pub job_counts: std::collections::BTreeMap<String, i64>,
    pub oldest_queued_at: Option<f64>,
    pub capacity: crate::LiveCapacityRaw,
    pub telemetry: crate::QueueTelemetry,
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
