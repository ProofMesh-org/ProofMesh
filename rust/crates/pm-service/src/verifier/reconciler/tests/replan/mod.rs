use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

mod faults;

/// A durable queue shared by independent Host bridges. A duplicate enqueue
/// must match the complete payload, not just the request ID.
#[derive(Default)]
struct Queue {
    jobs: Mutex<HashMap<String, (VerifierLeanPayload, TrustedJobStatus)>>,
    enqueues: AtomicUsize,
    block_send: AtomicBool,
    lose_ack: AtomicBool,
    replay_scope: Mutex<Value>,
    probe_error: Mutex<Option<DomainError>>,
    enqueue_error: Mutex<Option<DomainError>>,
}

impl Queue {
    fn finish(&self, id: &str, status: TrustedJobStatus) {
        self.jobs.lock().unwrap().get_mut(id).unwrap().1 = status;
    }
}

#[async_trait]
impl ExternalVerifierApi for Queue {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }

    fn lean_replay_scope(&self) -> Value {
        self.replay_scope.lock().unwrap().clone()
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.enqueues.fetch_add(1, Ordering::Relaxed);
        if let Some(error) = self.enqueue_error.lock().unwrap().take() {
            return Err(error);
        }
        if self.block_send.swap(false, Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        tokio::task::yield_now().await; // allow two probes to miss the same dispatch
        let mut jobs = self.jobs.lock().unwrap();
        let id = &payload.request.request_id;
        assert_eq!(id, &payload.request.delivery_id);
        assert!(is_valid_verifier_identifier(id));
        if let Some((prior, _)) = jobs.get(id) {
            assert_eq!(prior, payload);
            return Ok("replayed".into());
        }
        jobs.insert(
            id.clone(),
            (
                payload.clone(),
                TrustedJobStatus::Pending {
                    state: "queued".into(),
                },
            ),
        );
        if self.lose_ack.swap(false, Ordering::Relaxed) {
            return Err(DomainError::ServiceUnavailable("lost ACK".into()));
        }
        Ok("enqueued".into())
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!()
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if let Some(error) = self.probe_error.lock().unwrap().take() {
            return Err(error);
        }
        let jobs = self.jobs.lock().unwrap();
        let (payload, status) = jobs
            .get(&request.request_id)
            .ok_or_else(|| DomainError::NotFound(request.request_id.clone()))?;
        assert_eq!(&payload.request, request);
        Ok(status.clone())
    }
}

fn approval() -> ReplanGlueVerifyInput {
    let req = sample_decomp_input("submit_refinement", None, "").commit_req;
    ReplanGlueVerifyInput {
        operation: "approve_replan_proposal".into(),
        actor: pm_domain::PlannerActor {
            role: "planner".into(),
            member_id: Some("Reviewer".into()),
        },
        agent_id: None,
        instance_session: None,
        now: 100.0,
        operation_id: None,
        proposal_id: Some("rp-1".into()),
        proposal_proposer: None,
        target_node_id: req.parent_node_id,
        expected_version: Some(1),
        keep_children: vec![],
        shared_child_ids: vec![],
        children: req.children,
        glue_proof: req.glue_proof,
        glue_helpers: req.glue_helpers,
    }
}

fn pending(outcome: ReplanGlueVerifyOutcome) -> String {
    let ReplanGlueVerifyOutcome::Pending(payload) = outcome else {
        panic!("unexpected approval outcome: {outcome:?}");
    };
    payload["request_id"].as_str().unwrap().to_owned()
}

fn execute(now: f64) -> ReplanGlueVerifyInput {
    ReplanGlueVerifyInput {
        operation: "replan_node".into(),
        proposal_id: None,
        expected_version: None,
        now,
        ..approval()
    }
}

fn queued(outcome: ReplanGlueVerifyOutcome) -> Value {
    let ReplanGlueVerifyOutcome::Pending(payload) = outcome else {
        panic!("expected a recoverable replan job: {outcome:?}");
    };
    assert_eq!(payload["pending"], true);
    assert_eq!(payload["retryable"], true);
    assert_eq!(payload["error_code"], "REPLAN_VERIFICATION_PENDING");
    assert!(payload["job_id"].as_str().unwrap().starts_with("vj_"));
    payload
}

// Keep the original libtest paths for these cases.
include!("structured.rs");
include!("recovery.rs");
include!("approvals.rs");
