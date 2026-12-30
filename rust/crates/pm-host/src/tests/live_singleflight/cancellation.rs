#[tokio::test]
async fn leader_cancellation_hands_off_to_follower_and_drains_map() {
    let coalescer = Arc::new(InFlightLiveCoalescer::default());
    let key = LiveCoalesceKey {
        sections_index: 3,
        tier_digest: "digest-1".into(),
        scope: PrivateScope::SharedMember,
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };

    let leader_entered = Arc::new(Barrier::new(2));
    let b1 = leader_entered.clone();
    let c1 = coalescer.clone();
    let k1 = key.clone();
    let leader = tokio::spawn(async move {
        c1.get_or_load(k1, async move {
            b1.wait().await;
            std::future::pending::<Result<LiveSnapshot, DomainError>>().await
        })
        .await
    });

    leader_entered.wait().await;
    assert_eq!(coalescer.in_flight_len(), 1);

    let c2 = coalescer.clone();
    let k2 = key.clone();
    let follower = tokio::spawn(async move {
        c2.get_or_load(k2, async move {
            Ok(LiveSnapshot {
                payload: serde_json::json!({"ok": true, "from": "follower"}),
                etag: "W/\"follower\"".into(),
            })
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(coalescer.in_flight_len(), 1);

    // Abort leader mid-flight: follower takes over cleanly without hanging.
    leader.abort();
    let _ = leader.await;

    let (resp, hit) = tokio::time::timeout(Duration::from_secs(1), follower)
        .await
        .expect("follower must not hang after leader cancel")
        .unwrap()
        .unwrap();
    assert!(!hit, "follower executed the takeover load");
    assert_eq!(resp.etag, "W/\"follower\"");
    assert_eq!(coalescer.in_flight_len(), 0);

    // Cancelling the sole caller also drains the map to 0 (zero leaks).
    let sole_entered = Arc::new(Barrier::new(2));
    let b2 = sole_entered.clone();
    let c3 = coalescer.clone();
    let k3 = key.clone();
    let sole = tokio::spawn(async move {
        c3.get_or_load(k3, async move {
            b2.wait().await;
            std::future::pending::<Result<LiveSnapshot, DomainError>>().await
        })
        .await
    });
    sole_entered.wait().await;
    assert_eq!(coalescer.in_flight_len(), 1);
    sole.abort();
    let _ = sole.await;
    assert_eq!(coalescer.in_flight_len(), 0);

    // Errors detach immediately so the next caller retries fresh.
    let err = coalescer
        .get_or_load(key.clone(), async {
            Err(DomainError::ServiceUnavailable("transient".into()))
        })
        .await
        .expect_err("error propagates");
    assert!(matches!(err, DomainError::ServiceUnavailable(_)));
    assert_eq!(coalescer.in_flight_len(), 0);

    let (recovered, hit) = coalescer
        .get_or_load(key, async {
            Ok(LiveSnapshot {
                payload: serde_json::json!({"ok": true}),
                etag: "W/\"recovered\"".into(),
            })
        })
        .await
        .expect("retry succeeds");
    assert!(!hit);
    assert_eq!(recovered.etag, "W/\"recovered\"");
    assert_eq!(coalescer.in_flight_len(), 0);
}
