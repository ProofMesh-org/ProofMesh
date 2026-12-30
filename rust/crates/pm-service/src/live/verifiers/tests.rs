use super::*;

mod capacity_tests;
mod client;

#[test]
fn verifiers_etag_ignores_heartbeat_timestamp_and_wait_age() {
    let a = json!({
        "verifier_mode": "remote",
        "jobs": {"QUEUED": 1},
        "queued": {"count": 1, "max_wait_ms": 120.5},
        "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 100.0}],
    });
    let b = json!({
        "verifier_mode": "remote",
        "jobs": {"QUEUED": 1},
        "queued": {"count": 1, "max_wait_ms": 999.9},
        "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 150.0}],
    });
    let c = json!({
        "verifier_mode": "remote",
        "jobs": {"QUEUED": 2},
        "queued": {"count": 2, "max_wait_ms": 999.9},
        "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 150.0}],
    });
    assert_eq!(verifiers_etag(&a), verifiers_etag(&b));
    assert_ne!(verifiers_etag(&a), verifiers_etag(&c));
}

#[test]
fn project_admin_live_excludes_hardware_fields_from_workers() {
    let live = json!({
        "runtime": {"version": "3.3.0"},
        "outcomes": {"tasks_total": 1},
        "alerts": [],
        "online": {
            "total_nodes": 2,
            "role_counts": {"planner": 0, "prover": 1, "verifier": 1, "researcher": 0},
            "planners": {"count": 0, "members": []},
            "provers": {"count": 1, "members": []},
            "verifiers": {"online_workers": 1},
        },
        "leaderboards": {
            "verifiers": [{
                "worker_id": "w1",
                "member_id": "Ada",
                "status": "ONLINE",
                "trusted": true,
                "participant_shared_drafts": false,
                "active_jobs": 1,
                "max_concurrency": 4,
                "worker_version": "3.3.0",
                "health_status": "HEALTHY",
                "probe_pending": false,
                "hardware": {"cpu": {"logical_cores": 32}},
                "hardware_at": 1700000000.0,
            }]
        }
    });
    let admin_live = project_admin_live(&live, "remote");
    let workers = admin_live["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0]["worker_id"], "w1");
    assert_eq!(workers[0]["member_id"], "Ada");
    assert!(workers[0].get("hardware").is_none());
    assert!(workers[0].get("hardware_at").is_none());
    assert_eq!(admin_live["online"]["provers"], 1);
}

fn test_live_service() -> LiveService<(), pm_data::MockSystemRepository> {
    use crate::auth::StaticTokenConfig;
    use crate::live::tiers::TierConfig;
    let info = pm_domain::RuntimeInfo {
        service: pm_domain::SERVICE_NAME.to_string(),
        version: pm_domain::HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: pm_domain::RuntimeEndpoints::default(),
    };
    LiveService::new(
        (),
        pm_data::MockSystemRepository::new(info),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    )
}

#[test]
fn project_verifier_pool_emits_online_and_total_workers() {
    let svc = test_live_service();
    let now = 1_700_000_000.0;
    let empty = project_verifier_pool(&svc, None, false, 0, now).unwrap();
    assert_eq!(empty.payload["online_workers"], 0);
    assert_eq!(empty.payload["total_workers"], 0);
    assert_eq!(empty.payload["workers"], json!([]));
    assert!(empty.payload.get("queued_trusted_jobs").is_none());

    let snap = ExternalVerifierPoolSnapshot {
        online_workers: 3,
        total_workers: 2, // max(total_workers, online_workers) -> 3
        workers: vec![json!({"worker_id": "w1", "status": "ONLINE"})],
        queued_jobs: 4,
        ..Default::default()
    };
    let populated = project_verifier_pool(&svc, Some(&snap), true, 1, now).unwrap();
    assert_eq!(populated.payload["online_workers"], 3);
    assert_eq!(populated.payload["total_workers"], 3);
    assert_eq!(populated.payload["jobs"]["QUEUED"], 4);
    assert_eq!(populated.payload["queued"]["count"], 4);

    assert!(populated.payload.get("queued_trusted_jobs").is_none());
    assert!(populated.payload.get("available_draft_slots").is_none());

    let mut shared = ExternalVerifierPoolSnapshot {
        online_workers: 1,
        total_workers: 1,
        queued_jobs: 4,
        queue_split: Some((4, 0)),
        workers: vec![json!({
            "worker_id":"shared", "trusted":true, "status":"ONLINE",
            "max_concurrency":5, "active_jobs":1, "available_slots":3,
            "available_trusted_slots":2, "available_draft_slots":3
        })],
        ..Default::default()
    };
    let pool = project_verifier_pool(&svc, Some(&shared), true, 1, now).unwrap();
    assert_eq!(pool.payload["queued_trusted_jobs"], 4);
    assert_eq!(pool.payload["queued_draft_jobs"], 0);
    assert_eq!(pool.payload["queued"]["count"], 4);
    assert_eq!(pool.payload["jobs"]["QUEUED"], 4);
    assert_eq!(pool.payload["available_trusted_slots"], 2);
    assert_eq!(pool.payload["available_draft_slots"], 3);
    shared.queue_split = Some((2, 2));
    assert_ne!(
        pool.etag,
        project_verifier_pool(&svc, Some(&shared), true, 1, now)
            .unwrap()
            .etag
    );

    // Hand-built snapshot with contradictory split (t + d != queued_jobs):
    // never emit classification that violates t+d == jobs.QUEUED == queued.count.
    shared.queue_split = Some((1, 1));
    let inconsistent = project_verifier_pool(&svc, Some(&shared), true, 1, now).unwrap();
    assert!(inconsistent.payload.get("queued_trusted_jobs").is_none());
    assert!(inconsistent.payload.get("queued_draft_jobs").is_none());
    assert!(inconsistent
        .payload
        .get("available_trusted_slots")
        .is_none());
    assert_eq!(inconsistent.payload["jobs"]["QUEUED"], 4);
    assert_eq!(inconsistent.payload["queued"]["count"], 4);
    shared.queue_split = Some((4, 0));

    shared.online_workers = 2;
    shared.total_workers = 2;
    assert_eq!(capacity::available_by_queue(&shared), None);
    shared
        .workers
        .push(json!({"worker_id":"probe", "status":"PROBING"}));
    assert_eq!(capacity::available_by_queue(&shared), Some((2, 3)));
    shared.workers[0]["quarantined"] = json!(true);
    assert_eq!(capacity::available_by_queue(&shared), Some((0, 0)));
    shared.workers[0]["quarantined"] = json!(false);
    shared.workers[0]["available_trusted_slots"] = Value::Null;
    assert_eq!(capacity::available_by_queue(&shared), None);

    // Partial source outage, detail truncation, or telemetry partiality also
    // suppress `available_by_queue` rather than reporting a partial sum.
    for mutate in [
        (0, true, false, false),
        (0, false, true, false),
        (0, false, false, true),
        (1, false, false, false),
    ] {
        let mut partial = shared.clone();
        partial.workers[0]["available_trusted_slots"] = json!(2);
        partial.sources_unavailable = mutate.0;
        partial.details_truncated = mutate.1;
        partial.telemetry_partial = mutate.2;
        partial.capacity_partial = mutate.3;
        assert_eq!(capacity::available_by_queue(&partial), None, "{mutate:?}");
    }

    let larger_total = ExternalVerifierPoolSnapshot {
        online_workers: 2,
        total_workers: 5,
        ..Default::default()
    };
    let with_offline = project_verifier_pool(&svc, Some(&larger_total), true, 1, now).unwrap();
    assert_eq!(with_offline.payload["online_workers"], 2);
    assert_eq!(with_offline.payload["total_workers"], 5);
}

#[test]
fn chronic_env_faults_worker_is_downgraded_and_telemetry_propagates() {
    let raw_worker = json!({
        "worker_id": "compat-bad-1",
        "status": "ONLINE",
        "ready": true,
        "trusted_dispatch": true,
        "health_status": "HEALTHY",
        "max_concurrency": 4,
        "active_jobs": 0,
        "available_slots": 4,
        "effective_kinds": ["draft", "trusted"],
        "jobs_completed": 0,
        "jobs_failed": 194,
        "environment_faults": 100,
        "capacity_expires_at": 1_700_000_090.0,
    });
    let raw_worker = normalize_worker_row(&raw_worker, false);
    assert_eq!(raw_worker["health_status"], "DEGRADED");
    assert_eq!(raw_worker["ready"], false);
    assert_eq!(raw_worker["trusted_dispatch"], false);
    assert_eq!(raw_worker["available_slots"], 0);
    assert_eq!(raw_worker["degraded_reason"], "CHRONIC_ENV_FAULTS");
    assert!(raw_worker.get("effective_kinds").is_none());

    // Uncollected history (PMEV #45 `historical_counters`) never triggers
    // chronic-fault health downgrade from placeholder counters.
    let uncollected = normalize_worker_row(
        &json!({
            "worker_id": "pmev-uncollected", "trusted": true, "status": "ONLINE", "ready": true,
            "health_status": "HEALTHY", "canary_failed": 20, "canary_passed": 0,
            "jobs_completed": 0, "jobs_failed": 100, "environment_faults": 100,
            "jobs_reported": false, "historical_counters": "uncollected",
        }),
        true,
    );
    assert_eq!(uncollected["health_status"], "HEALTHY");
    assert_eq!(uncollected["jobs_reported"], false);
    assert!(uncollected.get("mathlib").is_none());

    let svc = test_live_service();
    let snap = ExternalVerifierPoolSnapshot {
        online_workers: 1,
        total_workers: 1,
        workers: vec![raw_worker],
        job_counts: BTreeMap::from([("DONE".into(), 5), ("FAILED".into(), 94)]),
        attempt_classes: BTreeMap::from([("ENV_FAULT".into(), 100), ("PROOF_REJECTED".into(), 94)]),
        queued_max_wait_ms: Some(450),
        queue_wait_ms: Some(json!({"count": 10, "p50_ms": 120.0, "p95_ms": 400.0})),
        worker_attempt_ms: Some(json!({"count": 10, "p50_ms": 2500.0, "p95_ms": 9100.0})),
        peak_rss_mb: Some(json!({"count": 10, "p50_mb": 1024.0, "max_mb": 2048.0})),
        ..Default::default()
    };
    let projected = project_verifier_pool(&svc, Some(&snap), true, 1, 1_700_000_000.0).unwrap();
    assert_eq!(projected.payload["jobs"]["FAILED_ENV"], 100);
    assert_eq!(projected.payload["jobs"]["FAILED"], 94);
    assert_eq!(projected.payload["attempt_classes"]["ENV_FAULT"], 100);
    assert_eq!(projected.payload["queued"]["max_wait_ms"], 450);
    assert_eq!(projected.payload["queue_wait_ms"]["p50_ms"], 120.0);
    assert_eq!(projected.payload["worker_attempt_ms"]["p95_ms"], 9100.0);
    assert_eq!(projected.payload["peak_rss_mb"]["max_mb"], 2048.0);

    let mut mutated = projected.payload.clone();
    mutated["workers"][0]["capacity_expires_at"] = json!(1_700_000_999.0);
    mutated["workers"][0]["hardware_at"] = json!(1_700_000_888.0);
    mutated["workers"][0]["last_selfcheck"] = json!(1_700_000_777.0);
    assert_eq!(verifiers_etag(&projected.payload), verifiers_etag(&mutated));
}
