#[tokio::test]
async fn preflight_pending_keeps_active_and_retries_same_request() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            TrustedJobStatus::Pending {
                state: "queued".into(),
            },
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Pending
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Applied
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_not_found_enqueues_then_retries_after_backoff() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(Mutex::new(None), Vec::new(), AtomicUsize::new(0)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Enqueued
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Applied
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_infra_fault_not_run_and_untrusted_rejection_retry_past_three_attempts() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            completed(Some("infra_fault"), true),
            completed(Some("not_run"), true),
            completed(Some("proof_rejected"), false),
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    for attempt in 1..=3 {
        bridge.reconcile_merge(&mut String::new()).await.unwrap();
        assert_eq!(verifier.2.load(Ordering::SeqCst), attempt);
        let (status, source) = task_merge_state(&pool, "L-test").await;
        assert_eq!(status, "ACTIVE");
        assert!(source.is_none());
        assert!(repo.next_merge_task("").await.unwrap().is_some());
        bridge.reconcile_merge(&mut String::new()).await.unwrap();
        assert_eq!(
            verifier.2.load(Ordering::SeqCst),
            attempt,
            "backoff must suppress polling"
        );
        tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
    }
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 4);
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert!(source.is_some());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_trusted_proof_rejected_is_terminal() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(Some("proof_rejected"), true)],
        AtomicUsize::new(0),
    ));
    ExternalVerifierBridge::new(repo.clone(), verifier)
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "MERGE_FAILED");
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_exhausted_retry_resets_on_new_generation() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![TrustedJobStatus::Exhausted],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    sqlx::query("UPDATE tasks SET merge_version=2 WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_pending_after_transient_faults_does_not_sleep_exponential_backoff() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            completed(Some("infra_fault"), true),
            completed(Some("infra_fault"), true),
            TrustedJobStatus::Pending {
                state: "queued".into(),
            },
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    // Attempt 1 fault -> 1s backoff; attempt 2 fault -> 2s backoff.
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Attempt 3 returns Pending: must poll again after 1s, NOT 4s exponential backoff.
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 3);
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 4);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
