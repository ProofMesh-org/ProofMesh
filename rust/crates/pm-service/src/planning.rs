//! Source consumption, planning draft generation, and replan version guards (#886 / DEC-19).
//!
//! Merged from `ProofMesh-Bench-Lean4/src/planning.rs` onto ProofMesh's canonical
//! `pm_domain::assembly`, `pm_domain::is_valid_protocol_identifier`, and
//! `pm_service::mcp::skeleton` primitives (eliminating cross-repo duplication).
//!
//! Planning drafts are always `unverified`: expansion and dependency checks
//! never authorize a formal proof, never modify source evidence levels, and
//! never write to ProofMesh databases.

use pm_domain::{ChildNodeSpec, DomainError};
use sha2::{Digest, Sha256};

mod drafts;
mod source;

pub use drafts::{build_decomposition_draft, build_leaf_draft};
pub use source::verify_source;

/// Maximum delivery body bytes accepted by ProofMesh `/api/v4/projects`.
pub const MAX_DELIVERY_CONTENT_BYTES: usize = 64 * 1024;

/// Source pointer stored on a referenced Lean work item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRef {
    pub project_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub expected_content_sha256: String,
}

/// Delivery payload fetched back from `GET /api/v4/projects/{p}/deliveries/{d}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDelivery {
    pub project_id: String,
    pub work_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub review_status: String,
    pub verification_status: String,
    pub evidence_level: String,
    pub content: String,
    pub content_sha256: String,
}

/// Verified immutable snapshot of an accepted source delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSource {
    pub project_id: String,
    pub work_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub evidence_level: String,
    pub content_sha256: String,
}

/// Input parameters for generating a `decomposition` planning draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompositionDraftInput {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub prefix: String,
    pub difficulty: String,
    pub imports: Vec<String>,
    pub skeleton_source: String,
    pub source: Option<VerifiedSource>,
}

/// Input parameters for generating a `leaf_proof` candidate draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafDraftInput {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub proof_body: String,
    pub source: Option<VerifiedSource>,
}

/// Deterministic delivery payload ready for `POST /api/v4/projects/{p}/work/{w}/deliveries`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryDraft {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub kind: &'static str,
    pub evidence_level: &'static str,
    pub verification_status: &'static str,
    pub input_fingerprint: String,
    pub config_sha256: String,
    pub content: String,
    pub content_sha256: String,
    pub children: Vec<ChildNodeSpec>,
    pub glue: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayOutcome {
    IdenticalReplay,
    RequestIdConflict,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ensures a historical merge or verification receipt from an older work version
/// cannot mutate or authorize a replanned tree.
pub fn check_receipt_work_version(
    receipt_work_version: i64,
    current_work_version: i64,
) -> Result<(), DomainError> {
    if receipt_work_version != current_work_version {
        return Err(DomainError::BadRequest(format!(
            "stale receipt work_version {receipt_work_version} != current {current_work_version}"
        )));
    }
    Ok(())
}

/// Compares a retried draft submission against the originally persisted request
/// sharing `(project_id, work_id, request_id)`.
pub fn check_draft_replay(
    original: &DeliveryDraft,
    retry: &DeliveryDraft,
) -> Result<ReplayOutcome, DomainError> {
    if original.project_id != retry.project_id
        || original.work_id != retry.work_id
        || original.request_id != retry.request_id
    {
        return Err(DomainError::BadRequest(
            "replay comparison requires matching project_id, work_id, and request_id".into(),
        ));
    }
    let same = original.work_version == retry.work_version
        && original.lease_epoch == retry.lease_epoch
        && original.kind == retry.kind
        && original.input_fingerprint == retry.input_fingerprint
        && original.config_sha256 == retry.config_sha256
        && original.evidence_level == retry.evidence_level
        && original.content == retry.content;
    if same {
        Ok(ReplayOutcome::IdenticalReplay)
    } else {
        Ok(ReplayOutcome::RequestIdConflict)
    }
}
