use super::ClaimedNodeLease;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
