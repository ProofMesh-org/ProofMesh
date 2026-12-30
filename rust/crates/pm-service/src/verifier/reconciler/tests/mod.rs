use super::*;
use crate::verifier::assembly::assemble_leaf_obligation;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionOutcome, CommitDecompositionRequest, DecomposedChildOutcome,
    DecompositionVerificationContext, DeliveryVerificationCandidate, LeafDependencyStatement,
    LeafVerificationContext, ReserveExternalJobOutcome,
};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

mod auto_close;
mod decomposition;
mod delivery;
mod draft;
mod import_hints;
mod mem_repo;
mod pending_jobs;
mod proof;
mod replan;

#[derive(Default)]
struct MemState {
    context_delay: Duration,
    leaf: Option<LeafVerificationContext>,
    shared_children: Vec<LeafDependencyStatement>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    fail_commit_job_ids: HashSet<String>,
    committed_nodes: Vec<String>,
    committed_decomps: Vec<CommitDecompositionRequest>,
    touched_jobs: Vec<String>,
    replan_resends: HashMap<String, f64>,
    aborted_jobs: Vec<String>,
    deliveries: Vec<DeliveryVerificationCandidate>,
    delivery_outcomes: HashMap<(String, String), (String, String)>,
    touched_deliveries: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct MemRepo(Arc<Mutex<MemState>>);

struct FakeApi {
    draft: Option<TrustedJobStatus>,
    trusted_enabled: bool,
    trusted_status: Mutex<Result<TrustedJobStatus, DomainError>>,
    trusted_enqueues: Mutex<Vec<String>>,
    enqueued_payloads: Mutex<Vec<VerifierLeanPayload>>,
    fail_enqueue: bool,
    enqueue_gate: Option<tokio::sync::Notify>,
}

impl FakeApi {
    fn new(
        trusted_enabled: bool,
        trusted_status: Result<TrustedJobStatus, DomainError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            draft: None,
            trusted_enabled,
            trusted_status: Mutex::new(trusted_status),
            trusted_enqueues: Mutex::new(vec![]),
            enqueued_payloads: Mutex::new(vec![]),
            fail_enqueue: false,
            enqueue_gate: None,
        })
    }
}

#[async_trait]
impl ExternalVerifierApi for FakeApi {
    fn supports_draft(&self) -> bool {
        self.draft.is_some()
    }

    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.trusted_enabled.then_some(("lean4:l1", "lean436"))
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if let Some(gate) = &self.enqueue_gate {
            gate.notified().await;
        }
        if self.fail_enqueue {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        self.trusted_enqueues
            .lock()
            .unwrap()
            .push(payload.request.request_id.clone());
        self.enqueued_payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }
    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        if self.fail_enqueue {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        self.trusted_enqueues
            .lock()
            .unwrap()
            .push(request.request_id.clone());
        Ok("enqueued".into())
    }
    async fn poll_trusted_status(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if _request.capability == "lean4:l1-draft" {
            if let Some(status) = &self.draft {
                return Ok(status.clone());
            }
        }
        self.trusted_status.lock().unwrap().clone()
    }
}

fn sample_leaf() -> LeafVerificationContext {
    LeafVerificationContext {
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        node_version: 1,
        lease_epoch: 2,
        status: "LEASED".into(),
        claimed_by: Some("Ada:1".into()),
        lease_expires_at: Some(500.0),
        model_id: "unknown".into(),
        max_verify_attempts: None,
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: "2 + 2 = 4".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        allowed_imports: vec!["Mathlib".into()],
        shared_prelude: String::new(),
        module_name: "Demo".into(),
        backend: "lean".into(),
        deps: vec![],
    }
}

fn sample_dispatch(op: &str, sub: Option<&str>, digest: &str) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: op.into(),
        node_id: "n-1".into(),
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        verifier_channel: pm_domain::VerifierChannel::Default,
        modules: None,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: sub.map(|_| 2),
        submission_id: sub.map(ToOwned::to_owned),
        explicit_submission: sub.is_some(),
        request_digest: digest.into(),
        payload_json:
            json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[10,20,30]})
                .to_string(),
        lease_ttl_seconds: 1800.0,
        now: 100.0,
    }
}

fn sample_decomp_input(
    operation: &str,
    sub_id: Option<&str>,
    digest: &str,
) -> McpDecompositionDispatchInput {
    McpDecompositionDispatchInput {
        commit_req: CommitDecompositionRequest {
            operation: operation.into(),
            parent_node_id: "n-1".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: sub_id.map(|_| 2),
            expected_version: None,
            glue_proof:
                "by\n  have h1 : 4 = 2 + 2 := by exact micro_0123456789abcdef_1\n  exact h1.symm"
                    .into(),
            glue_helpers: String::new(),
            parent_imports: vec![],
            children: vec![ChildNodeSpec {
                node_id: "micro_0123456789abcdef_1".into(),
                hole_name: Some("h1".into()),
                statement: "4 = 2 + 2".into(),
                imports: vec![],
                depends_on: vec![],
                difficulty: "chore".into(),
                ..Default::default()
            }],
            shared_child_ids: vec![],
            keep_child_id: None,
            keep_fallback: "rollback".into(),
            allowed_tiers: vec![],
            max_active_leases_per_member: Some(4),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            submission_id: sub_id.map(str::to_string),
            request_digest: sub_id.map(|_| digest.to_string()),
            now: 100.0,
        },
        submitted_imports: None,
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        explicit_submission: sub_id.is_some(),
        request_digest: digest.to_string(),
        auth: crate::auth::AuthContext::default(),
        model_tiers: crate::live::ModelTierCatalog::default(),
    }
}

fn formal_result(pass: bool) -> TrustedJobStatus {
    TrustedJobStatus::Completed {
        outcome: if pass { "passed" } else { "failed" }.into(),
        verified: pass,
        trusted: true,
        failure_class: None,
        receipt_json: json!({}),
    }
}

fn sample_pending_job(
    job_id: &str,
    operation: &str,
    request_id: &str,
    payload_json: &str,
    updated_at: f64,
) -> ExternalVerificationJobRecord {
    let req = VerifierRequestEnvelope {
        schema_version: 1,
        request_id: request_id.into(),
        project_id: "t-1".into(),
        bench_id: if operation == "submit_proof" {
            "lean4-proof".into()
        } else {
            "lean4-glue".into()
        },
        manifest_version: "1".into(),
        work_id: "n-1".into(),
        work_version: 1,
        delivery_id: job_id.into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        content_sha256: "a".repeat(64),
    };
    ExternalVerificationJobRecord {
        job_id: job_id.into(),
        operation: operation.into(),
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        node_version: 1,
        lease_epoch: 2,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        submission_id: format!("sub-{job_id}"),
        explicit_submission: true,
        request_digest: "b".repeat(64),
        payload_json: payload_json.into(),
        verifier_target: "trusted".into(),
        verifier_request_id: request_id.into(),
        verifier_request_json: serde_json::to_string(&req).unwrap(),
        status: "QUEUED".into(),
        pending: true,
        result_json: None,
        created_at: 100.0,
        updated_at,
        ..Default::default()
    }
}
