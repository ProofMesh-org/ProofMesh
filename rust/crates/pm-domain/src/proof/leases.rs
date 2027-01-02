use serde::{Deserialize, Serialize};

/// Non-admin Planner and fallback terms for other tasks. Host-derived only.
#[derive(Debug, Clone)]
pub struct PlannerLeaseScope {
    pub member_id: String,
    pub prover_ttl: f64,
    pub initial_activity_ttl: f64,
    pub prover_limit: Option<i64>,
}

/// Active node lease returned by `claim_node` / `claim_next_node`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimedNodeLease {
    pub node_id: String,
    pub task_id: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub status: String,
    pub claimed_by: String,
    pub lease_expires_at: f64,
    pub initial_activity_deadline_at: Option<f64>,
    pub session_deadline_at: Option<f64>,
    pub max_verify_attempts: Option<i32>,
    #[serde(default)]
    pub verify_attempts_used: i32,
    pub statement: String,
    pub imports: Vec<String>,
    pub depends_on: Vec<String>,
    pub draft_checkpoint: Option<String>,
    pub planner_guidance: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
}

/// Request to claim a specific open node under row-level locking (no global schema lock).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimNodeRequest {
    pub node_id: String,
    pub agent_id: String,
    pub member_key: String,
    #[serde(skip)]
    pub claim_token_id: Option<String>,
    pub model_id: String,
    pub model_family: String,
    pub harness: String,
    pub harness_version: String,
    pub lease_ttl_seconds: f64,
    pub initial_activity_ttl_seconds: f64,
    pub now: f64,
    /// Planner/Admin override: atomically take over an active lease in the same transaction.
    #[serde(default)]
    pub force_takeover: bool,
    /// Planner/Admin privilege: bypass dispatch pause/schedule gates, schedule expiry caps,
    /// and the short initial-activity reclaim deadline.
    #[serde(default)]
    pub planner_override: bool,
    /// Minimum tiers allowed for a targeted claim. An empty list preserves
    /// legacy repository callers; native Prover requests always supply a list.
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
    /// Optional per-member active lease cap enforced atomically on claim.
    #[serde(default)]
    pub max_active_leases_per_member: Option<i64>,
    /// Optional work-time budget for this lease, in minutes.
    #[serde(default)]
    pub available_minutes: Option<i32>,
    /// Optional cap on draft verifications for this lease.
    #[serde(default)]
    pub max_verify_attempts: Option<i32>,
}

impl ClaimNodeRequest {
    pub fn permits_minimum(&self, minimum: Option<&str>) -> bool {
        self.planner_override
            || self.allowed_tiers.is_empty()
            || minimum.is_none_or(|m| self.allowed_tiers.iter().any(|tier| tier == m))
    }
}

/// Request to claim the next ranked eligible open node via `FOR UPDATE SKIP LOCKED`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimNextNodeRequest {
    /// When present, only these tasks are eligible. An empty list matches no tasks.
    pub task_ids: Option<Vec<String>>,
    /// Additional task exclusions applied to the preview and rechecked in SQL.
    #[serde(default)]
    pub exclude_task_ids: Vec<String>,
    /// Every listed tag must be present on the task.
    #[serde(default)]
    pub required_tags: Vec<String>,
    /// Automatic dispatch preferences are checked again on the primary.
    #[serde(default)]
    pub difficulty: Option<String>,
    #[serde(default)]
    pub max_failures: Option<i64>,
    #[serde(default)]
    pub max_lease_epoch: Option<i32>,
    /// Preview-ranked node IDs with observed versions. SQL revalidates every row.
    #[serde(default)]
    pub candidates: Vec<ClaimCandidate>,
    pub agent_id: String,
    pub member_key: String,
    #[serde(skip)]
    pub claim_token_id: Option<String>,
    pub model_id: String,
    pub model_family: String,
    pub harness: String,
    pub harness_version: String,
    pub allowed_tiers: Vec<String>,
    pub lease_ttl_seconds: f64,
    pub initial_activity_ttl_seconds: f64,
    pub now: f64,
    /// Optional per-member active lease cap enforced atomically on claim.
    #[serde(default)]
    pub max_active_leases_per_member: Option<i64>,
    /// Optional work-time budget for this lease, in minutes.
    #[serde(default)]
    pub available_minutes: Option<i32>,
    /// Optional cap on draft verifications for this lease.
    #[serde(default)]
    pub max_verify_attempts: Option<i32>,
}

/// Preview-ranked candidate pinned to the version observed before transactional claim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimCandidate {
    pub node_id: String,
    pub version: i32,
}

/// Request to renew an active node lease with optimistic epoch fencing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RenewLeaseRequest {
    pub node_id: String,
    pub agent_id: String,
    pub lease_epoch: Option<i32>,
    pub lease_ttl_seconds: f64,
    pub now: f64,
    /// Planner/Admin privilege: bypass schedule expiry caps and initial-activity clamping.
    #[serde(default)]
    pub planner_override: bool,
}

/// Request the first phase of a long-held lease preemption protocol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestPreemption {
    pub claim: ClaimNodeRequest,
    pub hold_threshold_seconds: f64,
    pub grace_seconds: f64,
    pub claim_window_seconds: f64,
}

/// Durable state returned by either preemption phase.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreemptionRecord {
    pub request_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub node_id: String,
    pub lease_epoch: i32,
    pub original_member_key: String,
    pub original_agent_id: String,
    pub requester_member_key: String,
    pub requester_agent_id: String,
    pub requested_at: f64,
    pub grace_until: f64,
    pub claim_until: f64,
    pub status: String,
    pub notice_id: Option<i64>,
    pub new_lease_epoch: Option<i32>,
}

/// Projection returned by `renew_lease` and `get_lease_status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LeaseStatusRecord {
    pub node_id: String,
    pub task_id: String,
    pub status: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub remaining_seconds: f64,
    pub initial_activity_deadline_at: Option<f64>,
    pub latest_submission_state: Option<String>,
    pub latest_submission_error: Option<String>,
}

/// Compact open-node listing entry for `list_open_nodes`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenNodeItem {
    pub node_id: String,
    /// Only presence is public here. The claimant can read the saved draft.
    #[serde(default)]
    pub has_checkpoint: bool,
    pub task_id: String,
    pub version: i32,
    pub statement: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub depends_on: Vec<String>,
    pub planner_guidance: String,
}

/// Active member lease listing entry for `list_active_leases`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemberLeaseItem {
    pub node_id: String,
    pub task_id: String,
    pub lease_epoch: i32,
    pub claimed_by: String,
    pub lease_expires_at: f64,
    pub remaining_seconds: f64,
}

/// Row snapshot locked in strictly ascending `node_id` order to eliminate AB-BA deadlocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedNodeSnapshot {
    pub node_id: String,
    pub task_id: String,
    pub status: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub claimed_by: Option<String>,
}
