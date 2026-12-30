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

#[test]
fn structured_operation_binds_the_plan_and_client_version_but_not_the_clock() {
    let original = execute(100.);
    let receipt = original.replan_operation("plan-1").unwrap();
    assert_eq!(execute(200.).replan_operation("plan-1").unwrap(), receipt);
    assert!(matches!(
        original.replan_operation("bad id"),
        Err(DomainError::BadRequest(_))
    ));
    for change in [
        ReplanGlueVerifyInput {
            expected_version: Some(1),
            ..original.clone()
        },
        ReplanGlueVerifyInput {
            keep_children: vec!["k".into()],
            ..original.clone()
        },
        ReplanGlueVerifyInput {
            shared_child_ids: vec!["s".into()],
            ..original.clone()
        },
        ReplanGlueVerifyInput {
            children: vec![],
            ..original.clone()
        },
        ReplanGlueVerifyInput {
            glue_proof: "by exact k".into(),
            ..original.clone()
        },
        ReplanGlueVerifyInput {
            glue_helpers: "-- changed".into(),
            ..original.clone()
        },
    ] {
        assert_ne!(
            change.replan_operation("plan-1").unwrap().request_digest,
            receipt.request_digest
        );
    }
}

#[tokio::test]
async fn stale_structured_version_never_reserves_or_dispatches() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone());
    let mut input = execute(100.);
    input.expected_version = Some(2);
    assert!(matches!(
        bridge.verify_replan_glue(input).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(repo.0.lock().unwrap().jobs.is_empty());
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 0);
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

#[tokio::test]
async fn replan_timeout_and_restart_reuse_one_reservation_and_never_apply_in_background() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone())
        .with_glue_inline_wait(Duration::from_millis(50));
    let (a, b) = tokio::join!(
        bridge.verify_replan_glue(execute(100.0)),
        bridge.verify_replan_glue(execute(100.0)),
    );
    let first = queued(a.unwrap());
    assert_eq!(first, queued(b.unwrap()));
    let id = first["job_id"].as_str().unwrap();
    let request = first["request_id"].as_str().unwrap();
    let job = repo.get_external_job(id).await.unwrap().unwrap();
    assert!(job.pending);
    assert_eq!(job.verifier_request_id, request);
    assert_eq!(job.node_version, 1);
    assert_eq!(job.lease_epoch, 0);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Replan, ImportProfile::MathlibRoot),
        1
    );
    assert_eq!(repo.0.lock().unwrap().jobs.len(), 1);
    drop(bridge);

    let next = ExternalVerifierBridge::new(repo.clone(), queue.clone())
        .with_glue_inline_wait(Duration::ZERO);
    assert_eq!(
        first,
        queued(next.verify_replan_glue(execute(125.0)).await.unwrap())
    );
    queue.finish(request, formal_result(true));
    assert_eq!(next.reconcile_pending_mcp_jobs(130.0).await, 1);
    let done = next.poll_mcp_job(id, 131.0).await.unwrap().unwrap();
    assert!(!done.pending);
    let result: Value = serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["verification_only"], true);
    assert_eq!(result["verified"], true);
    assert!(matches!(
        next.verify_replan_glue(execute(132.0)).await.unwrap(),
        ReplanGlueVerifyOutcome::Passed { job_id: Some(replayed), .. } if replayed == id
    ));
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);
    let state = repo.0.lock().unwrap();
    assert!(state.committed_decomps.is_empty() && state.committed_nodes.is_empty());
    assert_eq!(state.leaf, Some(sample_leaf()));
}

#[tokio::test]
async fn replan_lost_ack_and_missing_dispatch_keep_both_ids() {
    for missing in [false, true] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let queue = Arc::new(Queue::default());
        queue.lose_ack.store(!missing, Ordering::Relaxed);
        queue.block_send.store(missing, Ordering::Relaxed);
        let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone())
            .with_glue_inline_wait(Duration::from_millis(50));
        let first = queued(bridge.verify_replan_glue(execute(100.0)).await.unwrap());
        drop(bridge);
        let next = ExternalVerifierBridge::new(repo.clone(), queue.clone())
            .with_glue_inline_wait(Duration::ZERO);
        // A read/sweep cannot re-send even after the dispatch grace period.
        assert_eq!(next.reconcile_pending_mcp_jobs(140.0).await, 0);
        assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);
        let (a, b) = tokio::join!(
            next.verify_replan_glue(execute(141.0)),
            next.verify_replan_glue(execute(141.0)),
        );
        assert_eq!(first, queued(a.unwrap()));
        assert_eq!(first, queued(b.unwrap()));
        assert_eq!(
            queue.enqueues.load(Ordering::Relaxed),
            if missing { 2 } else { 1 }
        );
        assert_eq!(queue.jobs.lock().unwrap().len(), 1);
        assert_eq!(repo.0.lock().unwrap().jobs.len(), 1);
        queue.finish(first["request_id"].as_str().unwrap(), formal_result(true));
        assert_eq!(next.reconcile_pending_mcp_jobs(142.0).await, 1);
    }
}

#[tokio::test]
async fn replan_expiry_requires_a_late_404_and_allows_a_new_attempt() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    queue.block_send.store(true, Ordering::Relaxed);
    let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone())
        .with_glue_inline_wait(Duration::from_millis(50));
    let first = queued(bridge.verify_replan_glue(execute(100.0)).await.unwrap());
    let id = first["job_id"].as_str().unwrap();
    assert_eq!(bridge.reconcile_pending_mcp_jobs(159.0).await, 0);
    *queue.probe_error.lock().unwrap() = Some(DomainError::ServiceUnavailable("offline".into()));
    assert_eq!(bridge.reconcile_pending_mcp_jobs(170.0).await, 0);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(171.0).await, 1);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(172.0).await, 0);
    assert!(repo
        .get_external_job(id)
        .await
        .unwrap()
        .unwrap()
        .is_retryable_failure());
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);

    let next = queued(bridge.verify_replan_glue(execute(173.0)).await.unwrap());
    assert_ne!(first["job_id"], next["job_id"]);
    assert_ne!(first["request_id"], next["request_id"]);
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn replan_reuses_only_the_current_authorized_attempt_and_scope() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let mut input = execute(100.0);
    input.actor.role = "prover".into();
    assert!(matches!(
        bridge.verify_replan_glue(input.clone()).await,
        Err(DomainError::Forbidden(_))
    ));
    input.operation = "propose_replan".into();
    input.instance_session = Some("instance-a".into());
    let first = queued(bridge.verify_replan_glue(input.clone()).await.unwrap());
    queue.finish(
        first["request_id"].as_str().unwrap(),
        TrustedJobStatus::Exhausted,
    );
    assert_eq!(bridge.reconcile_pending_mcp_jobs(102.0).await, 1);
    let (a, b) = tokio::join!(
        bridge.verify_replan_glue(input.clone()),
        bridge.verify_replan_glue(input.clone()),
    );
    let second = queued(a.unwrap());
    assert_eq!(second, queued(b.unwrap()));
    assert_ne!(second["request_id"], first["request_id"]);
    queue.finish(second["request_id"].as_str().unwrap(), formal_result(false));
    for _ in 0..2 {
        assert!(matches!(
            bridge.verify_replan_glue(input.clone()).await.unwrap(),
            ReplanGlueVerifyOutcome::Rejected(value) if value["job_id"] == second["job_id"]
        ));
    }
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 2);

    input.instance_session = Some("instance-b".into());
    let other = queued(bridge.verify_replan_glue(input.clone()).await.unwrap());
    assert_ne!(other["job_id"], second["job_id"]);
    repo.0.lock().unwrap().leaf.as_mut().unwrap().node_version = 2;
    let next = queued(bridge.verify_replan_glue(input.clone()).await.unwrap());
    assert_ne!(other["job_id"], next["job_id"]);
    *queue.replay_scope.lock().unwrap() = json!(["another-worker"]);
    let scoped = queued(bridge.verify_replan_glue(input.clone()).await.unwrap());
    assert_ne!(next["job_id"], scoped["job_id"]);
    queue.finish(
        scoped["request_id"].as_str().unwrap(),
        TrustedJobStatus::Completed {
            outcome: "passed".into(),
            verified: true,
            trusted: false,
            failure_class: None,
            receipt_json: json!({}),
        },
    );
    assert!(matches!(
        bridge.verify_replan_glue(input).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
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
    assert_eq!(
        a.import_metrics
            .count(ImportPath::Replan, ImportProfile::MathlibRoot)
            + b.import_metrics
                .count(ImportPath::Replan, ImportProfile::MathlibRoot),
        queue.enqueues.load(Ordering::Relaxed) as u64
    );
}

#[tokio::test]
async fn replan_lost_ack_and_terminal_infrastructure_retries() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    queue.lose_ack.store(true, Ordering::Relaxed);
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
