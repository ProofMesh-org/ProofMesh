use super::*;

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

#[tokio::test]
async fn pool_client_merges_trusted_and_draft_summary_and_degrades_on_404() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    let draft_url = spawn_mock(
        "200 OK",
        r#"{"online_workers":1,"ready_workers":1,"busy_workers":0,"queued_jobs":2,"workers":[{"worker_id":"draft-abc123","member_id":"Crescent12138","ready":true,"busy":false,"jobs_completed":3,"last_seen":1700000010}]}"#,
    )
    .await;
    let trusted_url = spawn_mock(
        "200 OK",
        r#"{"online_workers":1,"total_workers":1,"busy_slots":1,"total_slots":1,"queued_jobs":1,"leased_jobs":1,"workers":[{"worker_id":"trusted-1","status":"ONLINE","trusted":true,"active_jobs":1,"max_concurrency":1,"jobs_completed":5,"last_seen":1700000020}]}"#,
    )
    .await;

    let client = ExternalVerifierPoolClient::new(
        Some(ExternalVerifierPoolConfig {
            url: draft_url.clone(),
            token: Some("draft-submit-secret-0123456789abcdef".into()),
        }),
        Some((trusted_url, "trusted-submit-secret-0123456789abcdef".into())),
    )
    .unwrap();
    let snap = client.fetch().await.unwrap();
    assert_eq!(snap.online_workers, 2);
    assert_eq!(snap.total_workers, 2);
    assert_eq!(snap.busy_slots, 1);
    assert_eq!(snap.total_slots, 2);
    assert_eq!(snap.queued_jobs, 3);
    assert_eq!(snap.queue_split, None);
    assert_eq!(snap.leased_jobs, 1);
    assert_eq!(snap.workers.len(), 2);
    assert_eq!(snap.workers[0]["worker_id"], "trusted-1");
    assert_eq!(snap.workers[0]["trusted"], true);
    assert_eq!(snap.workers[1]["worker_id"], "draft-abc123");
    assert_eq!(snap.workers[1]["member_id"], "Crescent12138");
    assert_eq!(snap.workers[1]["participant_shared_drafts"], true);
    assert_eq!(snap.workers[1]["health_status"], "HEALTHY");

    let unified = spawn_mock(
        "200 OK",
        r#"{"online_workers":1,"total_workers":1,"queued_jobs":9,"queued_trusted_jobs":9,"queued_draft_jobs":0,"jobs":{"QUEUED":9},
        "workers":[{"worker_id":"shared","status":"ONLINE","trusted":true,"max_concurrency":4,"active_jobs":1,"available_slots":3,"available_trusted_slots":0,"available_draft_slots":3}]}"#,
    ).await;
    let second = spawn_mock(
        "200 OK",
        r#"{"online_workers":1,"total_workers":1,"queued_jobs":3,"queued_trusted_jobs":1,"queued_draft_jobs":2,
        "workers":[{"worker_id":"shared","status":"ONLINE","trusted":true,"max_concurrency":4,"active_jobs":1,"available_slots":3,"available_trusted_slots":3,"available_draft_slots":3}]}"#,
    ).await;
    let combined = ExternalVerifierPoolClient::new(
        None,
        [(unified.clone(), "one".into()), (second, "two".into())],
    )
    .unwrap()
    .fetch()
    .await
    .unwrap();
    assert_eq!(combined.queue_split, Some((10, 2)));
    assert_eq!(combined.queued_jobs, 12);
    assert_eq!(capacity::available_by_queue(&combined), Some((0, 3)));

    for incompatible in [
        r#"{"queued_jobs":2}"#,
        r#"{"queued_jobs":2,"queued_trusted_jobs":2}"#,
        r#"{"queued_jobs":2,"queued_trusted_jobs":0,"queued_draft_jobs":1}"#,
        r#"{"queued_jobs":2,"queued_trusted_jobs":-1,"queued_draft_jobs":2}"#,
    ] {
        let mixed = ExternalVerifierPoolClient::new(
            None,
            [
                (unified.clone(), "one".into()),
                (spawn_mock("200 OK", incompatible).await, "two".into()),
            ],
        )
        .unwrap()
        .fetch()
        .await
        .unwrap();
        assert_eq!(mixed.queue_split, None);
        assert_eq!(mixed.queued_jobs, 11);
    }

    // Graceful 404 degradation when trusted server lacks /v1/stats
    let old_trusted = spawn_mock("404 Not Found", r#"{"error":"not_found"}"#).await;
    let mixed_client = ExternalVerifierPoolClient::new(
        Some(ExternalVerifierPoolConfig {
            url: draft_url.clone(),
            token: Some("draft-submit-secret-0123456789abcdef".into()),
        }),
        [
            (
                old_trusted.clone(),
                "trusted-submit-secret-0123456789abcdef".into(),
            ),
            (
                spawn_mock(
                    "200 OK",
                    r#"{"online_workers":1,"total_workers":1,"total_slots":1,"workers":[{"worker_id":"axioms","effective_kinds":["AXIOMS"]}]}"#,
                )
                .await,
                "a".repeat(32),
            ),
            (
                spawn_mock(
                    "200 OK",
                    r#"{"online_workers":1,"total_workers":1,"total_slots":1,"workers":[{"worker_id":"l2","effective_kinds":["L2"]}]}"#,
                )
                .await,
                "b".repeat(32),
            ),
        ],
    )
    .unwrap();
    let mixed = mixed_client.fetch().await.unwrap();
    assert_eq!(mixed.online_workers, 3);
    assert_eq!(mixed.workers.len(), 3);
    assert_eq!(mixed.workers[0]["effective_kinds"], json!(["AXIOMS"]));
    assert_eq!(mixed.workers[1]["effective_kinds"], json!(["L2"]));
    assert_eq!(mixed.workers[2]["participant_shared_drafts"], true);

    let partial_client = ExternalVerifierPoolClient::new(
        Some(ExternalVerifierPoolConfig {
            url: draft_url,
            token: Some("draft-submit-secret-0123456789abcdef".into()),
        }),
        Some((old_trusted, "trusted-submit-secret-0123456789abcdef".into())),
    )
    .unwrap();
    let partial = partial_client.fetch().await.unwrap();
    assert_eq!(partial.online_workers, 1);
    assert_eq!(partial.workers.len(), 1);
    assert_eq!(partial.job_counts.get("DONE").copied(), Some(3));

    // When an upstream draft bridge omits `leased_jobs` but reports busy workers
    // and completed jobs, `live_verifiers_summary` must surface matching CLAIMED/DONE counts.
    let busy_draft_url = spawn_mock(
        "200 OK",
        r#"{"online_workers":2,"ready_workers":2,"busy_workers":2,"queued_jobs":1,"workers":[{"worker_id":"d1","ready":true,"busy":true,"jobs_completed":7,"jobs_failed":1,"last_seen":1700000010},{"worker_id":"d2","ready":true,"busy":true,"jobs_completed":2,"last_seen":1700000011}]}"#,
    )
    .await;
    let busy_client = ExternalVerifierPoolClient::new(
        Some(ExternalVerifierPoolConfig {
            url: busy_draft_url,
            token: None,
        }),
        None,
    )
    .unwrap();
    let busy_snap = busy_client.fetch().await.unwrap();
    assert_eq!(busy_snap.busy_slots, 2);
    assert_eq!(busy_snap.leased_jobs, 2);
    let summary = live_verifiers_summary("remote", "lean", false, Some(&busy_snap));
    assert_eq!(summary["busy_slots"], 2);
    assert_eq!(summary["jobs"]["CLAIMED"], 2);
    assert_eq!(summary["jobs"]["QUEUED"], 1);
    assert_eq!(summary["jobs"]["DONE"], 9);
    assert_eq!(summary["jobs"]["FAILED"], 1);
    assert_eq!(capacity::project(Some(&partial))["L1"]["workers"], 1);

    // A legacy bridge can include a row already returned by /v1/stats.
    // Preserve the trusted row and do not count its slots a second time.
    let bridge = spawn_mock(
        "200 OK",
        r#"{"online_workers":2,"workers":[{"worker_id":"shared","participant_shared_drafts":true},{"worker_id":"draft","participant_shared_drafts":true,"max_concurrency":4,"active_jobs":1}]}"#,
    )
    .await;
    let trusted = spawn_mock(
        "200 OK",
        r#"{"online_workers":1,"workers":[{"worker_id":"shared","capability":"lean4:l2","status":"ONLINE"}]}"#,
    )
    .await;
    let mixed = ExternalVerifierPoolClient::new(
        Some(ExternalVerifierPoolConfig {
            url: bridge,
            token: None,
        }),
        Some((trusted, "trusted-submit-secret-0123456789abcdef".into())),
    )
    .unwrap()
    .fetch()
    .await
    .unwrap();
    let lanes = capacity::project(Some(&mixed));
    assert_eq!(mixed.online_workers, 2);
    assert_eq!(mixed.total_slots, 5);
    assert_eq!(lanes["L1"]["workers"], 1);
    assert_eq!(lanes["L1"]["free_slots"], 3);
    assert_eq!(lanes["L2"]["free_slots"], 1);
}

#[test]
fn project_verifier_pool_emits_online_and_total_workers() {
    use crate::auth::StaticTokenConfig;
    use crate::live::tiers::TierConfig;
    use crate::live::LiveService;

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
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(info),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );

    let empty = project_verifier_pool(&svc, None).unwrap();
    assert_eq!(empty.payload["online_workers"], 0);
    assert_eq!(empty.payload["total_workers"], 0);
    assert_eq!(empty.payload["workers"], json!([]));

    let snap = ExternalVerifierPoolSnapshot {
        online_workers: 3,
        total_workers: 2, // max(total_workers, online_workers) -> 3
        workers: vec![json!({"worker_id": "w1", "status": "ONLINE"})],
        queued_jobs: 4,
        ..Default::default()
    };
    let populated = project_verifier_pool(&svc, Some(&snap)).unwrap();
    assert_eq!(populated.payload["online_workers"], 3);
    assert_eq!(populated.payload["total_workers"], 3);
    assert_eq!(populated.payload["jobs"]["QUEUED"], 4);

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
    let pool = project_verifier_pool(&svc, Some(&shared)).unwrap();
    assert_eq!(pool.payload["queued_trusted_jobs"], 4);
    assert_eq!(pool.payload["queued_draft_jobs"], 0);
    assert_eq!(pool.payload["queued"]["count"], 4);
    assert_eq!(pool.payload["available_trusted_slots"], 2);
    assert_eq!(pool.payload["available_draft_slots"], 3);
    shared.queue_split = Some((2, 2));
    assert_ne!(
        pool.etag,
        project_verifier_pool(&svc, Some(&shared)).unwrap().etag
    );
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

    let larger_total = ExternalVerifierPoolSnapshot {
        online_workers: 2,
        total_workers: 5,
        ..Default::default()
    };
    let with_offline = project_verifier_pool(&svc, Some(&larger_total)).unwrap();
    assert_eq!(with_offline.payload["online_workers"], 2);
    assert_eq!(with_offline.payload["total_workers"], 5);
}

#[tokio::test]
async fn concurrent_pool_reads_share_a_sample_and_outage_drops_import_evidence() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let mut used = 0;
            while !buf[..used].ends_with(b"\r\n\r\n") {
                assert!(used < buf.len(), "oversized mock request");
                let n = socket.read(&mut buf[used..]).await.unwrap();
                assert!(n > 0, "incomplete mock request");
                used += n;
            }
            let (status, body) = match observed.fetch_add(1, Ordering::SeqCst) {
                1 => ("503 Unavailable", "{}"),
                _ => (
                    "200 OK",
                    r#"{"online_workers":1,"workers":[{"worker_id":"w","status":"ONLINE","ready":true,"mathlib":true}]}"#,
                ),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let client = ExternalVerifierPoolClient::new(None, [(url, "test".into())]).unwrap();
    // Both futures start before the mock can respond on the single-threaded runtime.
    let (a, b) = tokio::join!(client.fetch(), client.fetch());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(a.unwrap().online_workers, 1);
    assert_eq!(b.unwrap().online_workers, 1);
    assert!(client.fetch().await.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let has_imports = || {
        client
            .latest_import_snapshot
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|workers| !workers.is_empty())
    };
    assert!(has_imports());
    // Invalidate the successful generation without waiting for the wall-clock TTL.
    *client.cache.lock().await = Default::default();
    let (a, b) = tokio::join!(client.fetch(), client.fetch());
    assert!(a.is_none() && b.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!has_imports());
    assert_eq!(client.fetch().await.unwrap().online_workers, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(has_imports());
    server.abort();
}

#[test]
fn chronic_env_faults_worker_is_downgraded_and_telemetry_propagates() {
    use crate::auth::StaticTokenConfig;
    use crate::live::tiers::TierConfig;
    use crate::live::LiveService;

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
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(info),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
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
    let projected = project_verifier_pool(&svc, Some(&snap)).unwrap();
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
