#[tokio::test]
async fn admin_live_cache_coalesces_caches_invalidates_and_handles_zero_ttl() {
    use crate::wiring::{AdminLiveCache, AdminLiveKey};

    let key_v1 = AdminLiveKey {
        tier_digest: "tier-v1".into(),
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };
    let key_v2 = AdminLiveKey {
        tier_digest: "tier-v2".into(),
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };

    // 1. TTL > 0: concurrent callers coalesce into 1 load, sequential callers hit cache,
    //    tier_digest changes partition cleanly, and invalidate() forces fresh load.
    let cache = Arc::new(AdminLiveCache::new(Duration::from_secs(60)));
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let mut handles = Vec::new();
    for _ in 0..6 {
        let c = Arc::clone(&cache);
        let k = key_v1.clone();
        let calls = Arc::clone(&calls);
        let gate = Arc::clone(&gate);
        handles.push(tokio::spawn(async move {
            c.get_or_load(k, async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                gate.notified().await;
                Ok(serde_json::json!({"gen": n}))
            })
            .await
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while calls.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "all 6 concurrent admin overview live loads must coalesce into 1"
    );
    gate.notify_waiters();
    for h in handles {
        let (val, _) = h.await.unwrap().unwrap();
        assert_eq!(val["gen"], 1);
    }

    // Sequential hit within TTL reuses cached value.
    let (cached, hit) = cache
        .get_or_load(key_v1.clone(), async {
            Ok(serde_json::json!({"gen": 999}))
        })
        .await
        .unwrap();
    assert!(hit);
    assert_eq!(cached["gen"], 1);

    // Different tier_digest misses independently.
    let (v2_val, hit_v2) = cache
        .get_or_load(key_v2, async { Ok(serde_json::json!({"gen": 2})) })
        .await
        .unwrap();
    assert!(!hit_v2);
    assert_eq!(v2_val["gen"], 2);

    // Explicit invalidation flushes cached live summary immediately.
    cache.invalidate();
    let (refreshed, hit_after_inv) = cache
        .get_or_load(key_v1.clone(), async { Ok(serde_json::json!({"gen": 3})) })
        .await
        .unwrap();
    assert!(!hit_after_inv);
    assert_eq!(refreshed["gen"], 3);

    // 2. TTL == ZERO: concurrent callers STILL singleflight-coalesce, while sequential
    //    callers always reload fresh (zero staleness).
    let zero_cache = Arc::new(AdminLiveCache::new(Duration::ZERO));
    let zero_calls = Arc::new(AtomicUsize::new(0));
    let zero_gate = Arc::new(Notify::new());
    let mut zero_handles = Vec::new();
    for _ in 0..5 {
        let c = Arc::clone(&zero_cache);
        let k = key_v1.clone();
        let zero_calls = Arc::clone(&zero_calls);
        let zero_gate = Arc::clone(&zero_gate);
        zero_handles.push(tokio::spawn(async move {
            c.get_or_load(k, async move {
                let n = zero_calls.fetch_add(1, Ordering::SeqCst) + 1;
                zero_gate.notified().await;
                Ok(serde_json::json!({"gen": n}))
            })
            .await
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while zero_calls.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        zero_calls.load(Ordering::SeqCst),
        1,
        "zero-TTL admin live cache must still singleflight concurrent callers"
    );
    zero_gate.notify_waiters();
    for h in zero_handles {
        let (val, _) = h.await.unwrap().unwrap();
        assert_eq!(val["gen"], 1);
    }
    let (next_val, next_hit) = zero_cache
        .get_or_load(key_v1, async { Ok(serde_json::json!({"gen": 2})) })
        .await
        .unwrap();
    assert!(!next_hit);
    assert_eq!(next_val["gen"], 2);
}
