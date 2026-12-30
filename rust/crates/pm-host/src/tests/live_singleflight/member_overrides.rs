#[tokio::test]
async fn member_override_index_fails_closed_for_untracked_digest() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Carol", "lab-secret")]));
    let release = repo.pause_next_loads();
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-secret".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
        ..Default::default()
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, false);

    let h1 = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h2 = spawn_live(
        &service,
        member_auth("Carol", "prover"),
        false,
        FULL_DASHBOARD,
    );

    repo.wait_for_calls(2).await;
    assert_eq!(
        repo.call_count(),
        2,
        "untracked digest with member_count > 0 must fail closed to per-member flights"
    );

    release.notify_waiters();
    assert_eq!(prover_tier(&h1.await.unwrap().unwrap(), "Carol"), "U");
    assert_eq!(prover_tier(&h2.await.unwrap().unwrap(), "Carol"), "S");
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn shared_member_flight_never_leaks_leader_personal_override_added_mid_flight() {
    // Regression test for P1-1: Alice (leader) and Bob (follower) coalesce on
    // `SharedMember` under T1 (no personal overrides; Alice has active lease on
    // `lab-secret`, global tier "U"). While Alice's I/O is paused, T2 is
    // published adding a personal "S" override for Alice and invalidating the
    // coalescer. When Alice's in-flight load finishes projection under T2, the
    // member-less non-admin `AuthContext` guarantees Bob NEVER sees "S".
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-secret")]));
    let release = repo.pause_next_loads();
    let TestHarness {
        service,
        registry,
        override_index,
    } = build_service(repo.clone(), TierConfig::default(), true, true);

    // 1. Alice enters first as leader, then Bob joins the same SharedMember flight.
    let h_alice = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;
    let h_bob = spawn_live(
        &service,
        member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        repo.call_count(),
        1,
        "Alice and Bob must coalesce onto 1 SharedMember flight"
    );
    assert_eq!(service.live_in_flight_len(), 1);

    // 2. Mid-flight `reload_model_tiers`: publish T2 granting Alice personal "S".
    let mut member_tier_overrides = BTreeMap::new();
    member_tier_overrides.insert("Alice".to_string(), vec![("lab-secret".into(), "S".into())]);
    let t2 = TierSnapshot::prepare(TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides,
        ..Default::default()
    });
    override_index.record(t2.digest.clone(), BTreeSet::from(["Alice".to_string()]));
    registry.tier_resolver.publish(t2);
    service.invalidate_live_coalescer();
    repo.clear_gate();

    // 3. Resume the in-flight load: neither Bob nor the shared response leaks "S".
    release.notify_waiters();
    let r_alice_shared = h_alice.await.unwrap().expect("alice shared response");
    let r_bob_shared = h_bob.await.unwrap().expect("bob shared response");
    assert_eq!(
        prover_tier(&r_bob_shared, "Alice"),
        "U",
        "Bob must NEVER receive Alice's private personal tier override"
    );
    assert_eq!(prover_tier(&r_alice_shared, "Alice"), "U");
    assert_eq!(
        r_alice_shared.json_bytes().unwrap(),
        r_bob_shared.json_bytes().unwrap()
    );
    assert_eq!(service.live_in_flight_len(), 0);

    // 4. Subsequent fresh requests under T2: Alice (now PersonalMember) sees "S",
    //    while Bob (still SharedMember) continues seeing "U".
    let r_alice_fresh = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .expect("alice fresh response");
    let r_bob_fresh = fetch_live(
        &service,
        &member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .expect("bob fresh response");
    assert_eq!(prover_tier(&r_alice_fresh, "Alice"), "S");
    assert_eq!(prover_tier(&r_bob_fresh, "Alice"), "U");
    assert_eq!(repo.call_count(), 3);
    assert_eq!(service.live_in_flight_len(), 0);
}
