use crate::{clean_peer_text, contains_proofmesh_secret, DomainError};
use serde::{Deserialize, Serialize};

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
