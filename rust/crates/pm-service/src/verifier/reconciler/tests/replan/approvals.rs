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
