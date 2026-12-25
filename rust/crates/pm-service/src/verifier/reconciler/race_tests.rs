//! Unit tests for ambiguous enqueue failure handling (`C-048`).
use super::*;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionOutcome, CommitDecompositionRequest,
    DecompositionVerificationContext, DeliveryVerificationCandidate, LeafVerificationContext,
    ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct RaceState {
    leaf: Option<LeafVerificationContext>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    aborted: Vec<String>,
}

#[derive(Clone, Default)]
struct RaceRepo(Arc<Mutex<RaceState>>);

#[async_trait]
impl ExternalVerifierRepository for RaceRepo {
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
        node_id: &str,
        _shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        let Some(leaf) = self
            .0
            .lock()
            .unwrap()
            .leaf
            .clone()
            .filter(|c| c.node_id == node_id)
        else {
            return Ok(None);
        };
        Ok(Some(DecompositionVerificationContext {
            leaf,
            shared_children: vec![],
        }))
    }

    async fn find_external_job_by_key(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i32,
        _: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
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
        };
        self.0
            .lock()
            .unwrap()
            .jobs
            .insert(rec.job_id.clone(), rec.clone());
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

    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        _node_id: &str,
        _lease_epoch: i32,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if state.jobs.remove(job_id).is_some() {
            state.aborted.push(job_id.to_owned());
        }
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
        unimplemented!()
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
        unimplemented!()
    }
    async fn complete_external_job(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        unimplemented!()
    }
    async fn commit_verified_proof_and_complete_job(
        &self,
        _: &CommitVerifiedProofRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unimplemented!()
    }
    async fn commit_decomposition_and_complete_job(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unimplemented!()
    }
    async fn commit_mock_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        unimplemented!()
    }
    async fn skip_superseded_delivery_verifications(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<u64, DataError> {
        unimplemented!()
    }
    async fn list_active_delivery_verifications(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        unimplemented!()
    }
    async fn touch_delivery_verification(&self, _: &str, _: &str) -> Result<(), DataError> {
        unimplemented!()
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
        unimplemented!()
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
        unimplemented!()
    }
}

struct FailingApi {
    enqueue_err: DomainError,
    poll_res: Result<TrustedJobStatus, DomainError>,
}

#[async_trait]
impl ExternalVerifierApi for FailingApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }
    async fn enqueue_trusted_lean(&self, _: &VerifierLeanPayload) -> Result<String, DomainError> {
        Err(self.enqueue_err.clone())
    }
    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(self.enqueue_err.clone())
    }
    async fn poll_trusted_status(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.poll_res.clone()
    }
}

fn leaf_fixture() -> LeafVerificationContext {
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

fn proof_input(sub: &str) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: "submit_proof".into(),
        node_id: "n-1".into(),
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: Some(2),
        submission_id: Some(sub.into()),
        explicit_submission: true,
        request_digest: "a".repeat(64),
        payload_json:
            json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[1,2,3]})
                .to_string(),
        lease_ttl_seconds: 1800.0,
        now: 100.0,
    }
}

fn decomp_input(sub: &str) -> McpDecompositionDispatchInput {
    McpDecompositionDispatchInput {
        commit_req: CommitDecompositionRequest {
            operation: "submit_skeleton".into(),
            parent_node_id: "n-1".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(2),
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
            submission_id: Some(sub.into()),
            request_digest: Some("b".repeat(64)),
            now: 100.0,
        },
        submitted_imports: None,
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        explicit_submission: true,
        request_digest: "b".repeat(64),
        auth: crate::auth::AuthContext::default(),
        model_tiers: crate::live::ModelTierCatalog::default(),
    }
}

#[tokio::test]
async fn ambiguous_enqueue_failure_retains_reservation_while_confirmed_404_or_409_aborts() {
    // 1) Proof enqueue 503 + compensating status 503 -> retain reservation.
    let repo1 = RaceRepo::default();
    repo1.0.lock().unwrap().leaf = Some(leaf_fixture());
    let bridge1 = ExternalVerifierBridge::new(
        repo1.clone(),
        Arc::new(FailingApi {
            enqueue_err: DomainError::ServiceUnavailable("enqueue 503".into()),
            poll_res: Err(DomainError::ServiceUnavailable("status 503".into())),
        }),
    );
    assert!(matches!(
        bridge1.dispatch_mcp_proof(proof_input("ambig-1")).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(repo1.0.lock().unwrap().aborted.is_empty());
    assert_eq!(repo1.0.lock().unwrap().jobs.len(), 1);

    // 2) Proof enqueue 503 + compensating status 404 -> abort reservation.
    let repo2 = RaceRepo::default();
    repo2.0.lock().unwrap().leaf = Some(leaf_fixture());
    let bridge2 = ExternalVerifierBridge::new(
        repo2.clone(),
        Arc::new(FailingApi {
            enqueue_err: DomainError::ServiceUnavailable("enqueue 503".into()),
            poll_res: Err(DomainError::NotFound("absent".into())),
        }),
    );
    assert!(matches!(
        bridge2.dispatch_mcp_proof(proof_input("absent-1")).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert_eq!(repo2.0.lock().unwrap().aborted.len(), 1);
    assert!(repo2.0.lock().unwrap().jobs.is_empty());

    // 3) Proof enqueue 409 conflict -> abort reservation immediately.
    let repo3 = RaceRepo::default();
    repo3.0.lock().unwrap().leaf = Some(leaf_fixture());
    let bridge3 = ExternalVerifierBridge::new(
        repo3.clone(),
        Arc::new(FailingApi {
            enqueue_err: DomainError::Conflict("conflict".into()),
            poll_res: Ok(TrustedJobStatus::Pending {
                state: "queued".into(),
            }),
        }),
    );
    assert!(matches!(
        bridge3.dispatch_mcp_proof(proof_input("conflict-1")).await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(repo3.0.lock().unwrap().aborted.len(), 1);

    // 4) Proof enqueue 503 + compensating status Ok(Pending) -> attach & proceed!
    let repo4 = RaceRepo::default();
    repo4.0.lock().unwrap().leaf = Some(leaf_fixture());
    let bridge4 = ExternalVerifierBridge::new(
        repo4.clone(),
        Arc::new(FailingApi {
            enqueue_err: DomainError::ServiceUnavailable("enqueue 503".into()),
            poll_res: Ok(TrustedJobStatus::Pending {
                state: "queued".into(),
            }),
        }),
    );
    let attached = bridge4
        .dispatch_mcp_proof(proof_input("present-1"))
        .await
        .expect("compensating Ok attaches reservation");
    assert!(attached.pending);
    assert!(repo4.0.lock().unwrap().aborted.is_empty());
    let stored = repo4
        .get_external_job(&attached.job_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.verifier_request_id.starts_with("pmjob-"));

    // 5) Decomposition enqueue 503 + compensating status 503 -> retain reservation.
    let repo5 = RaceRepo::default();
    repo5.0.lock().unwrap().leaf = Some(leaf_fixture());
    let bridge5 = ExternalVerifierBridge::new(
        repo5.clone(),
        Arc::new(FailingApi {
            enqueue_err: DomainError::ServiceUnavailable("enqueue 503".into()),
            poll_res: Err(DomainError::ServiceUnavailable("status 503".into())),
        }),
    )
    .with_glue_inline_wait(Duration::ZERO);
    assert!(matches!(
        bridge5
            .dispatch_mcp_decomposition(decomp_input("decomp-ambig"))
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(repo5.0.lock().unwrap().aborted.is_empty());
    assert_eq!(repo5.0.lock().unwrap().jobs.len(), 1);
}
