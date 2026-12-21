use super::*;
use pm_domain::LeafVerificationContext;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct MemState {
    leaf: Option<LeafVerificationContext>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    committed_nodes: Vec<String>,
    deliveries: Vec<DeliveryVerificationCandidate>,
    delivery_outcomes: HashMap<(String, String), (String, String)>,
}

#[derive(Clone, Default)]
struct MemRepo(Arc<Mutex<MemState>>);

#[async_trait]
impl ExternalVerifierRepository for MemRepo {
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

    async fn insert_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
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
        Ok(rec)
    }

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(self.0.lock().unwrap().jobs.get(job_id).cloned())
    }

    async fn list_pending_external_jobs(
        &self,
        _limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|j| j.pending)
            .cloned()
            .collect())
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let Some(job) = state.jobs.get_mut(job_id) else {
            return Ok(None);
        };
        job.status = "DONE".into();
        job.pending = false;
        job.result_json = Some(result_json.to_owned());
        job.updated_at = now;
        Ok(Some(job.clone()))
    }

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        self.0
            .lock()
            .unwrap()
            .committed_nodes
            .push(commit_req.node_id.clone());
        let result_json = json!({
            "ok": true,
            "verified": true,
            "status": "VERIFIED",
            "submission_id": submission_id,
        })
        .to_string();
        self.complete_external_job(job_id, &result_json, now)
            .await?
            .ok_or_else(|| DataError::NotFound(job_id.into()))
    }

    async fn list_active_delivery_verifications(
        &self,
        _limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .deliveries
            .iter()
            .filter(|d| matches!(d.dispatch_state.as_str(), "pending_dispatch" | "dispatched"))
            .cloned()
            .collect())
    }

    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.environment_id = environment_id.to_owned();
            d.verifier_request_id = request_id.to_owned();
            d.verifier_request_json = Some(request_json.to_owned());
            d.verifier_content_sha256 = Some(verifier_content_sha256.to_owned());
            d.dispatch_state = "dispatched".into();
        }
        Ok(())
    }

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        _outcome: Option<&str>,
        _receipt_json: Option<&Value>,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.dispatch_state = dispatch_state.to_owned();
        }
        state.delivery_outcomes.insert(
            (project_id.to_owned(), delivery_id.to_owned()),
            (dispatch_state.to_owned(), verification_status.to_owned()),
        );
        Ok(())
    }
}

struct FakeApi {
    trusted_enabled: bool,
    draft_enabled: bool,
    trusted_status: Mutex<TrustedJobStatus>,
    draft_status: Mutex<DraftJobStatus>,
    trusted_enqueues: Mutex<Vec<String>>,
    draft_submits: Mutex<usize>,
    fail_enqueue: bool,
}

#[async_trait]
impl ExternalVerifierApi for FakeApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.trusted_enabled.then_some(("lean4:l1", "lean436"))
    }
    fn has_draft(&self) -> bool {
        self.draft_enabled
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if self.fail_enqueue {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        self.trusted_enqueues
            .lock()
            .unwrap()
            .push(payload.request.request_id.clone());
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
        Ok(self.trusted_status.lock().unwrap().clone())
    }
    async fn submit_draft(
        &self,
        _source: &str,
        _signatures: &[String],
    ) -> Result<String, DomainError> {
        let mut n = self.draft_submits.lock().unwrap();
        *n += 1;
        Ok(format!("draft-0000000000000000000000000000000{n}"))
    }
    async fn poll_draft_status(&self, _request_id: &str) -> Result<DraftJobStatus, DomainError> {
        Ok(self.draft_status.lock().unwrap().clone())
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

fn sample_dispatch(op: &str, sub: &str, digest: &str) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: op.into(),
        node_id: "n-1".into(),
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        lease_epoch: Some(2),
        submission_id: Some(sub.into()),
        explicit_submission: true,
        request_digest: digest.into(),
        payload_json:
            json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[10,20,30]})
                .to_string(),
        now: 100.0,
    }
}

#[tokio::test]
async fn submit_proof_commits_only_after_trusted_verified_pass() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: true,
        trusted_status: Mutex::new(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    let job = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", "sub-1", &"a".repeat(64)))
        .await
        .unwrap();
    assert!(job.job_id.starts_with("vj_") && job.job_id.len() == 35);
    assert!(job.pending);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    assert_eq!(*api.draft_submits.lock().unwrap(), 0);

    // Idempotent replay returns same job_id; divergent digest fails with 409.
    let replay = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", "sub-1", &"a".repeat(64)))
        .await
        .unwrap();
    assert_eq!(replay.job_id, job.job_id);
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch("submit_proof", "sub-1", &"b".repeat(64)))
            .await,
        Err(DomainError::Conflict(_))
    ));

    // Transition trusted receipt to verified pass -> poll commits leaf proof.
    *api.trusted_status.lock().unwrap() = TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome":"passed","trusted":true}),
    };
    let done = bridge
        .poll_mcp_job(&job.job_id, 105.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    assert_eq!(done.status, "DONE");
    assert_eq!(repo.0.lock().unwrap().committed_nodes, vec!["n-1"]);
}

#[tokio::test]
async fn verify_draft_routes_to_draft_server_and_never_commits_and_final_fails_closed_without_trusted(
) {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: false,
        draft_enabled: true,
        trusted_status: Mutex::new(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
        draft_status: Mutex::new(DraftJobStatus::Completed {
            outcome: "passed".into(),
        }),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    // Final submit_proof MUST fail closed when only volunteer draft server exists.
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "submit_proof",
                "sub-final",
                &"a".repeat(64)
            ))
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));

    // Draft verification routes to volunteer pm-draft-server and NEVER commits.
    let job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "verify_draft",
            "sub-draft",
            &"c".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(*api.draft_submits.lock().unwrap(), 1);
    let done = bridge
        .poll_mcp_job(&job.job_id, 110.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    let parsed: Value = serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["trusted"], false);
    assert_eq!(parsed["draft_only"], true);
    assert!(repo.0.lock().unwrap().committed_nodes.is_empty());
}

#[tokio::test]
async fn v4_delivery_reconciler_promotes_only_verified_and_defers_when_verifier_down() {
    let leaf_json = r#"{"frozen_statement":"theorem demo : 2 + 2 = 4","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide","source":null,"verification_status":"unverified","work_version":1}"#;
    let cand = DeliveryVerificationCandidate {
        project_id: "alpha".into(),
        delivery_id: "del-1".into(),
        work_id: "w-1".into(),
        work_version: 1,
        bench_id: "lean4-proof".into(),
        manifest_version: "0.1.0".into(),
        delivery_kind: "leaf_proof".into(),
        capability: "lean4:l1".into(),
        environment_id: String::new(),
        verifier_request_id: String::new(),
        verifier_request_json: None,
        delivery_content_sha256: hex::encode(Sha256::digest(leaf_json.as_bytes())),
        verifier_content_sha256: None,
        dispatch_state: "pending_dispatch".into(),
        content: leaf_json.into(),
        work_status: "SUBMITTED".into(),
        review_status: "pending".into(),
        bench_enabled: true,
    };

    // When verifier is down, candidate stays pending_dispatch without failing.
    let repo = MemRepo::default();
    repo.0.lock().unwrap().deliveries.push(cand);
    let down_api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: true,
    });
    let bridge_down = ExternalVerifierBridge::new(repo.clone(), down_api);
    assert_eq!(bridge_down.reconcile_delivery_verifications().await, 0);
    assert_eq!(
        repo.0.lock().unwrap().deliveries[0].dispatch_state,
        "pending_dispatch"
    );

    // Once verifier recovers, pass 1 dispatches, pass 2 reconciles verified receipt.
    let up_api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome":"passed","trusted":true}),
        }),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
    });
    let bridge_up = ExternalVerifierBridge::new(repo.clone(), up_api);
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 1);
    assert_eq!(
        repo.0.lock().unwrap().deliveries[0].dispatch_state,
        "dispatched"
    );
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 1);
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-1".into())),
        Some(&("completed".into(), "verified".into()))
    );
}
