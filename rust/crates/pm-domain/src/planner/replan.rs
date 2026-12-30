use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectReplanProposalInput {
    pub proposal_id: String,
    pub review_note: String,
    pub small_case: String,
    pub counterexample: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RejectReplanProposalResult {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub status: String,
    pub reviewed_by: String,
    pub review_note: String,
    pub reviewed_at: f64,
}

/// Stable identity of a structured graph write, independent of the verifier job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplanOperation {
    pub operation_id: String,
    pub request_digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplanPreflightRequest {
    pub target_node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<i32>,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub children: Vec<crate::ChildNodeSpec>,
    pub operation: String,
    pub glue_proof: String,
    pub glue_helpers: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposeReplanRequest {
    pub proposal_id: String,
    pub target_node_id: String,
    pub proposer_member: String,
    pub proposer_model_id: String,
    pub proposer_model_family: String,
    pub proposer_harness: String,
    pub proposer_tier: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub child_specs: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub rationale: String,
    pub expected_version: i32,
    pub expected_context_digest: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyReplanDecompositionRequest {
    pub target_node_id: String,
    pub expected_version: Option<i32>,
    pub expected_context_digest: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub children: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub parent_imports: Vec<String>,
    pub proposal_id: Option<String>,
    pub reviewer: Option<String>,
    pub review_note: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplanProposalDetail {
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
    pub child_specs: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub rationale: String,
    pub target_version: i32,
    pub reviewed_by: Option<String>,
    pub review_note: String,
    pub created_at: f64,
    pub reviewed_at: Option<f64>,
}
