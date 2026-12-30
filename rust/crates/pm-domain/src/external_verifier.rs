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

/// Only these operations reserve a Host job without a Prover lease.
/// Proposal approvals already have a durable proposal and a separate retry key.
pub fn is_replan_verification_job(operation: &str) -> bool {
    matches!(operation, "propose_replan" | "replan_node")
}

impl DecompositionVerificationContext {
    /// A glue obligation mentions the retained children, but the graph write
    /// also discards proofs. Bind those separately without changing the Lean job key.
    pub fn replan_write_digest(context: String, affected: Option<&str>) -> String {
        match affected {
            Some(snapshot) => format!(
                "{:x}",
                Sha256::digest(format!("pm-replan-prune-v1:{context}:{snapshot}"))
            ),
            None => context,
        }
    }

    /// Bind a glue verdict to the exact graph inputs and import policy. A lease
    /// renewal or a draft budget update does not change the Lean obligation.
    pub fn replan_context_digest(&self) -> Result<String, crate::DomainError> {
        let leaf = &self.leaf;
        let bytes = serde_json::to_vec(&(
            &leaf.task_id,
            &leaf.node_id,
            leaf.node_version,
            &leaf.status,
            leaf.lease_epoch,
            &leaf.backend,
            &leaf.module_name,
            &leaf.shared_prelude,
            &leaf.statement,
            &leaf.node_imports,
            &leaf.task_imports,
            &leaf.allowed_imports,
            &leaf.deps,
            &self.shared_children,
        ))
        .map_err(|e| crate::DomainError::Internal(format!("encode replan context: {e}")))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

fn default_verifier_channel() -> String {
    "default".to_string()
}

/// Stored row in `external_verification_jobs` linking a public `vj_*` job to
/// an external `pm-verifier-server` or `pm-draft-server` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default = "default_verifier_channel")]
    pub verifier_channel: String,
    #[serde(default)]
    pub payload_zst: Option<Vec<u8>>,
    #[serde(default)]
    pub payload_meta: Option<Value>,
    pub verifier_target: String,
    pub verifier_request_id: String,
    pub verifier_request_json: String,
    pub status: String,
    pub pending: bool,
    pub result_json: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Default for ExternalVerificationJobRecord {
    fn default() -> Self {
        Self {
            job_id: String::new(),
            operation: String::new(),
            node_id: String::new(),
            task_id: String::new(),
            node_version: 0,
            lease_epoch: 0,
            agent_id: String::new(),
            member_id: String::new(),
            authenticated_member: None,
            instance_session: None,
            submission_id: String::new(),
            explicit_submission: false,
            request_digest: String::new(),
            payload_json: String::new(),
            verifier_channel: default_verifier_channel(),
            payload_zst: None,
            payload_meta: None,
            verifier_target: String::new(),
            verifier_request_id: String::new(),
            verifier_request_json: String::new(),
            status: String::new(),
            pending: false,
            result_json: None,
            created_at: 0.0,
            updated_at: 0.0,
        }
    }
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
/// dispatch row and any draft attempt. Lease activity is credited only after
/// the verifier acknowledges the request.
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
    #[serde(default = "default_verifier_channel")]
    pub verifier_channel: String,
    #[serde(default)]
    pub payload_zst: Option<Vec<u8>>,
    #[serde(default)]
    pub payload_meta: Option<Value>,
    pub verifier_target: String,
    pub verifier_request_id: String,
    pub verifier_request_json: String,
    pub lease_ttl_seconds: f64,
    pub now: f64,
}

impl Default for CreateExternalVerificationJobRequest {
    fn default() -> Self {
        Self {
            job_id: String::new(),
            operation: String::new(),
            node_id: String::new(),
            task_id: String::new(),
            node_version: 0,
            lease_epoch: 0,
            agent_id: String::new(),
            member_id: String::new(),
            authenticated_member: None,
            instance_session: None,
            submission_id: String::new(),
            explicit_submission: false,
            request_digest: String::new(),
            payload_json: String::new(),
            verifier_channel: default_verifier_channel(),
            payload_zst: None,
            payload_meta: None,
            verifier_target: String::new(),
            verifier_request_id: String::new(),
            verifier_request_json: String::new(),
            lease_ttl_seconds: 0.0,
            now: 0.0,
        }
    }
}

impl CreateExternalVerificationJobRequest {
    pub fn is_pmev_multifile(&self) -> bool {
        self.verifier_channel == "pmev"
            && self
                .payload_meta
                .as_ref()
                .and_then(|m| m.get("is_multifile"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }

    pub fn is_pmev_large_job(&self) -> bool {
        self.verifier_channel == "pmev"
            && (self.is_pmev_multifile()
                || self
                    .payload_meta
                    .as_ref()
                    .and_then(|m| m.get("is_large_job"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false))
    }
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

#[test]
fn replan_digest_tracks_verification_inputs_but_ignores_lease_renewals() {
    let mut context = DecompositionVerificationContext::default();
    context.leaf.deps.push(LeafDependencyStatement::default());
    let original = context.replan_context_digest().unwrap();
    context.leaf.lease_expires_at = Some(130.0);
    context.leaf.verify_attempts_used += 1;
    assert_eq!(context.replan_context_digest().unwrap(), original);
    for mutation in [
        |c: &mut DecompositionVerificationContext| c.leaf.node_version += 1,
        |c: &mut DecompositionVerificationContext| c.leaf.lease_epoch += 1,
        |c: &mut DecompositionVerificationContext| c.leaf.status = "VERIFIED".into(),
        |c: &mut DecompositionVerificationContext| c.leaf.allowed_imports.push("Mathlib".into()),
        |c: &mut DecompositionVerificationContext| c.leaf.deps[0].statement = "False".into(),
        |c: &mut DecompositionVerificationContext| c.shared_children.push(Default::default()),
    ] {
        let mut changed = context.clone();
        mutation(&mut changed);
        assert_ne!(changed.replan_context_digest().unwrap(), original);
    }
}
