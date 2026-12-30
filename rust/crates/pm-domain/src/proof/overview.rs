use super::TaskNoteRecord;
use serde::{Deserialize, Serialize};

/// Node projection used by `get_task_overview`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OverviewNodeRecord {
    pub node_id: String,
    pub parent_node_id: Option<String>,
    pub status: String,
    pub statement: String,
    pub imports: Vec<String>,
    pub depends_on: Vec<String>,
    pub version: i32,
    pub replan_count: i32,
    pub dispatch_paused: bool,
    pub pause_reason: String,
    pub pause_category: String,
    pub has_glue: bool,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub contributor: Option<String>,
    pub model_id: String,
    pub model_family: Option<String>,
    pub harness: Option<String>,
    pub harness_version: String,
    pub planner_guidance: String,
    pub hypothesis_changes: Option<String>,
    pub has_assembly_body: bool,
    /// Raw proof and helper bytes selected by this node's current status.
    #[serde(skip)]
    pub assembly_fragment_bytes: i64,
    /// Helper portion of assembly_fragment_bytes, for opt-in capacity previews.
    #[serde(skip)]
    pub assembly_helper_bytes: i64,
}

/// Exploration settings & pending decision count for `get_task_overview`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverviewExplorationSettings {
    pub enabled: bool,
    pub max_active: i32,
    pub draft_limit: i32,
    pub drafts_used: i32,
    pub pending_decisions: i64,
}

/// Failure aggregate row used by `get_task_overview`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OverviewFailureAggregateRecord {
    pub aggregate_id: i64,
    pub node_version: i32,
    pub failure_class: String,
    pub prerequisite: String,
    pub status: String,
    pub failure_count: i32,
    pub streak_count: i32,
    pub member_keys: Vec<String>,
    pub node_ids: Vec<String>,
    pub paused_node_ids: Vec<String>,
    pub pause_threshold: i32,
    pub last_failure_id: Option<i64>,
    pub created_at: f64,
    pub updated_at: f64,
    pub resolved_at: Option<f64>,
    pub resolution_reason: String,
}

/// Pending replan proposal row used by `get_task_overview`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OverviewProposalRecord {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub proposer_member: String,
    pub proposer_model_id: String,
    pub proposer_model_family: String,
    pub proposer_harness: String,
    pub proposer_tier: String,
    pub status: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub child_specs: String,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub rationale: String,
    pub target_version: i32,
    pub reviewed_by: Option<String>,
    pub review_note: String,
    pub reviewed_at: Option<f64>,
    pub created_at: f64,
    pub seq: i64,
}

/// Retained negative_cache row. Overview reads restrict this to the current version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverviewNegativeCacheRecord {
    pub id: i64,
    pub node_id: String,
    pub version: i32,
    pub failure_class: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
    pub member_key: String,
    pub model_family: String,
    pub compiler_fact: String,
    pub compiler_digest: String,
    pub count_counterexample: Option<String>,
}

/// Exact filters for a descending page of retained failure evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFailureHistoryQuery {
    pub task_id: String,
    pub node_id: Option<String>,
    pub version: Option<i64>,
    pub failure_class: Option<String>,
    pub strategy_fingerprint: Option<String>,
    pub before_id: Option<i64>,
    pub limit: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureHistoryEntry {
    pub record: OverviewNegativeCacheRecord,
    pub current_version: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureHistoryPage {
    /// At most limit + 1 rows, including a lookahead for the next page.
    pub entries: Vec<FailureHistoryEntry>,
    /// Existing Rust summary for open nodes, independent of historical pagination.
    pub failures: Vec<crate::TaskFailureClassRecord>,
}

/// Read-only task overview bundle returned by `McpReadRepository::get_task_overview_bundle`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskOverviewBundle {
    #[serde(default)]
    pub single_file_recovery: bool,
    pub task: crate::TaskRecord,
    pub nodes: Vec<OverviewNodeRecord>,
    pub shared_edges: Vec<(String, String)>,
    pub recent_notes: Vec<TaskNoteRecord>,
    pub failure_history: Vec<crate::TaskFailureClassRecord>,
    pub failure_aggregates: Vec<OverviewFailureAggregateRecord>,
    pub pending_proposals: Vec<OverviewProposalRecord>,
    pub negative_cache: Vec<OverviewNegativeCacheRecord>,
    pub exploration: Option<OverviewExplorationSettings>,
}
