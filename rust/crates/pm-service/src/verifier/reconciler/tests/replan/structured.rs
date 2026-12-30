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
