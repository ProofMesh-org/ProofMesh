fn ping(tracker: &PresenceTracker, member: &str, now: f64) {
    tracker.record(
        member,
        &PresenceActivity {
            action: "ping",
            is_prover: true,
            ..Default::default()
        },
        now,
    );
}

// Poll through revision validation up to the closed repo gate or a flight wait.
async fn assert_pending(future: &mut (impl std::future::Future + Unpin)) {
    tokio::select! {
        biased;
        _ = future => panic!("leaderboard returned before the gate opened"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn leaderboard_reconnect_after_expiry_during_projection_matches_cold_read() {
    let mut raw = ClusterLiveRaw::default();
    raw.contributions.nodes.push(pm_domain::ContributionNode {
        node_id: "n".into(),
        contributor: Some("Ada".into()),
        status: "VERIFIED".into(),
        difficulty: "normal".into(),
        proof_lines: Some(1),
        ..Default::default()
    });
    let repo = ControlledLiveRepo::new(raw);
    let TestHarness {
        service, registry, ..
    } = build_service(repo.clone(), TierConfig::default(), true, true);
    ping(
        &repo.presence,
        "Ada",
        NOW - repo.presence.ttl_seconds() + 0.05,
    );
    let release = repo.pause_next_loads();
    let mut first = service.leaderboard(NOW, WINDOW_SECS);
    assert_pending(&mut first).await;
    repo.clear_gate();
    let expired = service.leaderboard(NOW + 0.1, WINDOW_SECS).await.unwrap();
    assert_eq!(expired["members"][0]["online"], false);
    release.notify_waiters();
    let original = first.await.unwrap();

    ping(&repo.presence, "Ada", NOW + 0.2);
    let cached = service.leaderboard(NOW + 0.3, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 2);
    let cold = registry
        .live
        .leaderboard(NOW + 0.3, WINDOW_SECS)
        .await
        .unwrap();
    assert_eq!(cold["members"][0]["online"], true);
    assert_eq!(cached, cold);
    assert_eq!(original, cold);
}

#[tokio::test]
async fn leaderboard_rotating_presence_keys_keep_active_flights_and_bound_loads() {
    let repo = ControlledLiveRepo::new(ClusterLiveRaw::default());
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);
    let members = ["Ada", "Bob", "Carol", "Dan"];
    for (i, member) in members.iter().enumerate() {
        ping(
            &repo.presence,
            member,
            NOW - repo.presence.ttl_seconds() + 0.05 + i as f64 * 0.1,
        );
    }
    let release = repo.pause_next_loads();
    let mut requests = Vec::new();
    for i in 0..5 {
        let mut read = service.leaderboard(NOW + i as f64 * 0.1, WINDOW_SECS);
        assert_pending(&mut read).await;
        requests.push(read);
    }
    for member in members {
        ping(&repo.presence, member, NOW + 0.49);
    }
    let mut repeated = service.leaderboard(NOW + 0.5, WINDOW_SECS);
    assert_pending(&mut repeated).await;
    let peak = repo.call_count();
    repo.clear_gate();
    release.notify_waiters();
    for read in requests {
        read.await.unwrap();
    }
    repeated.await.unwrap();
    assert_eq!(repo.call_count(), 5, "the original flight must be reused");
    assert_eq!(peak, 4, "the fifth distinct load must wait for capacity");
}

#[tokio::test]
async fn leaderboard_cache_coalesces_caches_invalidates_and_respects_zero_ttl() {
    let mut raw = ClusterLiveRaw::default();
    raw.totals.tasks_total = 42;
    raw.totals.tasks_merged = 7;
    let repo = ControlledLiveRepo::new(raw);
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);

    // Concurrent calls coalesce into 1 repo load.
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let svc = service.clone();
            tokio::spawn(async move { svc.leaderboard(NOW, WINDOW_SECS).await })
        })
        .collect();
    repo.wait_for_calls(1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(repo.call_count(), 1);
    release.notify_waiters();
    for h in handles {
        let board = h.await.unwrap().unwrap();
        assert_eq!(board["tasks_total"], 42);
        assert_eq!(board["tasks_merged"], 7);
    }

    // Sequential call within TTL hits cache without touching repo.
    repo.clear_gate();
    let mut updated = ClusterLiveRaw::default();
    updated.totals.tasks_total = 99;
    repo.set_raw(updated);
    let cached = service.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 1);
    assert_eq!(cached["tasks_total"], 42);

    // Invalidation immediately forces a fresh load.
    service.invalidate_leaderboard_cache();
    let refreshed = service.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 2);
    assert_eq!(refreshed["tasks_total"], 99);

    // Zero TTL passes through on every call without caching.
    let info = RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: RuntimeEndpoints::default(),
    };
    let zero_registry = Arc::new(ServiceRegistry::new(
        repo.clone(),
        MockSystemRepository::new(info),
        StaticTokenConfig::default(),
        TierConfig::default(),
    ));
    let zero_svc = RegistryService::new(
        zero_registry,
        Duration::ZERO,
        HealthExtras {
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            metacognition: false,
        },
    );
    let _ = zero_svc.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    let _ = zero_svc.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(
        repo.call_count(),
        4,
        "Duration::ZERO leaderboard cache must pass through synchronously"
    );
}
