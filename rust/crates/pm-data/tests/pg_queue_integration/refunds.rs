#[tokio::test]
async fn complete_external_job_refund_verify_attempts_is_atomic_idempotent_and_epoch_fenced() {
    let Some(f) = queue_cas_fixture("pm_ext_refund", 4).await else {
        return;
    };
    let t0 = 1_700_000_000.0;
    f.insert_task("t-ref").await;
    f.insert_open_node("t-ref", "n-ref").await;
    let lease1 = f.claim("n-ref", "Ada:1", "Ada", t0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'n-ref'")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // 1. Reserve verify_draft -> consumes budget (1/1).
    let draft1 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd001),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d1",
        t0 + 1.0,
    );
    assert!(f.repo.reserve_external_job(&draft1).await.unwrap().inserted);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // Mismatched expected_request_json neither settles nor refunds.
    let mismatch = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            "{\"request_id\":\"wrong\"}",
            r#"{"ok":false,"compiler_checked":false,"retryable":true}"#,
            true,
            t0 + 2.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(mismatch.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // 2. Settling verify_draft with refund_verify_attempt=true atomically refunds 1 -> 0.
    let settled1 = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            &draft1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 3.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled1.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);

    // 3. Budget is restored, so a second verify_draft succeeds under max_verify_attempts=1.
    let draft2 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd002),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d2",
        t0 + 4.0,
    );
    assert!(f.repo.reserve_external_job(&draft2).await.unwrap().inserted);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // 4. Idempotent replay of already-settled draft1 with refund_verify_attempt=true must NOT double-refund!
    let replay1 = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            &draft1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 5.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!replay1.pending);
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "replaying already-settled infra_fault must not double-refund"
    );

    // 5. Settling draft2 with refund_verify_attempt=false (compiler-checked PROOF_REJECTED) keeps budget spent.
    let settled2 = f
        .repo
        .complete_external_job(
            &draft2.job_id,
            &draft2.verifier_request_json,
            r#"{"ok":false,"compiler_checked":true,"execution_class":"PROOF_REJECTED","retryable":false}"#,
            false,
            t0 + 8.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled2.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    let draft3 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd004),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d3",
        t0 + 9.0,
    );
    assert!(matches!(
        f.repo.reserve_external_job(&draft3).await,
        Err(DataError::Conflict(msg)) if msg.contains("max_verify_attempts")
    ));

    // 6. Stale lease_epoch fencing: reserve a draft on lease1 (bump cap to 2), end lease1,
    //    claim lease2 and consume 1 draft attempt, then settle lease1's draft with refund=true ->
    //    lease2's verify_attempts_used must remain 1.
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-ref'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let stale_draft = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd005),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-stale",
        t0 + 10.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&stale_draft)
            .await
            .unwrap()
            .inserted
    );
    // A final leaves both draft attempts intact until settlement closes the
    // entire lease. A replay with refund=true must not touch its successor.
    let submit1 = external_reserve_req(
        "submit_proof",
        &format!("vj_{:032x}", 0xd003),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-s1",
        t0 + 11.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&submit1)
            .await
            .unwrap()
            .inserted
    );
    assert_eq!(f.verify_attempts_used("n-ref").await, 2);
    let settled_submit = f
        .repo
        .complete_external_job(
            &submit1.job_id,
            &submit1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 12.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled_submit.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);
    assert_eq!(
        f.repo
            .get_lease_status("n-ref", None, t0 + 13.)
            .await
            .unwrap()
            .unwrap()
            .status,
        "OPEN"
    );

    let lease2 = f.claim("n-ref", "Bob:1", "Bob", t0 + 10_000.0).await;
    assert_eq!(lease2.lease_epoch, lease1.lease_epoch + 1);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);
    let lease2_draft = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd006),
        "n-ref",
        "t-ref",
        "Bob:1",
        "Bob",
        lease2.lease_epoch,
        lease2.version,
        "sub-l2",
        t0 + 10_001.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&lease2_draft)
            .await
            .unwrap()
            .inserted
    );
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    f.repo
        .complete_external_job(
            &submit1.job_id,
            &submit1.verifier_request_json,
            "{}",
            true,
            t0 + 10_002.,
        )
        .await
        .unwrap();
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "a replayed final cannot refund a new lease"
    );
    let settled_stale = f
        .repo
        .complete_external_job(
            &stale_draft.job_id,
            &stale_draft.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 10_002.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled_stale.pending);
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "stale lease_epoch infra_fault refund must not decrement new claimant's verify_attempts_used"
    );

    f.cleanup().await;
}
