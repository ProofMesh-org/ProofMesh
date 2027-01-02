//! Unit tests for lease-fenced `<member>:<suffix>` prefix matching on `verify_draft`
//! (`BLIND-J1A-02` / `DEC-17` Option A).

use super::*;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, DecompositionVerificationContext,
    DeliveryVerificationCandidate, LeafVerificationContext, ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct DraftLeaseState {
    leaf: Option<LeafVerificationContext>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    reserved_agent_ids: Vec<String>,
}

#[derive(Clone, Default)]
struct DraftLeaseRepo(Arc<Mutex<DraftLeaseState>>);

#[async_trait]
impl ExternalVerifierRepository for DraftLeaseRepo {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .leaf
            .clone()
            .filter(|c| c.node_id == node_id))
    }

    async fn load_decomposition_verification_context(
        &self,
        _: &str,
        _: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        Ok(None)
    }

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .jobs
            .values()
            .find(|j| {
                j.operation == operation
                    && j.member_id == member_id
                    && j.agent_id == agent_id
                    && j.node_id == node_id
                    && j.lease_epoch == lease_epoch
                    && j.submission_id == submission_id
            })
            .cloned())
    }

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        let mut state = self.0.lock().unwrap();
        // Enforce DB-level strict lease equality exactly like `external_verifier.rs:356`.
        let holder = state.leaf.as_ref().and_then(|l| l.claimed_by.as_deref());
        if holder != Some(req.agent_id.as_str()) {
            return Err(DataError::Conflict("db lease agent_id mismatch".into()));
        }
        state.reserved_agent_ids.push(req.agent_id.clone());
        let rec = ExternalVerificationJobRecord {
            job_id: req.job_id.clone(),
            operation: req.operation.clone(),
            node_id: req.node_id.clone(),
            task_id: req.task_id.clone(),
            node_version: req.node_version,
            lease_epoch: req.lease_epoch,
            agent_id: req.agent_id.clone(),
            member_id: req.member_id.clone(),
            authenticated_member: req.authenticated_member.clone(),
            instance_session: req.instance_session.clone(),
            submission_id: req.submission_id.clone(),
            explicit_submission: req.explicit_submission,
            request_digest: req.request_digest.clone(),
            payload_json: req.payload_json.clone(),
            verifier_target: req.verifier_target.clone(),
            verifier_request_id: req.verifier_request_id.clone(),
            verifier_request_json: req.verifier_request_json.clone(),
            status: "QUEUED".into(),
            pending: true,
            result_json: None,
            created_at: req.now,
            updated_at: req.now,
            ..Default::default()
        };
        state.jobs.insert(rec.job_id.clone(), rec.clone());
        Ok(ReserveExternalJobOutcome {
            record: rec,
            inserted: true,
        })
    }

    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let Some(job) = state.jobs.get_mut(job_id) else {
            return Ok(None);
        };
        job.verifier_request_id = verifier_request_id.to_owned();
        job.verifier_request_json = verifier_request_json.to_owned();
        job.updated_at = now;
        Ok(Some(job.clone()))
    }

    async fn abort_reserved_external_job(&self, _: &str, _: &str, _: i32) -> Result<(), DataError> {
        Ok(())
    }
    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(self.0.lock().unwrap().jobs.get(job_id).cloned())
    }
    async fn list_pending_external_jobs(
        &self,
        _: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn touch_external_job(&self, _: &str, _: f64) -> Result<(), DataError> {
        Ok(())
    }
    async fn replace_decomposition_plan(
        &self,
        _: &ExternalVerificationJobRecord,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }
    async fn complete_external_job(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }
    async fn commit_verified_proof_and_complete_job(
        &self,
        _: &CommitVerifiedProofRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        Err(DataError::NotFound("unused".into()))
    }
    async fn commit_decomposition_and_complete_job(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        Err(DataError::NotFound("unused".into()))
    }
    async fn commit_decomposition_with_metrics_status(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &pm_domain::VerificationMetrics,
        _: f64,
    ) -> Result<(ExternalVerificationJobRecord, bool), DataError> {
        Err(DataError::NotFound("unused".into()))
    }
    async fn commit_mock_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        Err(DataError::NotFound("unused".into()))
    }
    async fn skip_superseded_delivery_verifications(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<u64, DataError> {
        Ok(0)
    }
    async fn list_active_delivery_verifications(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(Vec::new())
    }
    async fn touch_delivery_verification(&self, _: &str, _: &str) -> Result<(), DataError> {
        Ok(())
    }
    async fn mark_delivery_dispatched(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DataError> {
        Ok(())
    }
    async fn record_delivery_verification_outcome(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&Value>,
    ) -> Result<(), DataError> {
        Ok(())
    }
}

struct StubApi;

#[async_trait]
impl ExternalVerifierApi for StubApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean4-mathlib"))
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        Ok(payload.request.request_id.clone())
    }
    async fn enqueue_trusted_request(
        &self,
        req: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Ok(req.request_id.clone())
    }
    async fn poll_trusted_status(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        Ok(TrustedJobStatus::Pending {
            state: "QUEUED".into(),
        })
    }
}

fn alice_codex_leaf() -> LeafVerificationContext {
    LeafVerificationContext {
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        backend: "lean".into(),
        status: "LEASED".into(),
        node_version: 1,
        lease_epoch: 3,
        claimed_by: Some("alice:codex".into()),
        lease_expires_at: Some(2000.0),
        model_id: "unknown".into(),
        max_verify_attempts: Some(5),
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: "True".into(),
        node_imports: vec![],
        task_imports: vec![],
        allowed_imports: vec![],
        shared_prelude: String::new(),
        module_name: "Demo".into(),
        deps: vec![],
    }
}

fn draft_input(
    operation: &str,
    member_id: &str,
    agent_id: &str,
    instance_session: Option<&str>,
    explicit_submission: bool,
) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: operation.into(),
        node_id: "n-1".into(),
        member_id: member_id.into(),
        authenticated_member: Some(member_id.into()),
        primary_role: Some("prover".into()),
        instance_session: instance_session.map(str::to_owned),
        agent_id: agent_id.into(),
        proof_body: "trivial".into(),
        helpers: String::new(),
        imports: None,
        verifier_channel: pm_domain::VerifierChannel::Default,
        modules: None,
        lease_epoch: None,
        submission_id: explicit_submission.then(|| "sub-1".into()),
        explicit_submission,
        request_digest: "a".repeat(64),
        payload_json: "{}".into(),
        lease_ttl_seconds: 1800.0,
        now: 1000.0,
    }
}

#[tokio::test]
async fn verify_draft_human_member_prefix_matches_own_cli_lease_and_enforces_fencing() {
    let repo = DraftLeaseRepo::default();
    repo.0.lock().unwrap().leaf = Some(alice_codex_leaf());
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(StubApi));

    // (a) Non-instance human `alice` omitting `agent_id` matches `alice:codex` and passes
    // exact holder `alice:codex` into `reserve_external_job` (passing DB-level fencing).
    let ok = bridge
        .dispatch_mcp_proof(draft_input("verify_draft", "alice", "alice", None, false))
        .await
        .expect("human verify_draft should match own alice:codex lease");
    assert!(ok.pending);
    assert_eq!(
        repo.0.lock().unwrap().reserved_agent_ids,
        vec!["alice:codex".to_string()]
    );

    // (b) Scoped instance `alice:bot1` (instance_session = Some) STILL gets 409 Conflict.
    let inst_err = bridge
        .dispatch_mcp_proof(draft_input(
            "verify_draft",
            "alice",
            "alice:bot1",
            Some("inst-hash"),
            false,
        ))
        .await
        .unwrap_err();
    assert!(matches!(inst_err, DomainError::Conflict(_)));

    // (b2) Even if a scoped instance passes bare `agent_id == member_id`, instance_session blocks prefix match.
    let inst_bare_err = bridge
        .dispatch_mcp_proof(draft_input(
            "verify_draft",
            "alice",
            "alice",
            Some("inst-hash"),
            false,
        ))
        .await
        .unwrap_err();
    assert!(matches!(inst_bare_err, DomainError::Conflict(_)));

    // (c) Final `submit_proof` from human `alice` STILL gets 409 Conflict unless exact `alice:codex`.
    let submit_err = bridge
        .dispatch_mcp_proof(draft_input("submit_proof", "alice", "alice", None, false))
        .await
        .unwrap_err();
    assert!(matches!(submit_err, DomainError::Conflict(_)));

    // (d) Different member `bob` and non-colon prefix `al` STILL get 409 Conflict.
    for other in ["bob", "al"] {
        let err = bridge
            .dispatch_mcp_proof(draft_input("verify_draft", other, other, None, false))
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)), "member={other}");
    }

    // (e) Explicit submission_id verify_draft still requires exact agent_id.
    let explicit_err = bridge
        .dispatch_mcp_proof(draft_input("verify_draft", "alice", "alice", None, true))
        .await
        .unwrap_err();
    assert!(matches!(explicit_err, DomainError::Conflict(_)));
}
