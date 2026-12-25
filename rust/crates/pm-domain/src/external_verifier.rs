//! Pure domain models for bridging external `ProofMesh-Verifier` jobs and
//! v4 project delivery verifications (`migration 0028`, #985).

use crate::PublicVerificationJobRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Frozen statement and imports of a prerequisite node (`depends_on`) required
/// to assemble a standalone Lean 4 leaf verification file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeafDependencyStatement {
    pub node_id: String,
    pub statement: String,
    pub imports: Vec<String>,
}

/// Read snapshot of a leaf node, its owning task, and its `depends_on`
/// prerequisites needed for external L1 verification assembly and lease checks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LeafVerificationContext {
    pub node_id: String,
    pub task_id: String,
    pub node_version: i32,
    pub lease_epoch: i32,
    pub status: String,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<f64>,
    #[serde(default)]
    pub model_id: String,
    pub max_verify_attempts: Option<i32>,
    pub verify_attempts_used: i32,
    pub session_deadline_at: Option<f64>,
    pub statement: String,
    pub node_imports: Vec<String>,
    pub task_imports: Vec<String>,
    pub allowed_imports: Vec<String>,
    pub shared_prelude: String,
    pub module_name: String,
    pub backend: String,
    pub deps: Vec<LeafDependencyStatement>,
}

/// Read snapshot of a parent node, its owning task, its `depends_on`
/// prerequisites, and any referenced `shared_child_ids` needed to assemble
/// and verify a Lean 4 decomposition glue obligation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecompositionVerificationContext {
    pub leaf: LeafVerificationContext,
    pub shared_children: Vec<LeafDependencyStatement>,
}

/// Stored row in `external_verification_jobs` linking a public `vj_*` job to
/// an external `pm-verifier-server` or `pm-draft-server` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalVerificationJobRecord {
    pub job_id: String,
    pub operation: String,
    pub node_id: String,
    pub task_id: String,
    pub node_version: i32,
    pub lease_epoch: i32,
    pub agent_id: String,
    pub member_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    pub submission_id: String,
    pub explicit_submission: bool,
    pub request_digest: String,
    pub payload_json: String,
    pub verifier_target: String,
    pub verifier_request_id: String,
    pub verifier_request_json: String,
    pub status: String,
    pub pending: bool,
    pub result_json: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

impl ExternalVerificationJobRecord {
    /// Only a settled, explicitly retryable failure can advance an implicit request.
    pub fn is_retryable_failure(&self) -> bool {
        !self.pending && retryable_external_result(self.result_json.as_deref())
    }

    /// Keep the public `auto_<24hex>` shape. The random first job ID namespaces
    /// each logical request, while the ordinal lets racing callers agree on a key.
    pub fn retry_submission_id(&self, ordinal: usize) -> String {
        let digest = format!("{:x}", Sha256::digest(format!("{}:{ordinal}", self.job_id)));
        format!("auto_{}", &digest[..24])
    }

    pub fn to_public(&self) -> PublicVerificationJobRecord {
        PublicVerificationJobRecord {
            job_id: self.job_id.clone(),
            operation: self.operation.clone(),
            status: self.status.clone(),
            pending: self.pending,
            node_id: self.node_id.clone(),
            node_version: self.node_version,
            lease_epoch: self.lease_epoch,
            submission_id: self.submission_id.clone(),
            authenticated_member: self.authenticated_member.clone(),
            instance_session: self.instance_session.clone(),
            explicit_submission: self.explicit_submission,
            result_json: self.result_json.clone(),
            exception_type: None,
        }
    }
}

pub fn retryable_external_result(raw: Option<&str>) -> bool {
    raw.and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|val| {
            val.get("ok").and_then(Value::as_bool) == Some(false)
                && val.get("retryable").and_then(Value::as_bool) == Some(true)
        })
}

/// The next action for one caller-authorized logical submission.
#[derive(Debug, PartialEq)]
pub enum ImplicitSubmission {
    Reserve(String),
    Replay(Box<ExternalVerificationJobRecord>),
}

/// Lightweight external job projection for read-only submission-key status
/// lookups (`#870`). Deliberately omits `payload_json` and `verifier_request_json`
/// so status reads never load or return submitted proof/glue bodies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionExternalJobSnapshot {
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
    pub verifier_request_id: String,
}

/// Read-only snapshot of rows sharing one receipt correlation key
/// `(operation, member_id, agent_id, node_id, lease_epoch, submission_id)` (`#870`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionStatusSnapshot {
    pub job: Option<SubmissionExternalJobSnapshot>,
    pub receipt_result_json: Option<String>,
}

/// Parameters required to atomically reserve a new `external_verification_jobs`
/// dispatch row and update node lease activity / verification attempt budgets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateExternalVerificationJobRequest {
    pub job_id: String,
    pub operation: String,
    pub node_id: String,
    pub task_id: String,
    pub node_version: i32,
    pub lease_epoch: i32,
    pub agent_id: String,
    pub member_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    pub submission_id: String,
    pub explicit_submission: bool,
    pub request_digest: String,
    pub payload_json: String,
    pub verifier_target: String,
    pub verifier_request_id: String,
    pub verifier_request_json: String,
    pub lease_ttl_seconds: f64,
    pub now: f64,
}

/// Result of reserving an `external_verification_jobs` row prior to outbound
/// external verifier dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct ReserveExternalJobOutcome {
    pub record: ExternalVerificationJobRecord,
    pub inserted: bool,
}

/// Active v4 project delivery verification candidate joined with its delivery
/// content and authoritative work metadata (`pm_work_items.spec` & `version`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryVerificationCandidate {
    pub project_id: String,
    pub delivery_id: String,
    pub work_id: String,
    pub work_version: u64,
    pub current_work_version: u64,
    pub bench_id: String,
    pub manifest_version: String,
    pub delivery_kind: String,
    pub capability: String,
    pub environment_id: String,
    pub verifier_request_id: String,
    pub verifier_request_json: Option<String>,
    pub delivery_content_sha256: String,
    pub verifier_content_sha256: Option<String>,
    pub dispatch_state: String,
    pub content: String,
    pub work_spec: Value,
    pub work_status: String,
    pub review_status: String,
    pub bench_enabled: bool,
}
