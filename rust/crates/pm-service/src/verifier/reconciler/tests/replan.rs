use super::*;

/// A durable queue shared by independent Host bridges. A duplicate enqueue
/// must match the complete payload, not just the request ID.
#[derive(Default)]
struct Queue {
    jobs: Mutex<HashMap<String, (VerifierLeanPayload, TrustedJobStatus)>>,
    lose_ack: std::sync::atomic::AtomicBool,
    replay_scope: Mutex<Value>,
    probe_error: Mutex<Option<DomainError>>,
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
        if self
            .lose_ack
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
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
        proposal_id: Some("rp-1".into()),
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

#[tokio::test]
async fn replan_concurrent_approvals_reuse_only_the_same_obligation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let a = ExternalVerifierBridge::new(repo.clone(), queue.clone());
    let b = ExternalVerifierBridge::new(repo.clone(), queue.clone());
    let (left, right) = tokio::join!(
        a.verify_replan_glue(approval()),
        b.verify_replan_glue(approval())
    );
    let id = pending(left.unwrap());
    assert_eq!(pending(right.unwrap()), id);
    assert_eq!(queue.jobs.lock().unwrap().len(), 1);

    queue.finish(&id, formal_result(false));
    assert!(matches!(
        a.verify_replan_glue(approval()).await.unwrap(),
        ReplanGlueVerifyOutcome::Rejected(_)
    ));
    assert_eq!(queue.jobs.lock().unwrap().len(), 1);

    let mut other = approval();
    other.proposal_id = Some("rp-2".into());
    assert_ne!(pending(b.verify_replan_glue(other).await.unwrap()), id);
    let mut changed = approval();
    changed.glue_proof = "by decide".into();
    assert_ne!(pending(a.verify_replan_glue(changed).await.unwrap()), id);

    repo.0.lock().unwrap().leaf.as_mut().unwrap().node_version = 2;
    assert!(matches!(
        a.verify_replan_glue(approval()).await.unwrap(),
        ReplanGlueVerifyOutcome::Stale { .. }
    ));
    let mut next = approval();
    next.expected_version = Some(2);
    assert_ne!(pending(a.verify_replan_glue(next).await.unwrap()), id);
    assert_eq!(queue.jobs.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn replan_lost_ack_and_terminal_infrastructure_retries() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    queue
        .lose_ack
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bridge = ExternalVerifierBridge::new(repo, queue.clone());
    assert!(matches!(
        bridge.verify_replan_glue(approval()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let first = pending(bridge.verify_replan_glue(approval()).await.unwrap());
    assert_eq!(queue.jobs.lock().unwrap().len(), 1);

    queue.finish(&first, TrustedJobStatus::Exhausted);
    let second = pending(bridge.verify_replan_glue(approval()).await.unwrap());
    assert_ne!(second, first);
    queue.finish(
        &second,
        TrustedJobStatus::Completed {
            outcome: "infra_fault".into(),
            trusted: true,
            verified: false,
            failure_class: Some("timeout".into()),
            receipt_json: json!({}),
        },
    );
    let third = pending(bridge.verify_replan_glue(approval()).await.unwrap());
    assert_eq!(
        pending(bridge.verify_replan_glue(approval()).await.unwrap()),
        third
    );
    queue.finish(&third, formal_result(true));
    assert!(matches!(
        bridge.verify_replan_glue(approval()).await.unwrap(),
        ReplanGlueVerifyOutcome::Passed { .. }
    ));
    assert_eq!(queue.jobs.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn replan_approval_requires_a_valid_status_in_the_current_scope() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let bridge = ExternalVerifierBridge::new(repo, queue.clone());
    let id = pending(bridge.verify_replan_glue(approval()).await.unwrap());
    queue.finish(&id, formal_result(true));

    // Neither transport failures nor invalid receipts count as a missing job.
    for error in [
        DomainError::ServiceUnavailable("transport".into()),
        DomainError::Internal("receipt binding mismatch".into()),
    ] {
        *queue.probe_error.lock().unwrap() = Some(error);
        assert!(bridge.verify_replan_glue(approval()).await.is_err());
        assert_eq!(queue.jobs.lock().unwrap().len(), 1);
    }
    *queue.replay_scope.lock().unwrap() = json!(["new-worker", ["Mathlib"]]);
    let changed = pending(bridge.verify_replan_glue(approval()).await.unwrap());
    assert_ne!(changed, id);
    assert_eq!(queue.jobs.lock().unwrap().len(), 2);
}
