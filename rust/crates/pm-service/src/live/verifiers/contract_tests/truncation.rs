use super::client::MAX_POOL_RESPONSE_BYTES;
use super::*;
use crate::workbench::ImportEvidence;

/// Reproduce legacy PMEV `host_stats` row limit and pre-#45 `encode_stats` byte
/// trimming without explicit truncation flags (retained for legacy heuristic).
fn build_pmev_10k_replies() -> (Value, Value, usize, usize) {
    let now_ms = 1_700_000_100_000i64;
    let mut owned = Vec::new();
    for i in 0..10_000i32 {
        let (ready, status, quarantined, probe_pending, mut age_ms, active) = match i % 5 {
            0 | 1 => (true, "ONLINE", false, false, 0i64, 0u64),
            2 => (false, "PROBING", false, true, 0i64, 0u64),
            3 => (false, "QUARANTINED", true, false, 0i64, 0u64),
            _ => (false, "OFFLINE", false, false, 180_000i64, 0u64),
        };
        if i == 0 {
            age_ms = 60_000;
        }
        let id = if i == 0 {
            "busy".to_string()
        } else {
            format!("node-{i}")
        };
        let active = if i == 0 { 1u64 } else { active };
        let max_concurrency = active.max(1);
        let row = json!({
            "worker_id": id,
            "member_id": id,
            "status": status,
            "health_status": if status == "ONLINE" { "HEALTHY" } else { status },
            "ready": if status == "PROBING" { true } else { ready },
            "probe_pending": probe_pending,
            "trusted": ready,
            "participant_shared_drafts": ready,
            "capability": "lean4:l1",
            "active_jobs": active,
            "max_concurrency": max_concurrency,
            "available_slots": if ready { max_concurrency - active } else { 0 },
            "canary_passed": 1,
            "canary_failed": 0,
            "quarantined": quarantined,
            "last_seen": (now_ms - age_ms) / 1000,
            "seen_at_ms": now_ms - age_ms,
        });
        owned.push((now_ms - age_ms, row, ready, status == "ONLINE", quarantined));
    }
    owned.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1["worker_id"].as_str().cmp(&b.1["worker_id"].as_str()))
    });
    let total_workers = owned.len() as u64;
    let online_workers = owned.iter().filter(|r| r.3).count() as u64;
    let quarantined_workers = owned.iter().filter(|r| r.4).count() as u64;

    let sql_all: Vec<Value> = owned.iter().map(|r| r.1.clone()).collect();
    let sql_limited: Vec<Value> = sql_all.into_iter().take(2_000).collect();
    assert!(sql_limited.iter().all(|r| r["worker_id"] != "busy"));

    let encode = |rows: Vec<Value>| -> Value {
        let mut answer = json!({
            "online_workers": online_workers,
            "total_workers": total_workers,
            "trusted_workers": online_workers,
            "draft_workers": online_workers,
            "quarantined_workers": quarantined_workers,
            "busy_slots": 1,
            "total_slots": online_workers,
            "queued_jobs": 2,
            "queued_trusted_jobs": 1,
            "queued_draft_jobs": 1,
            "leased_jobs": 1,
            "workers": rows,
        });
        loop {
            let bytes = serde_json::to_vec(&answer).unwrap();
            if bytes.len() < PMEV_ENCODE_STATS_MAX_BYTES {
                break;
            }
            let len = answer["workers"].as_array().unwrap().len();
            assert!(len > 0);
            let keep = len * (PMEV_ENCODE_STATS_MAX_BYTES - 1) / bytes.len();
            let truncate_to = keep.min(len - 1);
            answer["workers"]
                .as_array_mut()
                .unwrap()
                .truncate(truncate_to);
        }
        answer
    };
    let byte_truncated = encode(sql_limited);
    assert!(serde_json::to_vec(&byte_truncated).unwrap().len() < PMEV_ENCODE_STATS_MAX_BYTES);
    let rows_len = byte_truncated["workers"].as_array().unwrap().len();
    assert!(
        rows_len < 2_000 && rows_len > 100,
        "byte-truncated to {rows_len} rows"
    );
    assert!(byte_truncated["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["worker_id"] != "busy"));

    let mut overlap_rows: Vec<Value> = Vec::new();
    for r in byte_truncated["workers"]
        .as_array()
        .unwrap()
        .iter()
        .take(80)
    {
        overlap_rows.push(r.clone());
    }
    let overlapping_second = json!({
        "online_workers": 500,
        "total_workers": 500,
        "busy_slots": 0,
        "total_slots": 500,
        "leased_jobs": 0,
        "workers": overlap_rows,
    });
    (
        byte_truncated,
        overlapping_second,
        total_workers as usize,
        rows_len,
    )
}

#[tokio::test]
async fn pmev_10k_byte_truncated_samples_preserve_totals_and_mark_partial_or_summary() {
    let (truncated_body, overlap_body, total_workers, sample_rows) = build_pmev_10k_replies();
    assert_eq!(total_workers, 10_000);
    assert!(sample_rows > 80);

    // 1) Single byte-truncated legacy source without flags: heuristic partial.
    let s1 = spawn_mock_bytes(200, serde_json::to_vec(&truncated_body).unwrap()).await;
    let client =
        ExternalVerifierPoolClient::new(None, [(s1.url.clone(), "tok-0123456789abcdef".into())])
            .unwrap();
    let pool = client.fetch().await.unwrap();
    assert_eq!(pool.workers.len(), sample_rows);
    assert_eq!(pool.total_workers, 10_000);
    assert!(pool.details_truncated);
    let expected_online = truncated_body["online_workers"].as_u64().unwrap();
    assert_eq!(pool.online_workers as u64, expected_online);
    let (_, status) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool),
        pool_configured: true,
        sources_total: 1,
        now: 1_700_000_100.0,
    });
    assert_eq!(status["details_truncated"], true);
    assert_eq!(status["partial"], true);
    assert_eq!(status["complete"], false);
    assert_eq!(status["unavailable"], false);

    // 2) Overlapping second source with incomplete details: conservative max.
    let s2 = spawn_mock_bytes(200, serde_json::to_vec(&overlap_body).unwrap()).await;
    let overlap_client = ExternalVerifierPoolClient::new(
        None,
        [
            (s1.url.clone(), "tok-a-0123456789abcdef".into()),
            (s2.url.clone(), "tok-b-0123456789abcdef".into()),
        ],
    )
    .unwrap();
    let overlap_pool = overlap_client.fetch().await.unwrap();
    assert_eq!(overlap_pool.total_workers, 10_000);
    assert_eq!(overlap_pool.online_workers as u64, expected_online);
    assert_eq!(overlap_pool.busy_slots, 1);
    assert_eq!(
        overlap_pool.total_slots,
        truncated_body["total_slots"].as_i64().unwrap()
    );
    assert_eq!(overlap_pool.workers.len(), sample_rows);
    assert!(overlap_pool.details_truncated);
    assert!(overlap_pool.telemetry_partial);
    let (overlap_lanes, overlap_status) = capacity::project(capacity::ProjectArgs {
        pool: Some(&overlap_pool),
        pool_configured: true,
        sources_total: 2,
        now: 1_700_000_100.0,
    });
    assert_eq!(overlap_status["partial"], true);
    assert_eq!(overlap_status["complete"], false);
    assert_eq!(overlap_status["unavailable"], false);
    assert_eq!(overlap_lanes["L1"]["partial"], true);
    assert_eq!(overlap_lanes["L1"]["free_slots_reported"], false);

    // 3) Same 10k byte-truncated detail WITH complete optional lane summary.
    let mut with_summary = truncated_body.clone();
    with_summary["capacity_by_lane"] = json!({
        "L1": {"reported": true, "workers": 3600, "free_slots": 2500},
        "L1_MATHLIB": {"reported": true, "workers": 3500, "free_slots": 2400},
    });
    let s3 = spawn_mock_bytes(200, serde_json::to_vec(&with_summary).unwrap()).await;
    let summary_client =
        ExternalVerifierPoolClient::new(None, [(s3.url.clone(), "tok-c-0123456789abcdef".into())])
            .unwrap();
    let summary_pool = summary_client.fetch().await.unwrap();
    assert_eq!(summary_pool.total_workers, 10_000);
    assert_eq!(summary_pool.workers.len(), sample_rows);
    let (lanes, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&summary_pool),
        pool_configured: true,
        sources_total: 1,
        now: 1_700_000_100.0,
    });
    assert_eq!(lanes["L1"]["free_slots"], 2_500);
    assert_eq!(lanes["L1"]["workers"], 3_600);
    assert_eq!(lanes["L1"]["partial"], false);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    assert_eq!(st["details_truncated"], true);
    assert_eq!(
        st["partial"], true,
        "uncovered lanes without summary remain partial"
    );
    assert_eq!(st["unavailable"], false);
}

#[tokio::test]
async fn pool_response_byte_limit_boundary_is_preserved() {
    let exact_len = MAX_POOL_RESPONSE_BYTES;
    let prefix = b"{\"pad\":\"";
    let suffix = b"\"}";
    let mut exact_body = Vec::with_capacity(exact_len);
    exact_body.extend_from_slice(prefix);
    exact_body.resize(exact_len - suffix.len(), b'b');
    exact_body.extend_from_slice(suffix);
    assert_eq!(exact_body.len(), exact_len);
    serde_json::from_slice::<Value>(&exact_body).unwrap();

    let s_exact = spawn_mock_bytes(200, exact_body).await;
    let client_exact = ExternalVerifierPoolClient::new(
        None,
        [(s_exact.url.clone(), "tok-d-0123456789abcdef".into())],
    )
    .unwrap();
    let exact_pool = client_exact.fetch().await;
    assert!(exact_pool.is_some(), "exact limit must be accepted");

    let s_over = spawn_mock_bytes(200, {
        let mut v = Vec::with_capacity(MAX_POOL_RESPONSE_BYTES + 1);
        v.extend_from_slice(prefix);
        v.resize(MAX_POOL_RESPONSE_BYTES + 1 - suffix.len(), b'b');
        v.extend_from_slice(suffix);
        v
    })
    .await;
    let client_over = ExternalVerifierPoolClient::new(
        None,
        [(s_over.url.clone(), "tok-e-0123456789abcdef".into())],
    )
    .unwrap();
    let over_pool = client_over.fetch().await;
    assert!(over_pool.is_none(), "limit + 1 must be rejected");

    let (lanes, st) = capacity::project(capacity::ProjectArgs {
        pool: over_pool.as_ref(),
        pool_configured: true,
        sources_total: 1,
        now: 1_700_000_100.0,
    });
    assert_eq!(st["unavailable"], true);
    assert_eq!(st["complete"], false);
    assert_eq!(st["partial"], false);
    assert_eq!(lanes["L1"]["free_slots_reported"], false);
}

#[tokio::test]
async fn pmev_45_worker_details_fields_validation_and_contradictions() {
    let base_worker = json!({
        "worker_id": "w-wd-1", "trusted": true, "status": "ONLINE", "ready": true,
        "mathlib": true, "effective_kinds": ["L1"], "max_concurrency": 4,
        "active_jobs": 0, "available_slots": 4, "available_trusted_slots": 4,
        "available_draft_slots": 4, "jobs_reported": false, "historical_counters": "uncollected",
    });
    // A) `worker_details_truncated: true` alone (workers_truncated absent) marks truncated.
    let a_body = json!({
        "online_workers": 5, "total_workers": 5,
        "worker_details_truncated": true, "worker_details_total": 5,
        "worker_details_returned": 1, "worker_details_truncation_reason": "row_limit",
        "workers": [base_worker.clone()],
    });
    // Note: worker_details_returned 1 == workers.len() 1 -> consistent.
    let (_, a_pool) = fetch_trusted_with_client(&[a_body]).await;
    assert!(a_pool.details_truncated);
    let (_, a_st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&a_pool),
        pool_configured: true,
        sources_total: 1,
        now: 1_700_000_100.0,
    });
    assert_eq!(a_st["details_truncated"], true);
    assert_eq!(a_st["partial"], true);
    assert_eq!(a_st["complete"], false);

    // B) Contradictory `worker_details_*` / `workers_truncated` combinations all
    // keep the source (sources_reported=1, import_evidence intact) and mark partial.
    let contradictions = [
        // Flag disagreement between workers_truncated and worker_details_truncated.
        json!({"workers_truncated": false, "worker_details_truncated": true, "worker_details_total": 1, "worker_details_returned": 1}),
        // Explicit false flags contradicted by total > returned rows.
        json!({"workers_truncated": false, "worker_details_truncated": false, "total_workers": 20, "worker_details_total": 20, "worker_details_returned": 1}),
        // worker_details_returned disagrees with actual workers array length.
        json!({"workers_truncated": false, "worker_details_truncated": false, "worker_details_total": 1, "worker_details_returned": 9}),
        // worker_details_total smaller than rows array length.
        json!({"worker_details_total": 0, "worker_details_returned": 1}),
        // worker_details_total disagrees with total_workers.
        json!({"total_workers": 5, "worker_details_total": 3, "worker_details_returned": 1}),
        // Non-boolean worker_details_truncated ignored leniently -> partial, kept.
        json!({"worker_details_truncated": "yes"}),
    ];
    for extra in contradictions {
        let mut body = json!({
            "online_workers": 1, "total_workers": 1,
            "workers": [base_worker.clone()],
        });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let (client, pool) = fetch_trusted_with_client(&[body]).await;
        assert_eq!(pool.sources_reported, 1, "source kept for {extra}");
        assert_eq!(pool.sources_unavailable, 0);
        assert_eq!(pool.workers.len(), 1);
        assert!(
            pool.telemetry_partial,
            "contradiction marks telemetry_partial: {extra}"
        );
        let (lanes, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(st["partial"], true, "{extra}");
        assert_eq!(st["complete"], false, "{extra}");
        assert_eq!(st["unavailable"], false, "{extra}");
        assert_eq!(lanes["L1"]["free_slots_reported"], false);
        assert_eq!(capacity::available_by_queue(&pool), None);
        let task = pm_domain::TaskSummaryRecord::default();
        assert!(
            client
                .import_evidence()
                .check(&task, &BTreeSet::from(["Mathlib"]))
                .environment_ready,
            "import evidence survives worker_details contradictions ({extra})"
        );
    }
}

#[tokio::test]
async fn pmev_45_capacity_partial_and_malformed_flags_never_drop_source() {
    let worker = json!({
        "worker_id": "w-cp-1", "trusted": true, "status": "ONLINE", "ready": true,
        "mathlib": true, "effective_kinds": ["L1"], "max_concurrency": 4,
        "available_trusted_slots": 4, "available_draft_slots": 4, "available_slots": 4,
    });
    for cp in [json!(true), json!("yes"), json!(1)] {
        let body = json!({
            "online_workers": 1, "total_workers": 1,
            "capacity_partial": cp.clone(),
            "workers": [worker.clone()],
        });
        let (client, pool) = fetch_trusted_with_client(&[body]).await;
        assert_eq!(pool.sources_reported, 1);
        assert_eq!(pool.sources_unavailable, 0);
        let (lanes, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(st["partial"], true, "cp={cp}");
        assert_eq!(st["complete"], false, "cp={cp}");
        assert_eq!(st["unavailable"], false);
        for lane in crate::verifier::lanes::CAPACITY_LANES {
            assert_eq!(lanes[lane]["partial"], true, "cp={cp} {lane}");
            assert_eq!(lanes[lane]["free_slots_reported"], false);
        }
        assert_eq!(capacity::available_by_queue(&pool), None);
        let task = pm_domain::TaskSummaryRecord::default();
        assert!(
            client
                .import_evidence()
                .check(&task, &BTreeSet::from(["Mathlib"]))
                .environment_ready
        );
    }

    // Explicit `capacity_partial: false` and `null` on a complete source do NOT
    // mark capacity partial.
    for cp in [json!(false), Value::Null] {
        let body = json!({
            "online_workers": 1, "total_workers": 1, "capacity_partial": cp,
            "workers": [worker.clone()],
        });
        let (_, pool) = fetch_trusted_with_client(&[body]).await;
        let (lanes, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(st["complete"], true);
        assert_eq!(lanes["L1"]["partial"], false);
        assert_eq!(lanes["L1"]["free_slots_reported"], true);
        assert_eq!(capacity::available_by_queue(&pool), Some((4, 4)));
    }
}

#[tokio::test]
async fn historical_counters_uncollected_forces_unreported_history() {
    let body = json!({
        "online_workers": 1, "total_workers": 1,
        "done_jobs": 7, "failed_jobs": 2, "jobs_reported": true,
        "historical_counters": "uncollected",
        "workers": [{
            "worker_id": "w-hist", "trusted": true, "status": "ONLINE", "ready": true,
            "jobs_completed": 7, "jobs_failed": 2, "jobs_reported": true,
            "historical_counters": "uncollected", "canary_passed": 0, "canary_failed": 0,
            "effective_kinds": ["L1"], "available_trusted_slots": 1,
        }],
    });
    let (_, pool) = fetch_trusted_with_client(&[body]).await;
    assert!(
        !pool.jobs_reported,
        "uncollected pool history forces jobs_reported=false"
    );
    assert_eq!(pool.workers[0]["jobs_reported"], false);
    assert_eq!(pool.job_counts.get("DONE").copied(), Some(7));
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let v = project_verifier_pool(&svc, Some(&pool), true, 1, 1_700_000_100.0)
        .unwrap()
        .payload;
    assert_eq!(v["jobs_reported"], false);
    assert_eq!(v["jobs"]["DONE"], 7);
    assert_eq!(v["workers"][0]["jobs_reported"], false);
}
