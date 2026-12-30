#[tokio::test]
async fn private_live_ttl_cache_coalesces_sequential_authenticated_reads() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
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
    let registry = Arc::new(ServiceRegistry::new(
        repo.clone(),
        MockSystemRepository::new(info),
        StaticTokenConfig::default(),
        TierConfig::default(),
    ));
    let service = RegistryService::new(
        registry,
        Duration::from_secs(60),
        HealthExtras {
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            metacognition: false,
        },
    )
    .with_private_live_cache_ttl(Duration::from_secs(2));

    let first = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    let second = fetch_live(
        &service,
        &member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    assert_eq!(
        repo.call_count(),
        1,
        "TTL cache should serve sequential shared member read"
    );
    assert_eq!(first.json_bytes().unwrap(), second.json_bytes().unwrap());

    service.invalidate_live_coalescer();
    let _third = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    assert_eq!(
        repo.call_count(),
        2,
        "invalidation must flush private TTL cache"
    );
}

#[tokio::test]
async fn snapshot_cache_swr_serves_stale_refreshes_once_and_fences_invalidation() {
    let cache =
        SnapshotCache::with_swr_window(Duration::from_millis(25), Duration::from_millis(120));
    let snap = |tag: &str| LiveSnapshot {
        payload: serde_json::json!({"tag": tag}),
        etag: format!("W/\"{tag}\""),
    };

    // 1. Cold load populates cache.
    let (v1, hit) = cache
        .get_or_load(async move { Ok(snap("v1")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(v1.etag, "W/\"v1\"");

    // 2. Enter SWR window: loader is paused behind Notify, yet callers get v1
    //    immediately and concurrent callers trigger at most ONE background refresh.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let s1 = started.clone();
    let r1 = release.clone();
    let (stale_a, hit_a) = tokio::time::timeout(
        Duration::from_millis(200),
        cache.get_or_load(async move {
            s1.fetch_add(1, Ordering::SeqCst);
            r1.notified().await;
            Ok(snap("v2"))
        }),
    )
    .await
    .expect("SWR hit must not block on background refresh")
    .unwrap();
    assert!(hit_a);
    assert_eq!(stale_a.etag, "W/\"v1\"");

    let s2 = started.clone();
    let (stale_b, hit_b) = cache
        .get_or_load(async move {
            s2.fetch_add(1, Ordering::SeqCst);
            Ok(snap("duplicate"))
        })
        .await
        .unwrap();
    assert!(hit_b);
    assert_eq!(stale_b.etag, "W/\"v1\"");

    // Wait for the single background refresh task to start and verify no duplicate ran.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while started.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 1);

    // Release background refresh -> cache transitions to fresh v2.
    release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let (cur, hit) = cache
            .get_or_load(async move { Ok(snap("unexpected")) })
            .await
            .unwrap();
        if cur.etag == "W/\"v2\"" {
            assert!(hit);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "SWR background refresh never published v2"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 3. Invalidate while an SWR refresh is in-flight: the stale pre-invalidation
    //    refresh MUST be discarded and never overwrite post-invalidation state.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let inv_started = Arc::new(Notify::new());
    let inv_release = Arc::new(Notify::new());
    let is1 = inv_started.clone();
    let ir1 = inv_release.clone();
    let (stale_c, _) = cache
        .get_or_load(async move {
            is1.notify_one();
            ir1.notified().await;
            Ok(snap("stale-pre-invalidate"))
        })
        .await
        .unwrap();
    assert_eq!(stale_c.etag, "W/\"v2\"");
    inv_started.notified().await;

    cache.invalidate();
    inv_release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (post_inv, hit) = cache
        .get_or_load(async move { Ok(snap("v3-fresh")) })
        .await
        .unwrap();
    assert!(!hit, "invalidation must force a fresh foreground load");
    assert_eq!(post_inv.etag, "W/\"v3-fresh\"");

    // 4. Hard expiry (> ttl + swr_window) blocks synchronously for a fresh load.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let (expired_fresh, hit) = cache
        .get_or_load(async move { Ok(snap("v4-after-hard-expiry")) })
        .await
        .unwrap();
    assert!(!hit, "hard-expired entry must not be served stale");
    assert_eq!(expired_fresh.etag, "W/\"v4-after-hard-expiry\"");
}

#[tokio::test]
async fn private_live_coalescer_swr_serves_stale_refreshes_and_fences_invalidation() {
    let coalescer = InFlightLiveCoalescer::with_ttl_and_swr(
        Duration::from_millis(25),
        Duration::from_millis(120),
    );
    let key = LiveCoalesceKey {
        sections_index: 3,
        tier_digest: "digest-swr".into(),
        scope: PrivateScope::SharedMember,
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };
    let snap = |tag: &str| LiveSnapshot {
        payload: serde_json::json!({"tag": tag}),
        etag: format!("W/\"{tag}\""),
    };

    let (v1, hit) = coalescer
        .get_or_load(key.clone(), async move { Ok(snap("p1")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(v1.etag, "W/\"p1\"");

    // Enter SWR window: serve p1 immediately while p2 loads in background.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let s1 = started.clone();
    let r1 = release.clone();
    let (stale, hit) = coalescer
        .get_or_load(key.clone(), async move {
            s1.notify_one();
            r1.notified().await;
            Ok(snap("p2"))
        })
        .await
        .unwrap();
    assert!(hit);
    assert_eq!(stale.etag, "W/\"p1\"");
    started.notified().await;

    release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let (cur, hit) = coalescer
            .get_or_load(key.clone(), async move { Ok(snap("unexpected")) })
            .await
            .unwrap();
        if cur.etag == "W/\"p2\"" {
            assert!(hit);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Invalidate during in-flight SWR refresh: old refresh must not poison cache.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    let s2 = started2.clone();
    let r2 = release2.clone();
    let _ = coalescer
        .get_or_load(key.clone(), async move {
            s2.notify_one();
            r2.notified().await;
            Ok(snap("stale-pre-inv"))
        })
        .await
        .unwrap();
    started2.notified().await;
    coalescer.invalidate();
    release2.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (fresh, hit) = coalescer
        .get_or_load(key.clone(), async move { Ok(snap("p3")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(fresh.etag, "W/\"p3\"");

    // Hard expiry forces synchronous reload.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let (after_expiry, hit) = coalescer
        .get_or_load(key, async move { Ok(snap("p4")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(after_expiry.etag, "W/\"p4\"");
}
