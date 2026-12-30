use super::*;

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
    // Two overlapping `/v1/stats` sources disagree on the queue split (9,0) vs
    // (1,2): never pair one source's max(queued) with summed splits. Omit the
    // split and conservatively merge queue totals via max (not sum 12).
    assert_eq!(combined.queue_split, None);
    assert_eq!(combined.queued_jobs, 9);
    assert_eq!(capacity::available_by_queue(&combined), None);
    let svc = super::test_live_service();
    let combined_payload = project_verifier_pool(&svc, Some(&combined), true, 2, 1_700_000_000.0)
        .unwrap()
        .payload;
    assert!(combined_payload.get("queued_trusted_jobs").is_none());
    assert!(combined_payload.get("queued_draft_jobs").is_none());
    assert!(combined_payload.get("available_trusted_slots").is_none());
    assert!(combined_payload.get("available_draft_slots").is_none());
    assert_eq!(combined_payload["jobs"]["QUEUED"], 9);
    assert_eq!(combined_payload["queued"]["count"], 9);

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
        // Unproven multi-source `/v1/stats` components without distinct pool_id
        // never sum pool-level queues blindly (max(9, 2) = 9, never 11).
        assert_eq!(mixed.queued_jobs, 9);
        assert!(mixed.queue_split_unsafe);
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
    let summary = live_verifiers_summary(
        "remote",
        "lean",
        false,
        Some(&busy_snap),
        true,
        1,
        1_700_000_010.0,
    );
    assert_eq!(summary["busy_slots"], 2);
    assert_eq!(summary["jobs"]["CLAIMED"], 2);
    assert_eq!(summary["jobs"]["QUEUED"], 1);
    assert_eq!(summary["jobs"]["DONE"], 9);
    assert_eq!(summary["jobs"]["FAILED"], 1);
    assert_eq!(capacity::lanes_only(Some(&partial))["L1"]["workers"], 1);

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
    let lanes = capacity::lanes_only(Some(&mixed));
    assert_eq!(mixed.online_workers, 2);
    assert_eq!(mixed.total_slots, 5);
    assert_eq!(lanes["L1"]["workers"], 1);
    assert_eq!(lanes["L1"]["free_slots"], 3);
    assert_eq!(lanes["L2"]["free_slots"], 1);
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

#[tokio::test]
async fn queue_split_option_invariants_across_pool_components() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_json(body: Value) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    // Explicit 0 classification differs from missing classification.
    let zero_split = spawn_json(json!({
        "online_workers": 1, "total_workers": 1,
        "queued_trusted_jobs": 0, "queued_draft_jobs": 0, "queued_jobs": 0,
        "workers": [{"worker_id": "z", "trusted": true, "ready": true, "status": "ONLINE"}],
    }))
    .await;
    let snap = ExternalVerifierPoolClient::new(None, [(zero_split, "t".into())])
        .unwrap()
        .fetch()
        .await
        .unwrap();
    assert_eq!(snap.queue_split, Some((0, 0)));
    assert_eq!(snap.queued_jobs, 0);

    let draft_only = spawn_json(json!({
        "queued_draft_jobs": 5, "workers": []
    }))
    .await;
    let snap_d = ExternalVerifierPoolClient::new(None, [(draft_only, "t".into())])
        .unwrap()
        .fetch()
        .await
        .unwrap();
    // Missing `queued_trusted_jobs` -> omit split, never fabricate (0, 5).
    assert_eq!(snap_d.queue_split, None);
    assert!(!snap_d.queue_split_unsafe);

    // Two proven-independent pools (distinct explicit non-empty pool_id) sum
    // component queue splits AND `queued_jobs` so t+d == jobs.QUEUED == queued.count.
    let body_a = json!({
        "pool_id": "pool-q-a", "online_workers": 1, "total_workers": 1, "total_slots": 4,
        "busy_slots": 0, "queued_trusted_jobs": 2, "queued_draft_jobs": 1, "queued_jobs": 3,
        "jobs": {"QUEUED": 3},
        "workers": [{
            "worker_id": "qa", "trusted": true, "ready": true, "status": "ONLINE",
            "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 0,
            "available_slots": 4, "available_trusted_slots": 4, "available_draft_slots": 4,
        }],
    });
    let body_b = json!({
        "pool_id": "pool-q-b", "online_workers": 1, "total_workers": 1, "total_slots": 4,
        "busy_slots": 0, "queued_trusted_jobs": 1, "queued_draft_jobs": 4, "queued_jobs": 5,
        "queued": {"count": 5},
        "workers": [{
            "worker_id": "qb", "trusted": false, "ready": true, "status": "ONLINE",
            "effective_kinds": ["L1_MATHLIB"], "max_concurrency": 4, "active_jobs": 0,
            "available_slots": 4, "available_trusted_slots": 0, "available_draft_slots": 4,
        }],
    });
    for order in [(&body_a, &body_b), (&body_b, &body_a)] {
        let ua = spawn_json(order.0.clone()).await;
        let ub = spawn_json(order.1.clone()).await;
        let client =
            ExternalVerifierPoolClient::new(None, [(ua, "a".into()), (ub, "b".into())]).unwrap();
        let merged = client.fetch().await.unwrap();
        assert_eq!(merged.queue_split, Some((3, 5)));
        assert_eq!(merged.queued_jobs, 8);
        assert_eq!(merged.sources_unavailable, 0);
        assert_eq!(capacity::available_by_queue(&merged), Some((4, 8)));
        let svc = super::test_live_service();
        let v = project_verifier_pool(&svc, Some(&merged), true, 2, 1_700_000_000.0)
            .unwrap()
            .payload;
        assert_eq!(v["queued_trusted_jobs"], 3);
        assert_eq!(v["queued_draft_jobs"], 5);
        assert_eq!(v["jobs"]["QUEUED"], 8);
        assert_eq!(v["queued"]["count"], 8);
        assert_eq!(v["available_trusted_slots"], 4);
        assert_eq!(v["available_draft_slots"], 8);

        // Partial source outage / unavailable inventory suppresses `available_by_queue`.
        let mut degraded = merged.clone();
        degraded.sources_unavailable = 1;
        assert_eq!(capacity::available_by_queue(&degraded), None);
    }
}
