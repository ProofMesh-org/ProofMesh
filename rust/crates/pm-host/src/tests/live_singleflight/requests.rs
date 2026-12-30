#[tokio::test]
async fn concurrent_shared_member_requests_coalesce_into_single_load() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);

    let handles: Vec<_> = (0..10)
        .map(|i| {
            let name = if i % 2 == 0 { "Alice" } else { "Bob" };
            spawn_live(&service, member_auth(name, "prover"), false, FULL_DASHBOARD)
        })
        .collect();

    repo.wait_for_calls(1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(repo.call_count(), 1, "all 10 callers must share 1 load");
    assert_eq!(service.live_in_flight_len(), 1);

    release.notify_waiters();
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.expect("join").expect("live response"));
    }

    assert_eq!(repo.call_count(), 1);
    assert_eq!(service.live_in_flight_len(), 0);
    let expected_bytes = results[0].json_bytes().expect("bytes");
    for resp in &results[1..] {
        assert_eq!(resp.etag, results[0].etag);
        assert_eq!(resp.json_bytes().expect("bytes"), expected_bytes);
    }
}

#[tokio::test]
async fn sequential_authenticated_requests_always_load_fresh_zero_staleness() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);
    let alice = member_auth("Alice", "prover");

    let first = fetch_live(&service, &alice, false, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 1);
    assert_eq!(service.live_in_flight_len(), 0);

    // Mutate underlying data; immediate sequential private call sees fresh data.
    repo.set_raw(lease_raw(&[("Alice", "lab-model"), ("Bob", "lab-model")]));
    let second = fetch_live(&service, &alice, false, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 2);
    assert_ne!(first.etag, second.etag);

    // Authenticated public=true also stays zero-staleness (bypasses 60s public TTL cache).
    let pub_first = fetch_live(&service, &alice, true, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 3);
    repo.set_raw(lease_raw(&[("Alice", "lab-model")]));
    let pub_second = fetch_live(&service, &alice, true, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 4);
    assert_ne!(pub_first.etag, pub_second.etag);
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn privacy_isolation_partitions_admin_personal_override_shared_public_and_sections() {
    let repo = ControlledLiveRepo::new(lease_raw(&[
        ("Carol", "lab-secret"),
        ("Alice", "lab-secret"),
    ]));
    let release = repo.pause_next_loads();
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-*".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
        ..Default::default()
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, true);

    // Named admin + host token share Admin; Alice + Bob share SharedMember;
    // Carol gets PersonalMember("Carol"); Vera gets Public; Alice(Online) gets
    // a separate section flight. Total: 5 distinct in-flight loads for 7 callers.
    let h_admin = spawn_live(&service, member_auth("Ops", "admin"), false, FULL_DASHBOARD);
    let h_host = spawn_live(&service, host_token_auth(), false, FULL_DASHBOARD);
    let h_carol = spawn_live(
        &service,
        member_auth("Carol", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_alice = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_bob = spawn_live(
        &service,
        member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_vera = spawn_live(
        &service,
        member_auth("Vera", "verifier"),
        false,
        FULL_DASHBOARD,
    );
    let h_online = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        LiveSections::Online,
    );

    repo.wait_for_calls(5).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        repo.call_count(),
        5,
        "expected 5 distinct flights: Admin(Ops+Host), Personal(Carol), Shared(Alice+Bob), Public(Vera), Online(Alice)"
    );
    assert_eq!(service.live_in_flight_len(), 5);

    release.notify_waiters();
    let r_admin = h_admin.await.unwrap().unwrap();
    let r_host = h_host.await.unwrap().unwrap();
    let r_carol = h_carol.await.unwrap().unwrap();
    let r_alice = h_alice.await.unwrap().unwrap();
    let r_bob = h_bob.await.unwrap().unwrap();
    let r_vera = h_vera.await.unwrap().unwrap();
    let r_online = h_online.await.unwrap().unwrap();

    // Admin, Host, and Carol see Carol's personal S-tier override; Alice, Bob, Vera MUST NOT.
    assert_eq!(prover_tier(&r_admin, "Carol"), "S");
    assert_eq!(prover_tier(&r_host, "Carol"), "S");
    assert_eq!(prover_tier(&r_carol, "Carol"), "S");
    assert_eq!(prover_tier(&r_alice, "Carol"), "U");
    assert_eq!(prover_tier(&r_bob, "Carol"), "U");
    assert_eq!(prover_tier(&r_vera, "Carol"), "U");
    assert_eq!(prover_tier(&r_online, "Carol"), "U");
    assert_eq!(r_admin.json_bytes().unwrap(), r_host.json_bytes().unwrap());
    assert_eq!(r_alice.json_bytes().unwrap(), r_bob.json_bytes().unwrap());
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn concurrent_tier_reload_never_serves_pre_reload_inflight_snapshot() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-new")]));
    let release_v1 = repo.pause_next_loads();
    let TestHarness {
        service,
        registry,
        override_index,
    } = build_service(repo.clone(), TierConfig::default(), true, true);

    let h_v1 = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;
    assert_eq!(service.live_in_flight_len(), 1);

    // Publish a new tier generation while v1 is still paused in-flight.
    repo.clear_gate();
    let next_snapshot = TierSnapshot::prepare(TierConfig {
        tier_overrides: vec![("lab-new".into(), "A".into())],
        member_tier_overrides: BTreeMap::new(),
        ..Default::default()
    });
    override_index.record(next_snapshot.digest.clone(), BTreeSet::new());
    registry.tier_resolver.publish(next_snapshot);

    let alice_v2 = member_auth("Alice", "prover");
    let r_v2 = tokio::time::timeout(
        Duration::from_secs(1),
        fetch_live(&service, &alice_v2, false, FULL_DASHBOARD),
    )
    .await
    .expect("post-reload caller must not wait on pre-reload flight")
    .expect("v2 response");
    assert_eq!(prover_tier(&r_v2, "Alice"), "A");
    assert_eq!(repo.call_count(), 2);

    release_v1.notify_waiters();
    h_v1.await.unwrap().expect("v1 completes");
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn unauthorized_and_forbidden_requests_fail_immediately_without_waiting() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), false, true);

    let h_legit = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;

    let anon = AuthContext::default();
    let mut instance_auth = member_auth("Alice", "prover");
    instance_auth.instance_enabled = Some(true);

    for (auth, public, expect_forbidden) in [
        (&anon, false, false),
        (&anon, true, false),
        (&instance_auth, false, true),
    ] {
        let err = tokio::time::timeout(
            Duration::from_millis(200),
            fetch_live(&service, auth, public, FULL_DASHBOARD),
        )
        .await
        .expect("unauthorized/forbidden caller must not block")
        .expect_err("caller must be rejected");
        if expect_forbidden {
            assert!(matches!(err, DomainError::Forbidden(_)), "{err:?}");
        } else {
            assert!(matches!(err, DomainError::Unauthorized(_)), "{err:?}");
        }
    }

    assert_eq!(repo.call_count(), 1);
    release.notify_waiters();
    h_legit
        .await
        .unwrap()
        .expect("legitimate request completes");
    assert_eq!(service.live_in_flight_len(), 0);
}
