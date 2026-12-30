struct ConstantSecrets;
impl SecretGenerator for ConstantSecrets {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        Ok(vec![0x5a; len])
    }
}

#[tokio::test]
async fn prover_pulse_negative_caches_expired_sessions_without_blocking_live_or_reattached_sessions(
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_db = Arc::new(Mutex::new(false));
    let sessions = Arc::new(Mutex::new(HashSet::new()));
    let repo = StubAccountRepo {
        active_prover_sessions: sessions.clone(),
        prover_pulse_calls: calls.clone(),
        fail_prover_pulse_db: fail_db.clone(),
        ..Default::default()
    };
    let svc = ProverInstanceService::new(repo, 4)
        .with_secrets(Arc::new(ConstantSecrets))
        .with_negative_cache(16, Duration::from_secs(30));

    // 1. Unknown/expired session_hash hits DB once, then serves Forbidden from negative cache.
    let expired_hash = "deadbeef_expired_session_hash";
    assert!(matches!(
        svc.pulse(expired_hash, false, 100.0).await,
        Err(DomainError::Forbidden(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for t in [101.0, 110.0, 129.0] {
        assert!(matches!(
            svc.pulse(expired_hash, false, t).await,
            Err(DomainError::Forbidden(_))
        ));
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "repeated expired heartbeats must not open PG read-write transactions"
    );
    // After TTL expiry, DB is queried again.
    assert!(matches!(
        svc.pulse(expired_hash, false, 131.0).await,
        Err(DomainError::Forbidden(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 2. DB error is never negative-cached.
    let db_err_hash = "transient_db_err_session";
    *fail_db.lock().unwrap() = true;
    assert!(matches!(
        svc.pulse(db_err_hash, false, 200.0).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    *fail_db.lock().unwrap() = false;
    sessions.lock().unwrap().insert(db_err_hash.to_owned());
    let ok = svc
        .pulse(db_err_hash, false, 200.5)
        .await
        .expect("transient DB failure must not poison negative cache");
    assert!(!ok.stop);
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    // 3. Active heartbeats always reach DB; disconnect succeeds once and caches stragglers.
    let attached = svc.attach("Ada", "issuer", 1, 300.0).await.unwrap();
    let live_hash = sha256_hex(&attached.token);
    let beat1 = svc.pulse(&live_hash, false, 305.0).await.unwrap();
    let beat2 = svc.pulse(&live_hash, false, 310.0).await.unwrap();
    assert!(!beat1.stop && !beat2.stop);
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    let bye = svc.pulse(&live_hash, true, 315.0).await.unwrap();
    assert!(bye.stop);
    assert_eq!(calls.load(Ordering::SeqCst), 7);

    // Follow-up heartbeat after disconnect hits negative cache without DB write tx.
    assert!(matches!(
        svc.pulse(&live_hash, false, 316.0).await,
        Err(DomainError::Forbidden(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 7);

    // 4. Re-attaching clears any negative-cache entry for the issued session_hash.
    let reattached = svc.attach("Ada", "issuer", 1, 317.0).await.unwrap();
    assert_eq!(sha256_hex(&reattached.token), live_hash);
    let beat3 = svc.pulse(&live_hash, false, 318.0).await.unwrap();
    assert!(!beat3.stop);
    assert_eq!(calls.load(Ordering::SeqCst), 8);
}
