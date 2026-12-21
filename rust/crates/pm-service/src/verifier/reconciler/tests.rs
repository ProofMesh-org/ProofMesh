use super::*;
use pm_domain::{
    DeliveryVerificationCandidate, LeafVerificationContext, ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct MemState {
    leaf: Option<LeafVerificationContext>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    committed_nodes: Vec<String>,
    touched_jobs: Vec<String>,
    aborted_jobs: Vec<String>,
    deliveries: Vec<DeliveryVerificationCandidate>,
    delivery_outcomes: HashMap<(String, String), (String, String)>,
    touched_deliveries: Vec<(String, String)>,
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

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(existing) = state.jobs.values().find(|j| {
            j.operation == req.operation
                && j.member_id == req.member_id
                && j.agent_id == req.agent_id
                && j.node_id == req.node_id
                && j.lease_epoch == req.lease_epoch
                && j.submission_id == req.submission_id
        }) {
            return Ok(ReserveExternalJobOutcome {
                record: existing.clone(),
                inserted: false,
            });
        }
        if let Some(leaf) = state.leaf.as_mut().filter(|l| l.node_id == req.node_id) {
            if let Some(max) = leaf.max_verify_attempts {
                if leaf.verify_attempts_used >= max {
                    return Err(DataError::Conflict("max_verify_attempts exhausted".into()));
                }
            }
            leaf.verify_attempts_used += 1;
        }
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

    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        _lease_epoch: i32,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if state.jobs.remove(job_id).is_some() {
            state.aborted_jobs.push(job_id.to_owned());
            if let Some(leaf) = state.leaf.as_mut().filter(|l| l.node_id == node_id) {
                leaf.verify_attempts_used = (leaf.verify_attempts_used - 1).max(0);
            }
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

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(job) = state.jobs.get_mut(job_id) {
            job.updated_at = now;
        }
        state.touched_jobs.push(job_id.to_owned());
        Ok(())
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
        let mut state = self.0.lock().unwrap();
        if let Some(existing) = state.jobs.get(job_id) {
            if !existing.pending {
                return Ok(existing.clone());
            }
        }
        state.committed_nodes.push(commit_req.node_id.clone());
        if let Some(leaf) = state
            .leaf
            .as_mut()
            .filter(|l| l.node_id == commit_req.node_id)
        {
            leaf.status = "VERIFIED".into();
        }
        let result_json = json!({
            "ok": true,
            "verified": true,
            "status": "VERIFIED",
            "submission_id": submission_id,
        })
        .to_string();
        let job = state
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| DataError::NotFound(job_id.into()))?;
        job.status = "DONE".into();
        job.pending = false;
        job.result_json = Some(result_json);
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn skip_superseded_delivery_verifications(&self) -> Result<u64, DataError> {
        let mut state = self.0.lock().unwrap();
        let mut skipped = 0u64;
        let mut to_record = Vec::new();
        for d in &mut state.deliveries {
            if d.dispatch_state == "pending_dispatch"
                && (d.review_status == "needs_revision" || d.work_version != d.current_work_version)
            {
                d.dispatch_state = "skipped".into();
                skipped += 1;
                to_record.push((d.project_id.clone(), d.delivery_id.clone()));
            }
        }
        for key in to_record {
            state
                .delivery_outcomes
                .insert(key, ("skipped".into(), "unverified".into()));
        }
        Ok(skipped)
    }

    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        _limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .deliveries
            .iter()
            .filter(|d| {
                d.capability == capability
                    && (d.dispatch_state == "dispatched"
                        || (d.dispatch_state == "pending_dispatch"
                            && d.bench_enabled
                            && d.review_status == "pending"
                            && d.work_version == d.current_work_version
                            && matches!(d.work_status.as_str(), "SUBMITTED" | "ACCEPTED")))
            })
            .cloned()
            .collect())
    }

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        self.0
            .lock()
            .unwrap()
            .touched_deliveries
            .push((project_id.to_owned(), delivery_id.to_owned()));
        Ok(())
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
    trusted_status: Mutex<Result<TrustedJobStatus, DomainError>>,
    draft_status: Mutex<DraftJobStatus>,
    trusted_enqueues: Mutex<Vec<String>>,
    draft_submits: Mutex<usize>,
    fail_enqueue: bool,
    enqueue_gate: Option<tokio::sync::Notify>,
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
        self.trusted_status.lock().unwrap().clone()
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

#[tokio::test]
async fn submit_proof_commits_and_replays_cleanly_even_after_lease_closes() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: true,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
        enqueue_gate: None,
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    let job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert!(job.job_id.starts_with("vj_") && job.job_id.len() == 35);
    assert!(job.pending);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    assert_eq!(*api.draft_submits.lock().unwrap(), 0);

    // Different session attempting replay MUST fail with Forbidden BEFORE digest oracle.
    let mut intruder = sample_dispatch("submit_proof", Some("sub-1"), &"b".repeat(64));
    intruder.instance_session = Some("other-session".into());
    assert!(matches!(
        bridge.dispatch_mcp_proof(intruder).await,
        Err(DomainError::Forbidden(_))
    ));

    // Idempotent replay returns same job_id; divergent digest fails with 409.
    let replay = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(replay.job_id, job.job_id);
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "submit_proof",
                Some("sub-1"),
                &"b".repeat(64)
            ))
            .await,
        Err(DomainError::Conflict(_))
    ));

    // Transition trusted receipt to verified pass -> poll commits leaf proof (node -> VERIFIED).
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome":"passed","trusted":true}),
    });
    let done = bridge
        .poll_mcp_job(&job.job_id, 105.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    assert_eq!(done.status, "DONE");
    assert_eq!(repo.0.lock().unwrap().committed_nodes, vec!["n-1"]);

    // Post-commit disconnect replay with explicit `(lease_epoch, submission_id)`
    // MUST still return the settled job even though node is now `VERIFIED`.
    let post_commit_replay = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(post_commit_replay.job_id, job.job_id);
    assert!(!post_commit_replay.pending);
}

#[tokio::test]
async fn implicit_retryable_failure_allows_clean_resubmission_and_404_terminates() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(Err(DomainError::NotFound("purged".into()))),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
        enqueue_gate: None,
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    // Implicit submission (submission_id = None).
    let first = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", None, &"d".repeat(64)))
        .await
        .unwrap();
    // Verifier 404 terminates job as retryable ENV_FAULT instead of starving the queue.
    let settled = bridge
        .poll_mcp_job(&first.job_id, 105.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled.pending);

    // Retrying the identical implicit submission allocates a fresh job instead of returning the dead failure.
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let retry = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", None, &"d".repeat(64)))
        .await
        .unwrap();
    assert_ne!(retry.job_id, first.job_id);
    assert!(retry.pending);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn verify_draft_routes_to_draft_server_and_never_commits_and_final_fails_closed_without_trusted(
) {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: false,
        draft_enabled: true,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        draft_status: Mutex::new(DraftJobStatus::Completed {
            outcome: "passed".into(),
        }),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
        enqueue_gate: None,
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    // Final submit_proof MUST fail closed when only volunteer draft server exists.
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "submit_proof",
                Some("sub-final"),
                &"a".repeat(64)
            ))
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));

    // Draft verification routes to volunteer pm-draft-server and NEVER commits.
    let job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "verify_draft",
            Some("sub-draft"),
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

    // Non-Lean backend tasks MUST be rejected before dispatch.
    repo.0.lock().unwrap().leaf.as_mut().unwrap().backend = "mock".into();
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "verify_draft",
                Some("sub-mock"),
                &"e".repeat(64)
            ))
            .await,
        Err(DomainError::BadRequest(_))
    ));
}

#[tokio::test]
async fn v4_delivery_reconciler_anchors_work_spec_skips_stale_and_defers_with_rotation() {
    let spec = json!({
        "frozen_statement": "theorem demo : 2 + 2 = 4",
        "imports": ["Init"],
        "allowed_imports": ["Init"]
    });
    let valid_json = r#"{"frozen_statement":"theorem demo : 2 + 2 = 4","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide","source":null,"verification_status":"unverified","work_version":1}"#;
    let forged_json = r#"{"frozen_statement":"theorem fake : True","imports":["Init"],"kind":"leaf_proof","proof_body":"by trivial","work_version":1}"#;

    let valid_cand = DeliveryVerificationCandidate {
        project_id: "alpha".into(),
        delivery_id: "del-1".into(),
        work_id: "w-1".into(),
        work_version: 1,
        current_work_version: 1,
        bench_id: "lean4-proof".into(),
        manifest_version: "0.1.0".into(),
        delivery_kind: "leaf_proof".into(),
        capability: "lean4:l1".into(),
        environment_id: String::new(),
        verifier_request_id: String::new(),
        verifier_request_json: None,
        delivery_content_sha256: hex::encode(Sha256::digest(valid_json.as_bytes())),
        verifier_content_sha256: None,
        dispatch_state: "pending_dispatch".into(),
        content: valid_json.into(),
        work_spec: spec.clone(),
        work_status: "SUBMITTED".into(),
        review_status: "pending".into(),
        bench_enabled: true,
    };
    let forged_cand = DeliveryVerificationCandidate {
        delivery_id: "del-forged".into(),
        content: forged_json.into(),
        delivery_content_sha256: hex::encode(Sha256::digest(forged_json.as_bytes())),
        ..valid_cand.clone()
    };
    let stale_cand = DeliveryVerificationCandidate {
        delivery_id: "del-stale".into(),
        work_version: 1,
        current_work_version: 2,
        review_status: "needs_revision".into(),
        ..valid_cand.clone()
    };

    let repo = MemRepo::default();
    repo.0
        .lock()
        .unwrap()
        .deliveries
        .extend([stale_cand, forged_cand, valid_cand]);

    // When verifier is down, stale is skipped, forged is rejected/skipped, and valid rotates/defers.
    let down_api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: true,
        enqueue_gate: None,
    });
    let bridge_down = ExternalVerifierBridge::new(repo.clone(), down_api);
    assert_eq!(bridge_down.reconcile_delivery_verifications().await, 1);
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-stale".into())),
        Some(&("skipped".into(), "unverified".into()))
    );
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-forged".into())),
        Some(&("skipped".into(), "unverified".into()))
    );
    assert_eq!(
        repo.0.lock().unwrap().touched_deliveries,
        vec![("alpha".into(), "del-1".into())]
    );

    // Once verifier recovers, pass 1 dispatches valid delivery, pass 2 marks verified.
    let up_api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome":"passed","trusted":true}),
        })),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
        enqueue_gate: None,
    });
    let bridge_up = ExternalVerifierBridge::new(repo.clone(), up_api);
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 1);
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

#[tokio::test]
async fn trusted_reservation_waits_for_ack_and_recovers_if_ack_was_lost() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        trusted_enabled: true,
        draft_enabled: false,
        trusted_status: Mutex::new(Err(DomainError::NotFound("not yet enqueued".into()))),
        draft_status: Mutex::new(DraftJobStatus::Pending),
        trusted_enqueues: Mutex::new(vec![]),
        draft_submits: Mutex::new(0),
        fail_enqueue: false,
        enqueue_gate: Some(tokio::sync::Notify::new()),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_dispatch("submit_proof", Some("slow"), &"a".repeat(64));
    let (sent, reservation) = tokio::join!(
        biased;
        bridge.dispatch_mcp_proof(input.clone()),
        async {
            // No network acknowledgement yet. Neither the sweep, GET nor a
            // duplicate submission should consume the transient 404.
            let job = repo.list_pending_external_jobs(1).await.unwrap().pop().unwrap();
            assert_eq!(bridge.reconcile_pending_mcp_jobs(102.0).await, 0);
            assert!(bridge.poll_mcp_job(&job.job_id, 103.0).await.unwrap().unwrap().pending);
            assert!(bridge.dispatch_mcp_proof(input).await.unwrap().pending);
            api.enqueue_gate.as_ref().unwrap().notify_one();
            job
        }
    );
    let job = sent.unwrap();
    assert_eq!(job.job_id, reservation.job_id);
    let request_id = api.trusted_enqueues.lock().unwrap()[0].clone();
    let stored = repo.get_external_job(&job.job_id).await.unwrap().unwrap();
    assert_eq!(stored.verifier_request_id, request_id);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);

    // A crash after remote acceptance can leave only the reservation.
    repo.0
        .lock()
        .unwrap()
        .jobs
        .insert(job.job_id.clone(), reservation);
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        verified: true,
        failure_class: None,
        receipt_json: json!({}),
    });
    let recovered = bridge
        .poll_mcp_job(&job.job_id, 140.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!recovered.pending);
    assert_eq!(repo.0.lock().unwrap().committed_nodes.len(), 1);
}
