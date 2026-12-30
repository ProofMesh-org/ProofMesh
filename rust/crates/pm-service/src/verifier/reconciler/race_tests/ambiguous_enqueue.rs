#[tokio::test]
async fn ambiguous_enqueue_and_missing_status_retain_proof_but_rejection_aborts() {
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

    // 2) Proof enqueue 503 + compensating status 404 -> retain the original identity.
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
    assert!(repo2.0.lock().unwrap().aborted.is_empty());
    assert_eq!(repo2.0.lock().unwrap().jobs.len(), 1);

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
