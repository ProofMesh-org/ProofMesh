//! Maintainer P0 cross-pool summary identity and multi-lane anti-double-count tests.

use super::*;

fn l1_summary_pool(
    pool_id: Option<&str>,
    worker_prefix: &str,
    summary_workers: i64,
    summary_free: i64,
) -> Value {
    let mut body = json!({
        "online_workers": 2, "total_workers": 2, "busy_slots": 0, "total_slots": 8,
        "workers": [
            {"worker_id": format!("{worker_prefix}-1"), "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "active_jobs": 0, "available_trusted_slots": 2, "available_slots": 2},
            {"worker_id": format!("{worker_prefix}-2"), "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "active_jobs": 0, "available_trusted_slots": 2, "available_slots": 2},
        ],
        "capacity_by_lane": {
            "L1": {"reported": true, "workers": summary_workers, "free_slots": summary_free},
        },
    });
    if let Some(pid) = pool_id {
        body["pool_id"] = json!(pid);
    }
    body
}

fn assert_three_projection_agreement(
    pool: &ExternalVerifierPoolSnapshot,
    sources_total: usize,
    now: f64,
) -> Value {
    let (cap, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(pool),
        pool_configured: true,
        sources_total,
        now,
    });
    let live = live_verifiers_summary(
        "remote",
        "lean",
        false,
        Some(pool),
        true,
        sources_total,
        now,
    );
    assert_eq!(live["capacity"], cap);
    assert_eq!(live["capacity_status"], st);
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let v = project_verifier_pool(&svc, Some(pool), true, sources_total, now)
        .unwrap()
        .payload;
    assert_eq!(v["capacity"], cap);
    assert_eq!(v["capacity_status"], st);
    assert_eq!(v["jobs"], live["jobs"]);
    let container = json!({"online": {"verifiers": live}});
    let admin = project_admin_live_with_workers(&container, "remote", Some(&pool.workers));
    assert_eq!(admin["online"]["verifiers"]["capacity"], cap);
    assert_eq!(admin["online"]["verifiers"]["capacity_status"], st);
    v
}

#[tokio::test]
async fn cross_pool_summary_identity_same_value_different_pool_id_sums() {
    let a = l1_summary_pool(Some("pool-a"), "wa", 2, 4);
    let b = l1_summary_pool(Some("pool-b"), "wb", 2, 4);
    for bodies in [[&a, &b], [&b, &a]] {
        let (pool, pc, stot) = fetch_from_sources(
            &[
                json!({"body": bodies[0].clone()}),
                json!({"body": bodies[1].clone()}),
            ],
            true,
        )
        .await;
        let pool = pool.unwrap();
        assert_eq!(pool.distinct_sources_reported, 2);
        assert_eq!(pool.merge_component_count, 2);
        assert_eq!(pool.lane_summaries.get("L1").map(Vec::len), Some(2));
        let v = assert_three_projection_agreement(&pool, stot, 1_700_000_100.0);
        assert!(pc);
        // Maintainer's exact regression: 2 pools each L1=2/4 -> 4 workers / 8 free.
        assert_eq!(v["capacity"]["L1"]["workers"], 4);
        assert_eq!(v["capacity"]["L1"]["free_slots"], 8);
        assert_eq!(v["capacity"]["L1"]["partial"], false);
        assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
        assert_eq!(v["capacity_status"]["complete"], true);
        assert_eq!(v["capacity_status"]["partial"], false);
    }
}

#[tokio::test]
async fn cross_pool_summary_identity_different_values_sum_not_max_partial() {
    let a = l1_summary_pool(Some("pool-alpha"), "wa", 2, 4);
    let b = l1_summary_pool(Some("pool-beta"), "wb", 5, 9);
    for bodies in [[&a, &b], [&b, &a]] {
        let (pool, _, stot) = fetch_from_sources(
            &[
                json!({"body": bodies[0].clone()}),
                json!({"body": bodies[1].clone()}),
            ],
            true,
        )
        .await;
        let pool = pool.unwrap();
        let v = assert_three_projection_agreement(&pool, stot, 1_700_000_100.0);
        assert_eq!(v["capacity"]["L1"]["workers"], 7);
        assert_eq!(v["capacity"]["L1"]["free_slots"], 13);
        assert_eq!(v["capacity"]["L1"]["partial"], false);
        assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
        assert_eq!(v["capacity_status"]["complete"], true);

        // Also exercise the three REAL `LiveService` endpoints in AB/BA.
        let s0 = spawn_mock_bytes(200, bodies[0].to_string().into_bytes()).await;
        let s1 = spawn_mock_bytes(200, bodies[1].to_string().into_bytes()).await;
        let mut svc = test_svc(StubClusterRepo);
        for s in [&s0, &s1] {
            svc = svc.with_trusted_verifier_stats(
                s.url.clone(),
                "trusted-token-0123456789abcdef".into(),
            );
        }
        let (rv, _rl, _ra) = assert_live_service_three_apis_agree(&svc, 1_700_000_100.0).await;
        assert_eq!(rv["capacity"]["L1"]["workers"], 7);
        assert_eq!(rv["capacity"]["L1"]["free_slots"], 13);
        assert_eq!(rv["capacity_status"]["complete"], true);
    }
}

#[tokio::test]
async fn same_component_dedup_conflict_and_uncertain_independence_rules() {
    // Same component (shared explicit pool_id and shared worker) with identical
    // L1 summaries -> dedup to 2/4, NOT 4/8. Non-replica via `source_tag`.
    let mut a = l1_summary_pool(Some("pool-same"), "wshared", 2, 4);
    a["source_tag"] = json!("a");
    let mut b = a.clone();
    b["source_tag"] = json!("b");
    let (pool, _, stot) = fetch_from_sources(
        &[json!({"body": a.clone()}), json!({"body": b.clone()})],
        true,
    )
    .await;
    let pool = pool.unwrap();
    assert_eq!(pool.distinct_sources_reported, 2);
    assert_eq!(pool.merge_component_count, 1);
    let v = assert_three_projection_agreement(&pool, stot, 1_700_000_100.0);
    assert_eq!(v["capacity"]["L1"]["workers"], 2);
    assert_eq!(v["capacity"]["L1"]["free_slots"], 4);
    assert_eq!(v["capacity"]["L1"]["partial"], false);
    assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);

    // Same component with conflicting summaries -> conservative partial + max.
    let mut c = a.clone();
    c["source_tag"] = json!("c");
    c["capacity_by_lane"]["L1"] = json!({"reported": true, "workers": 3, "free_slots": 10});
    let (pool_c, _, stot_c) = fetch_from_sources(
        &[json!({"body": a.clone()}), json!({"body": c.clone()})],
        true,
    )
    .await;
    let pool_c = pool_c.unwrap();
    assert_eq!(pool_c.merge_component_count, 1);
    let v_c = assert_three_projection_agreement(&pool_c, stot_c, 1_700_000_100.0);
    assert_eq!(v_c["capacity"]["L1"]["partial"], true);
    assert_eq!(v_c["capacity"]["L1"]["free_slots_reported"], false);
    assert_eq!(
        v_c["capacity"]["L1"]["free_slots"], 10,
        "conflict uses max, never sum 14"
    );
    assert_eq!(v_c["capacity_status"]["partial"], true);
    assert_eq!(v_c["capacity_status"]["complete"], false);

    // Uncertain independence: different components WITHOUT pool_id (disjoint
    // worker_ids). Even identical summaries must NOT be folded to complete.
    let u1 = l1_summary_pool(None, "wu1", 2, 4);
    let u2 = l1_summary_pool(None, "wu2", 2, 4);
    for pair in [[&u1, &u2], [&u2, &u1]] {
        let (pool_u, _, stot_u) = fetch_from_sources(
            &[
                json!({"body": pair[0].clone()}),
                json!({"body": pair[1].clone()}),
            ],
            true,
        )
        .await;
        let pool_u = pool_u.unwrap();
        assert_eq!(pool_u.merge_component_count, 2);
        let v_u = assert_three_projection_agreement(&pool_u, stot_u, 1_700_000_100.0);
        assert_eq!(v_u["capacity"]["L1"]["partial"], true);
        assert_eq!(v_u["capacity"]["L1"]["free_slots_reported"], false);
        assert_eq!(
            v_u["capacity"]["L1"]["free_slots"], 4,
            "uncertain uses max not sum"
        );
        assert_eq!(v_u["capacity_status"]["partial"], true);
        assert_eq!(v_u["capacity_status"]["complete"], false);
        assert!(v_u.get("queued_trusted_jobs").is_none());
    }

    // Coverage incomplete WITHIN one overlap component: A reports summary, C
    // (same pool_id, different non-volatile tag) omits `capacity_by_lane` -> partial.
    let mut c_missing = a.clone();
    c_missing["source_tag"] = json!("missing");
    c_missing
        .as_object_mut()
        .unwrap()
        .remove("capacity_by_lane");
    let (pool_m, _, stot_m) =
        fetch_from_sources(&[json!({"body": a}), json!({"body": c_missing})], true).await;
    let pool_m = pool_m.unwrap();
    assert_eq!(pool_m.merge_component_count, 1);
    let v_m = assert_three_projection_agreement(&pool_m, stot_m, 1_700_000_100.0);
    assert_eq!(v_m["capacity"]["L1"]["partial"], true);
    assert_eq!(v_m["capacity"]["L1"]["free_slots_reported"], false);
    assert_eq!(v_m["capacity_status"]["partial"], true);
    assert_eq!(v_m["capacity_status"]["complete"], false);
}

fn pmev_lane_url_body(owned_lane: &str, owned_rows: Vec<Value>, pool_lanes: &Value) -> Value {
    json!({
        "online_workers": owned_rows.len(), "total_workers": owned_rows.len(),
        "trusted_workers": owned_rows.len(), "draft_workers": owned_rows.len(),
        "quarantined_workers": 0,
        // Pool-wide repeated fields on EVERY lane URL of one PMEV #45 instance:
        "busy_slots": 1, "total_slots": 8, "max_concurrency": 8,
        "available_slots": 7, "available_trusted_slots": 7, "available_draft_slots": 7,
        "capacity_partial": false,
        "queued_jobs": 3, "queued_trusted_jobs": 2, "queued_draft_jobs": 1,
        "leased_jobs": 1, "jobs_reported": false, "historical_counters": "uncollected",
        "workers_truncated": false,
        "worker_details_total": owned_rows.len(), "worker_details_returned": owned_rows.len(),
        "worker_details_truncated": false,
        "lanes": pool_lanes.clone(),
        "workers": owned_rows,
        "owner_lane_marker": owned_lane,
    })
}

#[tokio::test]
async fn multi_lane_duplicate_globals_never_scale_with_lane_url_count() {
    let pool_lanes = json!([
        {"lane_id": "L1", "formal_queued": 2, "formal_leased": 1, "draft_queued": 1, "draft_leased": 0, "active_jobs": 1},
        {"lane_id": "AXIOMS", "formal_queued": 0, "formal_leased": 0, "draft_queued": 0, "draft_leased": 0, "active_jobs": 0},
    ]);
    let w1 = json!({
        "worker_id": "w-ml-1", "member_id": "m1", "trusted": true, "mathlib": false,
        "status": "ONLINE", "health_status": "HEALTHY", "ready": true, "probe_pending": false,
        "capability": "lean4:l1", "effective_kinds": ["L1", "L1_MATHLIB"],
        "max_concurrency": 4, "active_jobs": 1, "available_slots": 3,
        "available_trusted_slots": 3, "available_draft_slots": 3,
        "capacity_expires_at": 1_700_000_190.0, "capacity_reason": "ok",
        "jobs_reported": false, "historical_counters": "uncollected",
        "quarantined": false, "last_seen": 1_700_000_090.0,
    });
    let mut w2 = w1.clone();
    w2["worker_id"] = json!("w-ml-2");
    w2["capability"] = json!("lean4:axioms");
    w2["active_jobs"] = json!(0);
    w2["available_slots"] = json!(4);
    w2["available_trusted_slots"] = json!(4);
    w2["available_draft_slots"] = json!(4);

    let l1_url = pmev_lane_url_body("L1", vec![w1.clone()], &pool_lanes);
    let ax_url = pmev_lane_url_body("AXIOMS", vec![w2.clone()], &pool_lanes);
    let l2_url = pmev_lane_url_body("L2", vec![], &pool_lanes);

    // 1 URL: baseline single-source behavior (pool-wide busy/total/QUEUED exact).
    let (p1, _, stot1) = fetch_from_sources(&[json!({"body": l1_url.clone()})], true).await;
    let p1 = p1.unwrap();
    let v1 = assert_three_projection_agreement(&p1, stot1, 1_700_000_100.0);
    assert_eq!(v1["busy_slots"], 1);
    assert_eq!(v1["total_slots"], 8);
    assert_eq!(v1["jobs"]["QUEUED"], 3);
    assert_eq!(v1["queued_trusted_jobs"], 2);
    assert_eq!(v1["queued_draft_jobs"], 1);

    // 2 URLs (AB and BA), and 3 URLs: global busy/total/QUEUED identical to 1 URL
    // (never multiply by lane URL count), while owned `workers` union dedups.
    let multi_sets = [
        vec![l1_url.clone(), ax_url.clone()],
        vec![ax_url.clone(), l1_url.clone()],
        vec![l1_url.clone(), ax_url.clone(), l2_url.clone()],
        vec![l2_url, ax_url, l1_url],
    ];
    for bodies in multi_sets {
        let sources: Vec<Value> = bodies.iter().map(|b| json!({"body": b})).collect();
        let (pm, _, stotm) = fetch_from_sources(&sources, true).await;
        let pm = pm.unwrap();
        let vm = assert_three_projection_agreement(&pm, stotm, 1_700_000_100.0);
        assert_eq!(vm["busy_slots"], 1, "busy_slots must not scale with URLs");
        assert_eq!(vm["total_slots"], 8, "total_slots must not scale with URLs");
        assert_eq!(vm["jobs"]["QUEUED"], 3, "QUEUED must not scale with URLs");
        assert_eq!(vm["queued"]["count"], 3);
        assert_eq!(vm["online_workers"], 2);
        assert_eq!(vm["total_workers"], 2);
        assert_eq!(vm["workers"].as_array().unwrap().len(), 2);
        assert!(vm.get("queued_trusted_jobs").is_none());
        assert!(vm.get("queued_draft_jobs").is_none());
        assert!(vm.get("available_trusted_slots").is_none());
        assert!(vm.get("available_draft_slots").is_none());
        assert_eq!(vm["jobs_reported"], false);
        assert_eq!(vm["capacity_status"]["partial"], true);
        assert_eq!(vm["capacity_status"]["complete"], false);
        // Lanes from deduplicated union of owned rows (not lanes[] capacity):
        assert_eq!(vm["capacity"]["L1"]["workers"], 2);
        assert_eq!(vm["capacity"]["L1"]["free_slots"], 7);
        assert_eq!(vm["capacity"]["L1"]["partial"], true);
        assert_eq!(vm["capacity"]["AXIOMS"]["reported"], false);
    }
}
