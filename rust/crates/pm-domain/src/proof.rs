//! Phase 3 proof-graph node lease, optimistic CAS, idempotent receipt, and
//! collaboration domain models (pure, I/O-free).

use crate::{clean_peer_text, contains_proofmesh_secret, DomainError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
    /// Preview-ranked node IDs with observed versions. SQL revalidates every row.
    #[serde(default)]
    pub candidates: Vec<ClaimCandidate>,
    pub agent_id: String,
    pub member_key: String,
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

/// Request to save a draft checkpoint (and optionally release the lease) with CAS & idempotency.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SaveCheckpointRequest {
    pub node_id: String,
    pub agent_id: String,
    pub member_key: String,
    pub lease_epoch: Option<i32>,
    pub expected_version: Option<i32>,
    pub checkpoint_code: String,
    pub release: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
    #[serde(default)]
    pub lease_ttl_seconds: Option<f64>,
    pub submission_id: Option<String>,
    pub request_digest: Option<String>,
    pub now: f64,
}

/// Outcome of `save_checkpoint`, distinguishing fresh execution from receipt replay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SaveCheckpointOutcome {
    pub node_id: String,
    pub lease_epoch: i32,
    pub version: i32,
    pub status: String,
    pub released: bool,
    pub replayed: bool,
    pub saved_at: f64,
}

/// Count bounds must round-trip exactly through JSON clients, including JavaScript.
pub const MAX_COUNT_BOUND: u64 = (1_u64 << 53) - 1;
pub const MAX_COUNT_EVIDENCE_BYTES: usize = 2048;

/// Provers supply only the observation. The host owns the review disposition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountCounterexampleInput {
    pub instance: String,
    pub reproduction: String,
    pub lhs_lower_bound: u64,
    pub rhs_upper_bound: u64,
}

impl CountCounterexampleInput {
    pub fn normalize(
        mut self,
        failure_class: &str,
        lease_epoch: Option<i32>,
    ) -> Result<Self, DomainError> {
        if failure_class != "STATEMENT_FALSE" || !lease_epoch.is_some_and(|epoch| epoch > 0) {
            return Err(DomainError::BadRequest(
                "count counterexample requires STATEMENT_FALSE and lease_epoch".into(),
            ));
        }
        for (name, text) in [
            ("instance", &mut self.instance),
            ("reproduction", &mut self.reproduction),
        ] {
            if text.len() > MAX_COUNT_EVIDENCE_BYTES {
                return Err(DomainError::BadRequest(format!(
                    "invalid {name} (maximum {MAX_COUNT_EVIDENCE_BYTES} bytes)"
                )));
            }
            *text = clean_peer_text(text).trim().to_owned();
            if text.is_empty() {
                return Err(DomainError::BadRequest(
                    "instance and reproduction must be nonempty".into(),
                ));
            }
            if contains_proofmesh_secret(text) {
                return Err(DomainError::BadRequest(
                    "submitted data contains a ProofMesh credential".into(),
                ));
            }
        }
        if self.lhs_lower_bound > MAX_COUNT_BOUND || self.rhs_upper_bound > MAX_COUNT_BOUND {
            return Err(DomainError::BadRequest(
                "count bounds must be nonnegative safe integers".into(),
            ));
        }
        if self.lhs_lower_bound <= self.rhs_upper_bound {
            return Err(DomainError::BadRequest(
                "a counterexample requires lhs_lower_bound > rhs_upper_bound".into(),
            ));
        }
        Ok(self)
    }
}

/// Request to record failure evidence into `negative_cache` and optionally release the lease.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportFailureRequest {
    pub node_id: String,
    pub agent_id: String,
    pub member_key: String,
    pub model_family: String,
    pub lease_epoch: Option<i32>,
    pub expected_version: Option<i32>,
    pub failure_class: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
    pub compiler_fact: String,
    pub compiler_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_counterexample: Option<CountCounterexampleInput>,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
    pub release: bool,
    pub submission_id: Option<String>,
    pub request_digest: Option<String>,
    pub now: f64,
}

/// Outcome of `report_failure`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportFailureOutcome {
    pub failure_id: i64,
    pub node_id: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub status: String,
    pub released: bool,
    pub replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterexample_disposition: Option<String>,
}

/// Composite idempotency key for `submission_receipts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SubmissionReceiptKey {
    pub operation: String,
    pub member_id: String,
    pub agent_id: String,
    pub node_id: String,
    pub lease_epoch: i32,
    pub submission_id: String,
}

/// Result of an atomic `submission_receipts` record-or-replay check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubmissionReceiptOutcome {
    Recorded,
    Replayed(String),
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

/// Request to append a task collaboration note.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PostNoteRequest {
    pub task_id: String,
    pub node_id: Option<String>,
    pub author_member: String,
    pub author_role: String,
    #[serde(default)]
    pub actor_member_id: Option<String>,
    pub kind: String,
    pub authority: String,
    pub content: String,
    pub now: f64,
}

/// Stored row from `task_notes`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskNoteRecord {
    pub note_id: i64,
    pub task_id: String,
    pub node_id: Option<String>,
    pub author_member: String,
    pub author_role: String,
    pub kind: String,
    pub authority: String,
    pub content: String,
    pub created_at: f64,
}

/// Query filter for `list_notes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNotesQuery {
    pub task_id: String,
    pub node_id: Option<String>,
    pub kind: Option<String>,
    pub after_note_id: i64,
    pub limit: i64,
}

/// Upsert payload for `member_presence`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportPresenceRequest {
    pub member_key: String,
    pub role: String,
    pub roles: Vec<String>,
    pub harness: String,
    pub model_id: String,
    pub last_action: String,
    pub now: f64,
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

/// Request to enqueue a durable async verification job (`verify_draft` or `submit_proof`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EnqueueVerificationJobRequest {
    pub operation: String,
    pub node_id: String,
    pub agent_id: String,
    pub member_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    #[serde(default)]
    pub caller_role: Option<String>,
    pub lease_epoch: Option<i32>,
    pub submission_id: Option<String>,
    pub explicit_submission: bool,
    pub request_digest: String,
    pub request_json: String,
    pub lease_ttl_seconds: f64,
    pub now: f64,
}

/// Read-only identity projection. Never includes results or proof bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationJobOwner {
    pub job_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
}

/// Public verification job status & receipt returned by `verify_draft`, `submit_proof`,
/// and `get_verification_job`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicVerificationJobRecord {
    pub job_id: String,
    pub operation: String,
    pub status: String,
    pub pending: bool,
    pub node_id: String,
    pub node_version: i32,
    pub lease_epoch: i32,
    pub submission_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    pub explicit_submission: bool,
    pub result_json: Option<String>,
    pub exception_type: Option<String>,
}

/// Request to commit a verified leaf proof under row-level CAS fencing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommitVerifiedProofRequest {
    pub node_id: String,
    pub agent_id: String,
    pub member_key: String,
    pub lease_epoch: i32,
    pub expected_version: i32,
    pub proof_body: String,
    pub helpers: String,
    pub imports: Vec<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
    pub submission_id: Option<String>,
    pub request_digest: Option<String>,
    pub now: f64,
}

/// Outcome of committing a verified leaf proof.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitVerifiedProofOutcome {
    pub node_id: String,
    pub task_id: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub status: String,
    pub task_ready_for_merge: bool,
    pub merge_version: i32,
    pub replayed: bool,
}

fn default_child_difficulty() -> String {
    "normal".to_string()
}

/// Child node specification emitted by `submit_skeleton` or `submit_refinement`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildNodeSpec {
    pub node_id: String,
    #[serde(default)]
    pub hole_name: Option<String>,
    pub statement: String,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "default_child_difficulty")]
    pub difficulty: String,
    #[serde(default)]
    pub min_tier: Option<String>,
    #[serde(default)]
    pub preferred_tier: Option<String>,
    #[serde(default)]
    pub hypothesis_changes: Vec<String>,
    #[serde(default)]
    pub planner_guidance: String,
}

/// Request to decompose a leased parent node into child subgoals and optional shared edges
/// using strictly ascending `node_id` row locks (zero global schema lock, zero AB-BA deadlock).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommitDecompositionRequest {
    pub operation: String,
    pub parent_node_id: String,
    pub agent_id: String,
    pub member_key: String,
    #[serde(default)]
    pub lease_epoch: Option<i32>,
    #[serde(default)]
    pub expected_version: Option<i32>,
    pub glue_proof: String,
    #[serde(default)]
    pub glue_helpers: String,
    #[serde(default)]
    pub parent_imports: Vec<String>,
    #[serde(default)]
    pub children: Vec<ChildNodeSpec>,
    #[serde(default)]
    pub shared_child_ids: Vec<String>,
    #[serde(default)]
    pub keep_child_id: Option<String>,
    #[serde(default)]
    pub keep_fallback: String,
    #[serde(default)]
    pub allowed_tiers: Vec<String>,
    #[serde(default)]
    pub max_active_leases_per_member: Option<i64>,
    pub lease_ttl_seconds: f64,
    pub initial_activity_ttl_seconds: f64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
    #[serde(default)]
    pub submission_id: Option<String>,
    #[serde(default)]
    pub request_digest: Option<String>,
    #[serde(default)]
    pub now: f64,
}

/// Child summary entry returned by `commit_decomposition`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecomposedChildOutcome {
    pub node_id: String,
    pub hole_name: Option<String>,
    pub leaf_check: String,
}

/// Outcome of `submit_skeleton` / `submit_refinement`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommitDecompositionOutcome {
    pub node_id: String,
    pub task_id: String,
    pub version: i32,
    pub lease_epoch: i32,
    pub status: String,
    pub children: Vec<DecomposedChildOutcome>,
    pub shared_child_ids: Vec<String>,
    pub kept_claim: Option<ClaimedNodeLease>,
    pub keep_status: Option<String>,
    pub keep_reason: Option<String>,
    pub replayed: bool,
}

fn attach_verifier_worker_id(mut payload: Value, worker_id: Option<&str>) -> String {
    if let Some(wid) = worker_id {
        payload["verifier_worker_id"] = json!(wid);
    }
    payload.to_string()
}

/// Pure wire-envelope formatter for settled leaf-proof external verification jobs (`C-062`).
pub fn format_verified_proof_job_result(
    outcome: Result<&CommitVerifiedProofOutcome, &str>,
    submission_id: &str,
    verifier_worker_id: Option<&str>,
) -> String {
    let payload = match outcome {
        Ok(outcome) => json!({
            "ok": true,
            "verified": true,
            "trusted": true,
            "compiler_checked": true,
            "node_id": outcome.node_id,
            "task_id": outcome.task_id,
            "version": outcome.version,
            "lease_epoch": outcome.lease_epoch,
            "status": outcome.status,
            "task_ready_for_merge": outcome.task_ready_for_merge,
            "merge_version": outcome.merge_version,
            "replayed": outcome.replayed,
            "submission_id": submission_id,
        }),
        Err(msg) => json!({
            "ok": false,
            "verified": false,
            "trusted": true,
            "compiler_checked": true,
            "execution_class": "LEASE_CONFLICT",
            "retryable": false,
            "error": msg,
            "submission_id": submission_id,
        }),
    };
    attach_verifier_worker_id(payload, verifier_worker_id)
}

/// Pure wire-envelope formatter for settled decomposition external verification jobs (`C-062`).
pub fn format_decomposition_job_result(
    outcome: Result<&CommitDecompositionOutcome, &str>,
    verifier_worker_id: Option<&str>,
) -> String {
    let payload = match outcome {
        Ok(outcome) => json!({
            "ok": true,
            "verified": true,
            "trusted": true,
            "compiler_checked": true,
            "decomposition": outcome,
        }),
        Err(msg) => json!({
            "ok": false,
            "verified": false,
            "trusted": true,
            "compiler_checked": true,
            "execution_class": "LEASE_CONFLICT",
            "retryable": false,
            "error": msg,
        }),
    };
    attach_verifier_worker_id(payload, verifier_worker_id)
}

/// Frozen import scope for a single task (`get_allowed_import_signatures`, `search_task_imports`, `search_toolkit_catalog`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScopeRecord {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
    pub allowed_imports: Vec<String>,
    pub trusted_module_versions: String,
    pub overlay_pins: String,
}

/// Filter parameters for cross-task verified lemma discovery (`search_verified_lemmas`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchVerifiedLemmasQuery {
    pub tokens: Vec<String>,
    pub task_id: Option<String>,
    pub tag: Option<String>,
    pub only_merged: bool,
    pub include_proof: bool,
    pub candidate_limit: i64,
}

/// Typed request for bare version-fenced node reset (`replan_node`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResetNodeReplanRequest {
    pub node_id: String,
    pub now: f64,
}

/// Typed result returned by `PlannerWriteRepository::replan_node`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResetNodeReplanResult {
    pub node_id: String,
    pub version: i32,
    pub status: String,
    pub replanned_at: f64,
}

/// Typed request for reviewing a count counterexample attached to the active node version.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewCountCounterexampleRequest {
    pub node_id: String,
    pub failure_id: i64,
    pub confirm: bool,
    pub review_note: String,
    pub now: f64,
}

/// Typed result returned by `PlannerWriteRepository::review_count_counterexample`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCountCounterexampleResult {
    pub node_id: String,
    pub version: i32,
    pub failure_id: i64,
    pub disposition: String,
    pub status: String,
}

/// Cluster-verified Lean lemma projection returned by `search_verified_lemmas`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedLemmaRecord {
    pub task_id: String,
    pub module_name: String,
    pub task_status: String,
    pub tags: Vec<String>,
    pub node_id: String,
    pub is_root: bool,
    pub statement: String,
    pub imports: Vec<String>,
    pub contributor: Option<String>,
    pub verified_body: String,
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_failure_receipts_keep_the_legacy_json_shape() {
        let legacy = json!({
            "failure_id": 1, "node_id": "n", "version": 2, "lease_epoch": 3,
            "status": "OPEN", "released": true, "replayed": false
        });
        let receipt: ReportFailureOutcome = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(receipt.counterexample_disposition, None);
        assert_eq!(json!(receipt), legacy);
    }

    #[test]
    fn count_evidence_checks_credentials_after_cleaning_peer_text() {
        let input = CountCounterexampleInput {
            instance: "N=2".into(),
            reproduction: format!("pm\u{200b}i_{}", "x".repeat(24)),
            lhs_lower_bound: 2,
            rhs_upper_bound: 1,
        };
        assert!(matches!(
            input.normalize("STATEMENT_FALSE", Some(1)),
            Err(DomainError::BadRequest(message)) if message.contains("credential")
        ));
    }

    #[test]
    fn child_node_spec_deserializes_with_legacy_defaults() {
        let spec: ChildNodeSpec = serde_json::from_str(r#"{"node_id":"c_1","statement":"True"}"#)
            .expect("minimal ChildNodeSpec should deserialize");
        assert_eq!(spec.node_id, "c_1");
        assert_eq!(spec.statement, "True");
        assert_eq!(spec.hole_name, None);
        assert!(spec.imports.is_empty());
        assert!(spec.depends_on.is_empty());
        assert_eq!(spec.difficulty, "normal");
        assert_eq!(spec.min_tier, None);
        assert_eq!(spec.preferred_tier, None);
        assert!(spec.hypothesis_changes.is_empty());
        assert_eq!(spec.planner_guidance, "");
    }
}
