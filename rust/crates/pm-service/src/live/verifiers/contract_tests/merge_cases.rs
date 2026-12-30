use super::worker::normalize_worker_row;
use super::*;
use crate::live::import_evidence::extract_worker_import_states;
use crate::live::WorkerImportState;
use crate::workbench::ImportEvidence;

#[tokio::test]
async fn duplicate_worker_keeps_first_row_workers_and_merges_lane_kinds_in_side_view() {
    let row_a = json!({
        "worker_id": "w-dup", "status": "ONLINE", "ready": true, "trusted": true,
        "effective_kinds": ["L1", "L2"], "max_concurrency": 4, "active_jobs": 1,
        "available_trusted_slots": 3, "last_seen": 1700000090
    });
    let mut row_b = row_a.clone();
    row_b.as_object_mut().unwrap().remove("effective_kinds");
    row_b["last_seen"] = json!(1700000095);
    row_b["capability"] = json!("lean4:l2");

    for reversed in [false, true] {
        let body_a = json!({"online_workers": 1, "total_workers": 1, "busy_slots": 1, "total_slots": 4, "workers": [row_a.clone()]});
        let body_b = json!({"online_workers": 1, "total_workers": 1, "busy_slots": 1, "total_slots": 4, "workers": [row_b.clone()]});
        let (first, second, expected_primary) = if reversed {
            (body_b, body_a, &row_b)
        } else {
            (body_a, body_b, &row_a)
        };
        let s1 = spawn_mock_bytes(200, first.to_string().into_bytes()).await;
        let s2 = spawn_mock_bytes(200, second.to_string().into_bytes()).await;
        let client = ExternalVerifierPoolClient::new(
            None,
            [
                (s1.url.clone(), "tok-f-0123456789abcdef".into()),
                (s2.url.clone(), "tok-g-0123456789abcdef".into()),
            ],
        )
        .unwrap();
        let pool = client.fetch().await.unwrap();
        assert_eq!(pool.workers.len(), 1);
        assert_eq!(pool.online_workers, 1);
        assert_eq!(pool.total_slots, 4);
        assert_eq!(
            pool.workers[0],
            normalize_worker_row(expected_primary, true),
            "pool.workers row must stay first-row verbatim"
        );
        let imports_before = extract_worker_import_states(&pool.workers);
        assert_eq!(
            imports_before,
            vec![WorkerImportState {
                mathlib: false,
                modules: BTreeSet::new(),
            }]
        );
        let lanes = capacity::lanes_only(Some(&pool));
        assert_eq!(lanes["L1"]["free_slots"], 3);
        assert_eq!(lanes["L2"]["reported"], true);
        assert_eq!(lanes["L2"]["free_slots"], 3);
        assert_eq!(extract_worker_import_states(&pool.workers), imports_before);
        assert_eq!(
            pool.workers[0],
            normalize_worker_row(expected_primary, true)
        );
    }
}

#[tokio::test]
async fn capacity_merge_never_mutates_import_evidence_or_resurrects_disabled_kinds() {
    let now = 1_700_000_100.0;
    let body_a = json!({
        "online_workers": 4, "total_workers": 4, "busy_slots": 1, "total_slots": 12,
        "workers": [
            {
                "worker_id": "w-nm", "trusted": true, "status": "ONLINE", "ready": true,
                "mathlib": false, "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 0,
                "available_trusted_slots": 4, "available_draft_slots": 4,
            },
            {
                "worker_id": "w-empty", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": [], "max_concurrency": 2, "available_trusted_slots": 2,
            },
            {
                "worker_id": "w-null", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": null, "max_concurrency": 2, "available_trusted_slots": 2,
            },
            {
                "worker_id": "w-merge", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 1,
                "available_trusted_slots": 3,
            },
        ],
    });
    let body_b = json!({
        "online_workers": 3, "total_workers": 3, "busy_slots": 0, "total_slots": 12,
        "workers": [
            {
                "worker_id": "w-nm", "trusted": true, "status": "ONLINE", "ready": true,
                "mathlib": true, "effective_kinds": ["L1_MATHLIB"], "max_concurrency": 4, "active_jobs": 0,
                "available_trusted_slots": 4, "available_draft_slots": 4,
            },
            {
                "worker_id": "w-empty", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": ["AXIOMS"], "max_concurrency": 2,
            },
            {
                "worker_id": "w-null", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": ["AXIOMS"], "max_concurrency": 2,
            },
        ],
    });
    let body_offline = json!({
        "online_workers": 0, "total_workers": 1,
        "workers": [{
            "worker_id": "w-merge", "trusted": true, "status": "OFFLINE", "ready": false,
            "effective_kinds": ["BUILD_L1"], "max_concurrency": 4,
        }],
    });
    let body_quarantined = json!({
        "online_workers": 0, "total_workers": 1,
        "workers": [{
            "worker_id": "w-merge", "trusted": true, "status": "QUARANTINED", "quarantined": true,
            "effective_kinds": ["BUILD_L2"], "max_concurrency": 4,
        }],
    });
    let body_expired = json!({
        "online_workers": 1, "total_workers": 1,
        "workers": [{
            "worker_id": "w-merge", "trusted": true, "status": "ONLINE", "ready": true,
            "capacity_expires_at": now - 10.0,
            "effective_kinds": ["CERTIFICATE"], "max_concurrency": 4,
        }],
    });
    let body_healthy_secondary = json!({
        "online_workers": 1, "total_workers": 1,
        "workers": [{
            "worker_id": "w-merge", "trusted": true, "status": "ONLINE", "ready": true,
            "effective_kinds": ["L2"], "max_concurrency": 4,
        }],
    });

    let b_nm_only = extract_worker_import_states(&body_b["workers"].as_array().unwrap()[0..1]);
    assert!(b_nm_only[0].mathlib);

    let (client, pool) = fetch_trusted_with_client(&[
        body_a,
        body_b,
        body_offline,
        body_quarantined,
        body_expired,
        body_healthy_secondary,
    ])
    .await;

    assert_eq!(pool.workers.len(), 4);
    assert_eq!(pool.workers[0]["worker_id"], "w-nm");
    assert_eq!(pool.workers[0]["mathlib"], false);
    assert_eq!(pool.workers[0]["effective_kinds"], json!(["L1"]));
    assert_eq!(pool.workers[1]["effective_kinds"], json!([]));
    assert_eq!(pool.workers[2]["effective_kinds"], Value::Null);
    assert_eq!(pool.workers[3]["effective_kinds"], json!(["L1"]));

    let expected_imports: Vec<WorkerImportState> = (0..4)
        .map(|_| WorkerImportState {
            mathlib: false,
            modules: BTreeSet::new(),
        })
        .collect();
    let imports_before = extract_worker_import_states(&pool.workers);
    assert_eq!(imports_before, expected_imports);

    let task = pm_domain::TaskSummaryRecord::default();
    let mathlib_imports = BTreeSet::from(["Mathlib"]);
    assert!(
        !client
            .import_evidence()
            .check(&task, &mathlib_imports)
            .environment_ready
    );

    let (lanes, status) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool),
        pool_configured: true,
        sources_total: 6,
        now,
    });
    assert_eq!(lanes["L1"]["workers"], 2);
    assert_eq!(lanes["L1"]["free_slots"], 7);
    assert_eq!(lanes["L2"]["workers"], 1);
    assert_eq!(lanes["L2"]["free_slots"], 3);
    for unreported in [
        "L1_MATHLIB",
        "AXIOMS",
        "BUILD_L1",
        "BUILD_L2",
        "CERTIFICATE",
    ] {
        assert_eq!(lanes[unreported]["reported"], false, "{unreported}");
        assert_eq!(lanes[unreported]["workers"], 0, "{unreported}");
        assert_eq!(
            lanes[unreported]["free_slots_reported"], false,
            "{unreported}"
        );
    }
    assert_eq!(status["details_truncated"], false);

    assert_eq!(
        extract_worker_import_states(&pool.workers),
        expected_imports
    );
    assert_eq!(extract_worker_import_states(&pool.workers), imports_before);
    assert!(
        !client
            .import_evidence()
            .check(&task, &mathlib_imports)
            .environment_ready
    );
}

#[tokio::test]
async fn overlapping_sources_never_double_count_nonzero_queue_done_failed_or_claimed() {
    let a = json!({
        "online_workers": 2, "total_workers": 2, "busy_slots": 1, "total_slots": 8,
        "leased_jobs": 1, "queued_jobs": 5, "done_jobs": 10, "failed_jobs": 2,
        "jobs": {"QUEUED": 5, "CLAIMED": 1, "DONE": 10, "FAILED": 2},
        "workers": [
            {"worker_id": "w-shared", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 1, "available_trusted_slots": 3, "jobs_completed": 8, "jobs_failed": 2},
            {"worker_id": "w-a-only", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 0, "available_trusted_slots": 4, "jobs_completed": 2, "jobs_failed": 0},
        ],
    });
    let b = json!({
        "online_workers": 2, "total_workers": 2, "busy_slots": 1, "total_slots": 6,
        "leased_jobs": 1, "queued_jobs": 5, "done_jobs": 10, "failed_jobs": 2,
        "jobs": {"QUEUED": 5, "CLAIMED": 1, "DONE": 10, "FAILED": 2},
        "workers": [
            {"worker_id": "w-shared", "trusted": true, "status": "ONLINE", "ready": true, "capability": "lean4:l1", "max_concurrency": 4, "active_jobs": 1, "available_trusted_slots": 3, "last_seen": 1700000999, "jobs_completed": 8, "jobs_failed": 2},
            {"worker_id": "w-b-only", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["AXIOMS"], "max_concurrency": 2, "active_jobs": 0, "available_trusted_slots": 2, "jobs_completed": 0, "jobs_failed": 0},
        ],
    });
    let (ab_pool, _, _) = fetch_from_sources(
        &[
            json!({"kind": "trusted", "body": a.clone()}),
            json!({"kind": "trusted", "body": b.clone()}),
        ],
        true,
    )
    .await;
    let (ba_pool, _, _) = fetch_from_sources(
        &[
            json!({"kind": "trusted", "body": b}),
            json!({"kind": "trusted", "body": a}),
        ],
        true,
    )
    .await;
    let ab_pool = ab_pool.unwrap();
    let ba_pool = ba_pool.unwrap();
    for pool in [&ab_pool, &ba_pool] {
        assert_eq!(pool.workers.len(), 3);
        assert_eq!(pool.online_workers, 3);
        assert_eq!(pool.total_workers, 3);
        assert_eq!(pool.total_slots, 10);
        assert_eq!(pool.busy_slots, 1);
        assert_eq!(pool.queued_jobs, 5, "QUEUED must not double to 10");
        assert_eq!(
            pool.job_counts.get("DONE").copied(),
            Some(10),
            "DONE not 20"
        );
        assert_eq!(
            pool.job_counts.get("FAILED").copied(),
            Some(2),
            "FAILED not 4"
        );
        assert!(!pool.jobs_reported);
        let (lanes, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(pool),
            pool_configured: true,
            sources_total: 2,
            now: 1_700_000_100.0,
        });
        assert_eq!(lanes["L1"]["free_slots"], 7);
        assert_eq!(lanes["L1"]["workers"], 2);
        assert_eq!(lanes["L2"]["reported"], false);
        assert_eq!(lanes["AXIOMS"]["free_slots"], 2);
        assert_eq!(st["complete"], true);
        assert_eq!(st["partial"], false);
        assert_eq!(st["sources_total"], 2);
        assert_eq!(st["sources_reported"], 2);
        assert_eq!(st["sources_unavailable"], 0);
    }
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let ab_v = project_verifier_pool(&svc, Some(&ab_pool), true, 2, 1_700_000_100.0)
        .unwrap()
        .payload;
    let ba_v = project_verifier_pool(&svc, Some(&ba_pool), true, 2, 1_700_000_100.0)
        .unwrap()
        .payload;
    assert_eq!(ab_v["jobs"], ba_v["jobs"]);
    assert_eq!(ab_v["jobs_reported"], ba_v["jobs_reported"]);
    assert_eq!(ab_v["capacity"], ba_v["capacity"]);
    assert_eq!(ab_v["jobs"]["QUEUED"], 5);
    assert_eq!(ab_v["jobs"]["CLAIMED"], 1);
    assert_eq!(ab_v["busy_slots"], 1);
    assert_eq!(ab_v["jobs"]["DONE"], 10);
    assert_eq!(ab_v["jobs"]["FAILED"], 2);
}

#[tokio::test]
async fn shadow_volatile_only_differences_dedup_but_unknown_identity_fields_prevent_replica() {
    let primary = json!({
        "pool_id": "main-pool", "vendor_ext": {"zone": "z1"},
        "online_workers": 1, "total_workers": 1, "busy_slots": 1, "total_slots": 4,
        "leased_jobs": 1, "queued_jobs": 2,
        "jobs": {"QUEUED": 2, "CLAIMED": 1, "DONE": 7, "FAILED": 1},
        "queue_wait_ms": {"p50": 10, "max": 50},
        "queued": {"count": 2, "max_wait_ms": 80},
        "workers": [{
            "worker_id": "w-main", "trusted": true, "status": "ONLINE", "ready": true,
            "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 1,
            "available_trusted_slots": 3, "last_seen": 1700000000, "last_heartbeat_at": 1700000000,
            "jobs_completed": 7, "jobs_failed": 1,
        }],
    });
    let mut shadow_volatile = primary.clone();
    shadow_volatile["queue_wait_ms"] = json!({"p50": 999, "max": 9999});
    shadow_volatile["queued"]["max_wait_ms"] = json!(9999);
    shadow_volatile["workers"][0]["last_seen"] = json!(1700000999);
    shadow_volatile["workers"][0]["last_heartbeat_at"] = json!(1700000999);

    for sources in [
        json!([{"body": primary.clone()}, {"body": shadow_volatile.clone()}]),
        json!([{"body": shadow_volatile.clone()}, {"body": primary.clone()}]),
    ] {
        let list = sources.as_array().unwrap();
        let (pool, _, _) = fetch_from_sources(list, true).await;
        let pool = pool.unwrap();
        assert_eq!(pool.distinct_sources_reported, 1);
        assert_eq!(pool.sources_reported, 2);
        assert_eq!(pool.sources_total, 2);
        assert_eq!(pool.sources_unavailable, 0);
        assert_eq!(pool.online_workers, 1);
        assert_eq!(pool.total_workers, 1);
        assert_eq!(pool.total_slots, 4);
        assert_eq!(pool.busy_slots, 1);
        assert_eq!(pool.queued_jobs, 2);
        assert_eq!(pool.job_counts.get("DONE").copied(), Some(7));
        assert_eq!(pool.job_counts.get("FAILED").copied(), Some(1));
        assert!(pool.jobs_reported);
        assert_eq!(pool.queued_max_wait_ms, Some(9999));
        let lanes = capacity::lanes_only(Some(&pool));
        assert_eq!(lanes["L1"]["free_slots"], 3);
    }

    let mut diff_pool_id = shadow_volatile.clone();
    diff_pool_id["pool_id"] = json!("candidate-or-other-pool");
    let (p1, _, _) = fetch_from_sources(
        &[
            json!({"body": primary.clone()}),
            json!({"body": diff_pool_id.clone()}),
        ],
        true,
    )
    .await;
    let p1 = p1.unwrap();
    assert_eq!(
        p1.distinct_sources_reported, 2,
        "different pool_id is not a replica"
    );
    assert!(
        !p1.jobs_reported,
        "non-replica overlapping sources conservatively merge history"
    );

    let mut diff_unknown = shadow_volatile;
    diff_unknown["vendor_ext"]["zone"] = json!("z2");
    let (p2, _, _) = fetch_from_sources(
        &[json!({"body": primary}), json!({"body": diff_unknown})],
        true,
    )
    .await;
    let p2 = p2.unwrap();
    assert_eq!(
        p2.distinct_sources_reported, 2,
        "unknown field difference prevents replica classification"
    );
}

#[tokio::test]
async fn jobs_reported_requires_done_failed_pair_and_reachable_sources() {
    let base_worker =
        json!({"worker_id": "w1", "trusted": true, "status": "ONLINE", "ready": true});
    for jobs in [json!({"DONE": 5}), json!({"FAILED": 2})] {
        let body = json!({"total_workers": 1, "online_workers": 1, "jobs": jobs, "workers": [base_worker.clone()]});
        let (pool, _, _) = fetch_from_sources(&[json!({"body": body})], true).await;
        let pool = pool.unwrap();
        assert!(
            !pool.jobs_reported,
            "unpaired DONE/FAILED must not mark jobs_reported"
        );
    }
    let only_done_jobs = json!({"total_workers": 1, "online_workers": 1, "done_jobs": 5, "workers": [base_worker.clone()]});
    let (pool, _, _) = fetch_from_sources(&[json!({"body": only_done_jobs})], true).await;
    assert!(!pool.unwrap().jobs_reported);

    let paired_zero = json!({"total_workers": 1, "online_workers": 1, "jobs": {"DONE": 0, "FAILED": 0}, "workers": [base_worker.clone()]});
    let (pool, _, _) = fetch_from_sources(&[json!({"body": paired_zero})], true).await;
    let pool = pool.unwrap();
    assert!(pool.jobs_reported);
    assert_eq!(pool.job_counts.get("DONE").copied(), Some(0));

    let paired_nonzero = json!({"total_workers": 1, "online_workers": 1, "jobs": {"DONE": 3, "FAILED": 1}, "workers": [base_worker]});
    let (pool, pool_configured, sources_total) = fetch_from_sources(
        &[
            json!({"kind": "trusted", "body": paired_nonzero, "status": 200}),
            json!({"kind": "trusted", "body": {"error": "down"}, "status": 503}),
        ],
        true,
    )
    .await;
    let pool = pool.unwrap();
    assert!(!pool.jobs_reported);
    assert_eq!(pool.sources_total, 2);
    assert_eq!(pool.sources_reported, 1);
    assert_eq!(pool.sources_unavailable, 1);
    assert_eq!(pool.job_counts.get("DONE").copied(), Some(3));
    assert!(pool_configured);
    assert_eq!(sources_total, 2);
}

#[tokio::test]
async fn non_boolean_extension_fields_never_drop_source_or_import_evidence() {
    for bad in [json!("yes"), json!(1), json!({"flag": true}), json!([])] {
        let body = json!({
            "online_workers": 1, "total_workers": 1,
            "workers_truncated": bad.clone(), "jobs_reported": bad,
            "workers": [{
                "worker_id": "w-imp", "trusted": true, "status": "ONLINE", "ready": true,
                "mathlib": true, "verified_modules": ["Mathlib"],
                "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2,
            }],
        });
        let (client, pool) = fetch_trusted_with_client(&[body]).await;
        assert_eq!(
            pool.workers.len(),
            1,
            "source must not be dropped for {bad}"
        );
        assert_eq!(pool.sources_reported, 1);
        assert_eq!(pool.sources_unavailable, 0);
        assert!(pool.telemetry_partial);
        assert!(!pool.jobs_reported);
        let task = pm_domain::TaskSummaryRecord::default();
        assert!(
            client
                .import_evidence()
                .check(&task, &BTreeSet::from(["Mathlib"]))
                .environment_ready
        );
        let (lanes, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(lanes["L1"]["partial"], true);
        assert_eq!(lanes["L1"]["free_slots_reported"], false);
        assert_eq!(st["partial"], true);
        assert_eq!(st["unavailable"], false);
    }

    let null_flags = json!({
        "online_workers": 1, "total_workers": 1,
        "workers_truncated": null, "jobs_reported": null,
        "workers": [{
            "worker_id": "w-null-flag", "trusted": true, "status": "ONLINE", "ready": true,
            "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2,
        }],
    });
    let (client, pool) = fetch_trusted_with_client(&[null_flags]).await;
    assert_eq!(pool.workers.len(), 1);
    assert!(!pool.telemetry_partial);
    let (lanes, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool),
        pool_configured: true,
        sources_total: 1,
        now: 1_700_000_100.0,
    });
    assert_eq!(lanes["L1"]["partial"], false);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    assert_eq!(st["partial"], false);
    drop(client);
}

#[tokio::test]
async fn lane_summary_unreported_without_free_slots_and_missing_workers_rules() {
    let sample_rows = vec![
        json!({"worker_id": "s1", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 1}),
        json!({"worker_id": "s2", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L2"], "max_concurrency": 2, "available_trusted_slots": 1}),
    ];
    assert_eq!(sample_rows.len(), 2);
    let body = json!({
        "online_workers": 50, "total_workers": 100, "total_slots": 200,
        "workers": sample_rows,
        "capacity_by_lane": {
            "L1": {"reported": true, "free_slots": 42},
            "L2": {"reported": false},
        },
    });
    let (pool, pool_configured, sources_total) =
        fetch_from_sources(&[json!({"body": body})], true).await;
    let pool = pool.unwrap();
    assert!(pool.details_truncated);
    let (lanes, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool),
        pool_configured,
        sources_total,
        now: 1_700_000_100.0,
    });
    assert_eq!(lanes["L1"]["reported"], true);
    assert_eq!(lanes["L1"]["free_slots"], 42);
    assert_eq!(lanes["L1"]["partial"], false);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    assert_eq!(lanes["L1"]["workers"], 0);
    assert_eq!(lanes["L2"]["reported"], false);
    assert_eq!(lanes["L2"]["free_slots"], 0);
    assert_eq!(lanes["L2"]["free_slots_reported"], false);
    assert_eq!(lanes["AXIOMS"]["partial"], true);
    assert_eq!(st["partial"], true);
    assert_eq!(st["complete"], false);

    // Multi-source summary coverage incomplete: only source A reports L1 summary.
    let src_a = json!({
        "pool_id": "pool-sum-a",
        "online_workers": 1, "total_workers": 1, "total_slots": 2,
        "capacity_by_lane": {"L1": {"reported": true, "workers": 5, "free_slots": 10}},
        "workers": [{"worker_id": "a1", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2}],
    });
    let src_b_no_summary = json!({
        "pool_id": "pool-sum-b",
        "online_workers": 1, "total_workers": 1, "total_slots": 2,
        "workers": [{"worker_id": "b1", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2}],
    });
    let (pool_cov, pc, stot) = fetch_from_sources(
        &[
            json!({"body": src_a.clone()}),
            json!({"body": src_b_no_summary}),
        ],
        true,
    )
    .await;
    let pool_cov = pool_cov.unwrap();
    let (lanes_cov, st_cov) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool_cov),
        pool_configured: pc,
        sources_total: stot,
        now: 1_700_000_100.0,
    });
    assert_eq!(pool_cov.distinct_sources_reported, 2);
    assert_eq!(
        lanes_cov["L1"]["partial"], true,
        "incomplete multi-source summary coverage must be partial"
    );
    assert_eq!(lanes_cov["L1"]["free_slots_reported"], false);
    assert_eq!(st_cov["partial"], true);
    assert_eq!(st_cov["complete"], false);

    // Two PROVEN INDEPENDENT pools (distinct non-empty pool_id) with identical
    // L1 summaries are SUMMED (5+5 workers, 10+10 free slots), never folded by value.
    let src_b_same_summary = json!({
        "pool_id": "pool-sum-b",
        "online_workers": 1, "total_workers": 1, "total_slots": 2,
        "capacity_by_lane": {"L1": {"reported": true, "workers": 5, "free_slots": 10}},
        "workers": [{"worker_id": "b2", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2}],
    });
    let (pool_same, pc2, stot2) = fetch_from_sources(
        &[json!({"body": src_a}), json!({"body": src_b_same_summary})],
        true,
    )
    .await;
    let pool_same = pool_same.unwrap();
    let (lanes_same, st_same) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool_same),
        pool_configured: pc2,
        sources_total: stot2,
        now: 1_700_000_100.0,
    });
    assert_eq!(lanes_same["L1"]["partial"], false);
    assert_eq!(lanes_same["L1"]["free_slots"], 20);
    assert_eq!(lanes_same["L1"]["workers"], 10);
    assert_eq!(lanes_same["L1"]["free_slots_reported"], true);
    assert_eq!(st_same["complete"], true);
}

#[tokio::test]
async fn source_invariants_anomalous_totals_and_anonymous_worker_ids() {
    for bad_total in [0, 1] {
        let body = json!({
            "online_workers": 0, "total_workers": bad_total,
            "workers": [
                {"worker_id": "r1", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2},
                {"worker_id": "r2", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2},
            ],
        });
        let (pool, _, _) = fetch_from_sources(&[json!({"body": body})], true).await;
        let pool = pool.unwrap();
        assert!(
            pool.telemetry_partial,
            "total_workers {bad_total} < rows 2 is inconsistent"
        );
        assert_eq!(pool.total_workers, 2);
        assert_eq!(pool.workers.len(), 2);
        assert!(pool.total_workers >= pool.workers.len());
        let (_, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(st["partial"], true);
        assert_eq!(st["complete"], false);
        assert_eq!(st["sources_total"], 1);
        assert_eq!(st["sources_reported"], 1);
        assert_eq!(st["sources_unavailable"], 0);
    }

    let weird = ExternalVerifierPoolSnapshot {
        sources_total: 2,
        sources_reported: 5,
        sources_unavailable: 9,
        workers: vec![normalize_worker_row(
            &json!({"worker_id": "ok", "effective_kinds": ["L1"], "available_trusted_slots": 1}),
            true,
        )],
        ..Default::default()
    };
    let (_, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&weird),
        pool_configured: true,
        sources_total: 2,
        now: 1_700_000_100.0,
    });
    let t = st["sources_total"].as_u64().unwrap();
    let r = st["sources_reported"].as_u64().unwrap();
    let u = st["sources_unavailable"].as_u64().unwrap();
    assert!(t >= r);
    assert_eq!(u, t - r);

    let src_a = json!({
        "online_workers": 3,
        "workers": [
            {"worker_id": "", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2},
            {"trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 3, "available_trusted_slots": 3},
            {"worker_id": "dup-id", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 2, "available_trusted_slots": 2},
        ],
    });
    let src_b = json!({
        "online_workers": 3,
        "workers": [
            {"worker_id": "", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 5, "available_trusted_slots": 5},
            {"trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 4, "available_trusted_slots": 4},
            {"worker_id": "dup-id", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1"], "max_concurrency": 9, "available_trusted_slots": 9},
        ],
    });
    let (pool, _, _) =
        fetch_from_sources(&[json!({"body": src_a}), json!({"body": src_b})], true).await;
    let pool = pool.unwrap();
    assert_eq!(pool.workers.len(), 5);
    let lanes = capacity::lanes_only(Some(&pool));
    assert_eq!(
        lanes["L1"]["workers"], 1,
        "only non-empty worker_id (dup-id) counts in lane workers"
    );
    assert_eq!(lanes["L1"]["free_slots"], 2);
    assert_eq!(lanes["L1"]["reported"], true);

    let anon_a = json!({
        "online_workers": 2, "total_workers": 2,
        "workers": [
            {"worker_id": "", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["L1", "L2"], "max_concurrency": 4, "available_trusted_slots": 4, "available_draft_slots": 4},
            {"trusted": true, "status": "ONLINE", "ready": true, "participant_shared_drafts": true, "mathlib": true, "max_concurrency": 3, "available_slots": 3},
        ],
    });
    let anon_b = json!({
        "online_workers": 1, "total_workers": 1,
        "workers": [
            {"worker_id": "", "trusted": true, "status": "ONLINE", "ready": true, "effective_kinds": ["AXIOMS", "L1_MATHLIB"], "max_concurrency": 2, "available_slots": 2},
        ],
    });
    let (anon_pool, _, _) =
        fetch_from_sources(&[json!({"body": anon_a}), json!({"body": anon_b})], true).await;
    let anon_pool = anon_pool.unwrap();
    assert_eq!(anon_pool.workers.len(), 3);
    let (anon_lanes, _) = capacity::project(capacity::ProjectArgs {
        pool: Some(&anon_pool),
        pool_configured: true,
        sources_total: 2,
        now: 1_700_000_100.0,
    });
    for lane in crate::verifier::lanes::CAPACITY_LANES {
        assert_eq!(anon_lanes[lane]["reported"], false, "anonymous-only {lane}");
        assert_eq!(anon_lanes[lane]["workers"], 0, "anonymous-only {lane}");
        assert_eq!(anon_lanes[lane]["free_slots"], 0, "anonymous-only {lane}");
    }
}

#[tokio::test]
async fn untrusted_primary_never_borrows_non_draft_effective_kinds_via_side_map() {
    let single_body = json!({
        "online_workers": 1, "total_workers": 1, "total_slots": 8,
        "workers": [{
            "worker_id": "w-unt-single", "trusted": false, "status": "ONLINE", "ready": true,
            "effective_kinds": ["L1", "L2", "AXIOMS", "BUILD_L1", "BUILD_L2", "CERTIFICATE"],
            "max_concurrency": 8, "active_jobs": 0,
            "available_slots": 8, "available_trusted_slots": 8, "available_draft_slots": 8,
        }],
    });
    let (client_single, pool_single) = fetch_trusted_with_client(&[single_body]).await;
    assert_eq!(pool_single.workers.len(), 1);
    assert_eq!(pool_single.workers[0]["trusted"], false);
    assert!(pool_single
        .capacity_capability_rows
        .get("w-unt-single")
        .is_some_and(|rows| !rows.is_empty()));
    let lanes_single = capacity::lanes_only(Some(&pool_single));
    assert_eq!(lanes_single["L1"]["reported"], true);
    assert_eq!(lanes_single["L1"]["workers"], 1);
    assert_eq!(lanes_single["L1"]["free_slots"], 8);
    for lane in ["L2", "AXIOMS", "BUILD_L1", "BUILD_L2", "CERTIFICATE"] {
        assert_eq!(lanes_single[lane]["reported"], false, "single {lane}");
        assert_eq!(lanes_single[lane]["workers"], 0, "single {lane}");
        assert_eq!(lanes_single[lane]["free_slots"], 0, "single {lane}");
        assert_eq!(
            lanes_single[lane]["free_slots_reported"], false,
            "single {lane}"
        );
    }
    drop(client_single);

    let src_a = json!({
        "online_workers": 2, "total_workers": 2, "total_slots": 6,
        "workers": [
            {
                "worker_id": "w-unt-shared", "trusted": false, "status": "ONLINE", "ready": true,
                "effective_kinds": ["L1"], "max_concurrency": 2, "active_jobs": 0,
                "available_trusted_slots": 2, "available_draft_slots": 2,
            },
            {
                "worker_id": "w-unt-glue", "trusted": false, "status": "ONLINE", "ready": true,
                "capability": "lean4:l1-glue", "participant_shared_drafts": false,
                "max_concurrency": 4, "active_jobs": 0,
                "available_trusted_slots": 4, "available_draft_slots": 4,
            },
        ],
    });
    let src_b = json!({
        "online_workers": 2, "total_workers": 2, "total_slots": 12,
        "workers": [
            {
                "worker_id": "w-unt-shared", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": ["L2", "AXIOMS"], "max_concurrency": 6, "active_jobs": 0,
                "available_trusted_slots": 6,
            },
            {
                "worker_id": "w-unt-glue", "trusted": true, "status": "ONLINE", "ready": true,
                "effective_kinds": ["L2", "L1_MATHLIB"], "max_concurrency": 6, "active_jobs": 0,
                "available_trusted_slots": 6, "available_draft_slots": 6,
            },
        ],
    });
    let (client_cross, pool_cross) = fetch_trusted_with_client(&[src_a, src_b]).await;
    assert_eq!(pool_cross.workers.len(), 2);
    for wid in ["w-unt-shared", "w-unt-glue"] {
        assert_eq!(
            pool_cross.capacity_capability_rows.get(wid).map(Vec::len),
            Some(2)
        );
    }
    let (lanes_cross, _) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool_cross),
        pool_configured: true,
        sources_total: 2,
        now: 1_700_000_100.0,
    });
    assert_eq!(lanes_cross["L2"]["reported"], false);
    assert_eq!(lanes_cross["L2"]["workers"], 0);
    assert_eq!(lanes_cross["L2"]["free_slots"], 0);
    assert_eq!(lanes_cross["L2"]["free_slots_reported"], false);
    assert_eq!(lanes_cross["AXIOMS"]["reported"], false);
    assert_eq!(lanes_cross["AXIOMS"]["workers"], 0);
    assert_eq!(lanes_cross["AXIOMS"]["free_slots"], 0);
    assert_eq!(lanes_cross["L1"]["reported"], true);
    assert_eq!(lanes_cross["L1"]["workers"], 2);
    assert_eq!(lanes_cross["L1"]["free_slots"], 6);
    assert_eq!(lanes_cross["L1_MATHLIB"]["reported"], true);
    assert_eq!(lanes_cross["L1_MATHLIB"]["workers"], 1);
    assert_eq!(lanes_cross["L1_MATHLIB"]["free_slots"], 4);
    drop(client_cross);
}
