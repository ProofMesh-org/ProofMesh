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
