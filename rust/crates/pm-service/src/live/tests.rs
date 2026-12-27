use super::leaderboard::leaderboard_markdown;
use super::*;
use pm_domain::{ClusterLiveRaw, SchedulePolicyRecord};
use std::collections::BTreeSet;

fn member_row(member: &str, total: f64, share: f64) -> Value {
    json!({
        "member": member,
        "total_score": total,
        "share_pct": share,
        "verified_leaves": 3,
        "accepted_decompositions": 1,
        "assisted_handoffs": 2,
        "useful_replan_triggers": 0,
        "research_events": 4,
        "research_self_reported_tokens": 1000,
        "active_minutes": 12.5,
        "self_reported_tokens": 20000,
    })
}

#[test]
fn board_renders_the_retired_member_line() {
    let members = json!([member_row("Ada", 14.0, 87.5)]);
    let board = leaderboard_markdown(&members);
    assert!(board.starts_with("### ProofMesh leaderboard\n\n"));
    assert!(board.contains(
        "    Ada | 14.00 pts (87.5%) | 3 leaves, 1 decompositions, 2 handoffs, 0 replan triggers | 4 exploration events (1000 exploration tokens) | 12.50 active min [SERVER-MEASURED] | 20000 tokens [SELF-REPORTED]"
    ));
}

#[test]
fn markdown_matches_wide_json_counts() {
    let amount = (1u128 << 64) + 7;
    let mut member = member_row("Ada", 14., 100.);
    member["self_reported_tokens"] = json!(amount);
    member["research_self_reported_tokens"] = json!(amount - 1);
    let board = leaderboard_markdown(&json!([member]));
    assert!(board.contains(&format!("{amount} tokens [SELF-REPORTED]")));
    assert!(board.contains(&format!("{} exploration tokens", amount - 1)));
}

#[test]
fn empty_board_says_so() {
    assert_eq!(
        leaderboard_markdown(&json!([])),
        "### ProofMesh leaderboard\n\nNo contributions yet."
    );
    assert!(leaderboard_markdown(&Value::Null).contains("No contributions yet."));
}

#[test]
fn member_names_get_the_legacy_whitespace_treatment() {
    let members = json!([member_row("  Ada   Lovelace ", 1.0, 1.0)]);
    assert!(leaderboard_markdown(&members).contains("    Ada Lovelace |"));
}

struct StubClusterRepo;

#[async_trait::async_trait]
impl ClusterRepository for StubClusterRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        Ok(())
    }
    async fn maintenance(&self) -> Result<pm_domain::MaintenanceState, DataError> {
        Ok(pm_domain::MaintenanceState::default())
    }
    async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
        Ok(SchedulePolicyRecord::default())
    }
    async fn notice_feed(
        &self,
        _now: f64,
        _query: &pm_domain::NoticeFeedQuery,
    ) -> Result<Vec<pm_domain::SiteNoticeRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn cluster_live_snapshot(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        Ok(ClusterLiveRaw::default())
    }
    async fn live_projection_with_details(
        &self,
        _now: f64,
        _online_window_seconds: f64,
        _private: bool,
        _task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut raw = ClusterLiveRaw::default();
        raw.contributions.nodes.push(pm_domain::ContributionNode {
            node_id: "leaf".into(),
            contributor: Some("PrivateHandle".into()),
            difficulty: "hard".into(),
            status: "VERIFIED".into(),
            ..Default::default()
        });
        Ok(raw)
    }
    async fn dispatch_tasks(
        &self,
        _backend: &str,
    ) -> Result<Vec<pm_domain::DispatchTaskRow>, DataError> {
        Ok(Vec::new())
    }
    async fn dispatch_read_batch(
        &self,
        _task_ids: &[String],
        _now: f64,
        _include_failures: bool,
        _include_holes: bool,
    ) -> Result<pm_domain::DispatchReadBatch, DataError> {
        Ok(Default::default())
    }
    async fn broadcasts_overview(
        &self,
        _now: f64,
    ) -> Result<pm_domain::BroadcastOverviewRaw, DataError> {
        Ok(pm_domain::BroadcastOverviewRaw {
            schedule: SchedulePolicyRecord::default(),
            notices: Vec::new(),
            leases: Vec::new(),
        })
    }
}

#[tokio::test]
async fn live_service_surfaces_external_verifiers_with_privacy_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = r#"{"online_workers":1,"ready_workers":1,"busy_workers":0,"queued_jobs":2,"workers":[{"worker_id":"draft-abc123","display_name":"home-lean-01","member_id":"Crescent12138","ready":true,"busy":false,"jobs_completed":4,"last_seen":1700000110}]}"#;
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

    let info = RuntimeInfo {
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
    let cfg = StaticTokenConfig {
        public_dashboard: true,
        ..Default::default()
    };
    let svc = LiveService::new(
        StubClusterRepo,
        pm_data::MockSystemRepository::new(info),
        &cfg,
        TierConfig::default(),
    )
    .with_verifier_pool(ExternalVerifierPoolConfig {
        url: format!("http://{addr}"),
        token: Some("draft-pool-secret-0123456789abcdef".into()),
    });

    let anon = AuthContext::default();
    let admin = AuthContext {
        member_id: Some("Ops".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    };

    let online_only = svc
        .cluster_live_sections(
            &anon,
            1700000120.0,
            true,
            Some(1700000000.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();
    assert_eq!(online_only.payload["online"]["total_nodes"], 1);

    let public_snap = svc
        .cluster_live(&anon, 1700000120.0, true, Some(1700000000.0), 300.0)
        .await
        .unwrap();
    assert_eq!(public_snap.payload["online"]["total_nodes"], 1);
    assert_eq!(public_snap.payload["online"]["role_counts"]["verifier"], 1);
    assert_eq!(
        public_snap.payload["online"]["verifiers"]["online_workers"],
        1
    );
    assert_eq!(
        public_snap.payload["online"]["verifiers"]["jobs"]["QUEUED"],
        2
    );
    assert_eq!(public_snap.payload["leaderboards"]["verifiers"], json!([]));
    assert_eq!(public_snap.payload["leaderboards"]["members"], json!([]));
    let private = svc
        .cluster_live(&admin, 1700000120.0, false, None, 300.0)
        .await
        .unwrap();
    let rows = &private.payload["leaderboards"]["members"];
    assert_eq!(rows[0]["member"], "PrivateHandle");
    assert_ne!(public_snap.etag, private.etag);
    let public_json = public_snap.payload.to_string();
    assert!(!public_json.contains("draft-abc123"));
    assert!(!public_json.contains("home-lean-01"));
    assert!(!public_json.contains("Crescent12138"));

    let admin_live = svc
        .admin_live_summary(&admin, 1700000120.0, Some(1700000000.0), 300.0)
        .await
        .unwrap();
    let admin_workers = admin_live["workers"].as_array().unwrap();
    assert_eq!(admin_workers.len(), 1);
    assert_eq!(admin_workers[0]["worker_id"], "draft-abc123");
    assert_eq!(admin_workers[0]["display_name"], "home-lean-01");
    assert_eq!(admin_workers[0]["member_id"], "Crescent12138");
    assert!(admin_workers[0].get("hardware").is_none());

    let pool = svc.cluster_verifiers(&admin, 1700000120.0).await.unwrap();
    assert_eq!(pool.payload["jobs"]["QUEUED"], 2);
    let workers = pool.payload["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0]["worker_id"], "draft-abc123");
    assert_eq!(workers[0]["display_name"], "home-lean-01");
    assert_eq!(workers[0]["member_id"], "Crescent12138");
    assert_eq!(workers[0]["jobs_completed"], 4);

    let own = svc.member_verifiers("crescent12138").await;
    assert_eq!(own.len(), 1);
    assert_eq!(own[0]["worker_id"], "draft-abc123");
    assert_eq!(own[0]["display_name"], "home-lean-01");
    assert!(own[0].get("hardware").is_none());
    assert!(svc.member_verifiers("someone-else").await.is_empty());
}

#[tokio::test]
async fn cluster_live_fetches_repo_and_verifier_pool_in_parallel() {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Barrier;

    struct BarrierClusterRepo {
        barrier: Arc<Barrier>,
    }

    #[async_trait::async_trait]
    impl ClusterRepository for BarrierClusterRepo {
        async fn health_check(&self) -> Result<(), DataError> {
            Ok(())
        }
        async fn maintenance(&self) -> Result<pm_domain::MaintenanceState, DataError> {
            Ok(pm_domain::MaintenanceState::default())
        }
        async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
            Ok(SchedulePolicyRecord::default())
        }
        async fn notice_feed(
            &self,
            _now: f64,
            _query: &pm_domain::NoticeFeedQuery,
        ) -> Result<Vec<pm_domain::SiteNoticeRecord>, DataError> {
            Ok(Vec::new())
        }
        async fn cluster_live_snapshot(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            Ok(ClusterLiveRaw::default())
        }
        async fn online_projection(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            self.barrier.wait().await;
            Ok(ClusterLiveRaw::default())
        }
        async fn live_projection_with_details(
            &self,
            _now: f64,
            _online_window_seconds: f64,
            _private: bool,
            _task_details: bool,
        ) -> Result<ClusterLiveRaw, DataError> {
            self.barrier.wait().await;
            Ok(ClusterLiveRaw::default())
        }
        async fn dispatch_tasks(
            &self,
            _backend: &str,
        ) -> Result<Vec<pm_domain::DispatchTaskRow>, DataError> {
            Ok(Vec::new())
        }
        async fn dispatch_read_batch(
            &self,
            _task_ids: &[String],
            _now: f64,
            _include_failures: bool,
            _include_holes: bool,
        ) -> Result<pm_domain::DispatchReadBatch, DataError> {
            Ok(Default::default())
        }
        async fn broadcasts_overview(
            &self,
            _now: f64,
        ) -> Result<pm_domain::BroadcastOverviewRaw, DataError> {
            Ok(pm_domain::BroadcastOverviewRaw::default())
        }
    }

    // Both the PG live projection and the external verifier pool HTTP fetch
    // must reach this 2-party barrier concurrently; sequential execution would
    // deadlock and fail the timeout.
    let barrier = Arc::new(Barrier::new(2));
    let server_barrier = Arc::clone(&barrier);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body =
        r#"{"online_workers":1,"ready_workers":1,"busy_workers":0,"queued_jobs":0,"workers":[]}"#;
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            server_barrier.wait().await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let info = RuntimeInfo {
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
    let cfg = StaticTokenConfig {
        public_dashboard: true,
        ..Default::default()
    };
    let svc = LiveService::new(
        BarrierClusterRepo { barrier },
        pm_data::MockSystemRepository::new(info),
        &cfg,
        TierConfig::default(),
    )
    .with_verifier_pool(ExternalVerifierPoolConfig {
        url: format!("http://{addr}"),
        token: None,
    });

    let snap = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        svc.cluster_live(&AuthContext::default(), 1700000120.0, true, None, 300.0),
    )
    .await
    .expect("repo and verifier pool must run concurrently")
    .expect("cluster_live succeeds");
    assert_eq!(snap.payload["online"]["verifiers"]["online_workers"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heavy_contribution_projection_does_not_starve_tokio_workers() {
    use pm_domain::{ContributionNode, ContributionSession};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct HeavyLiveRepo {
        queue: std::sync::Mutex<std::collections::VecDeque<ClusterLiveRaw>>,
    }

    #[async_trait::async_trait]
    impl ClusterRepository for HeavyLiveRepo {
        async fn health_check(&self) -> Result<(), DataError> {
            Ok(())
        }
        async fn maintenance(&self) -> Result<pm_domain::MaintenanceState, DataError> {
            Ok(pm_domain::MaintenanceState::default())
        }
        async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
            Ok(SchedulePolicyRecord::default())
        }
        async fn notice_feed(
            &self,
            _now: f64,
            _query: &pm_domain::NoticeFeedQuery,
        ) -> Result<Vec<pm_domain::SiteNoticeRecord>, DataError> {
            Ok(Vec::new())
        }
        async fn cluster_live_snapshot(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            Ok(self.queue.lock().unwrap().pop_front().unwrap())
        }
        async fn live_projection_with_details(
            &self,
            _now: f64,
            _online_window_seconds: f64,
            _private: bool,
            _task_details: bool,
        ) -> Result<ClusterLiveRaw, DataError> {
            Ok(self.queue.lock().unwrap().pop_front().unwrap())
        }
        async fn dispatch_tasks(
            &self,
            _backend: &str,
        ) -> Result<Vec<pm_domain::DispatchTaskRow>, DataError> {
            Ok(Vec::new())
        }
        async fn dispatch_read_batch(
            &self,
            _task_ids: &[String],
            _now: f64,
            _include_failures: bool,
            _include_holes: bool,
        ) -> Result<pm_domain::DispatchReadBatch, DataError> {
            Ok(Default::default())
        }
        async fn broadcasts_overview(
            &self,
            _now: f64,
        ) -> Result<pm_domain::BroadcastOverviewRaw, DataError> {
            Ok(Default::default())
        }
    }

    // Build a deliberately heavy raw contribution payload (60k raw sessions +
    // 400 decomposed/verified nodes with Lean statements) so projection,
    // proof_impact regex tokenization, redaction, and ETag hashing burn
    // substantial synchronous CPU across 6 concurrent calls on a 2-worker runtime.
    let mut raw = ClusterLiveRaw::default();
    for i in 0..400 {
        let is_parent = i % 4 == 0;
        raw.contributions.nodes.push(ContributionNode {
            node_id: format!("n-{i}"),
            parent_node_id: (!is_parent).then(|| format!("n-{}", (i / 4) * 4)),
            version: 2,
            status: if is_parent { "DECOMPOSED" } else { "VERIFIED" }.into(),
            difficulty: "hard".into(),
            contributor: Some(format!("member-{}:1", i % 15)),
            model_id: format!("model-{}", i % 6),
            harness: Some("codex".into()),
            statement: format!("theorem lemma_{i} (x : Nat) : x + {i} = {i} + x := by omega"),
            proof_lines: Some(12),
            ..Default::default()
        });
    }
    for i in 0..60_000 {
        raw.contributions.sessions.push(ContributionSession {
            task_id: "t-heavy".into(),
            node_id: format!("n-{}", i % 400),
            node_version: 2,
            member_key: format!("member-{}", i % 15),
            model_id: format!("model-{}", i % 6),
            harness: "codex".into(),
            active_seconds: 15.0,
            verify_calls: 1,
            compile_ms: 250,
            saved_checkpoint: i % 20 == 0,
            reported_input_tokens: 1000,
            reported_output_tokens: 500,
            reported_total_tokens: 1500,
            outcome: if i % 10 == 0 { "VERIFIED" } else { "EXPIRED" }.into(),
        });
    }

    let info = RuntimeInfo {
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
    let queue: std::collections::VecDeque<_> = (0..6).map(|_| raw.clone()).collect();
    let svc = Arc::new(LiveService::new(
        HeavyLiveRepo {
            queue: std::sync::Mutex::new(queue),
        },
        pm_data::MockSystemRepository::new(info),
        &StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        TierConfig::default(),
    ));
    let admin = AuthContext {
        member_id: Some("Ops".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    };

    // Fast async probe simulating `/api/health` / heartbeats while 6 heavy
    // projections saturate the blocking pool on a 2-worker Tokio runtime.
    let done = Arc::new(AtomicBool::new(false));
    let probe_done = Arc::clone(&done);
    let probe = tokio::spawn(async move {
        let mut ticks = 0usize;
        let mut max_oversleep = Duration::ZERO;
        while !probe_done.load(Ordering::Relaxed) {
            let start = Instant::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            let oversleep = start.elapsed().saturating_sub(Duration::from_millis(5));
            max_oversleep = max_oversleep.max(oversleep);
            ticks += 1;
        }
        (ticks, max_oversleep)
    });

    let mut handles = Vec::new();
    for i in 0..6 {
        let svc = Arc::clone(&svc);
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            match i % 3 {
                0 => {
                    let snap = svc
                        .cluster_live(&admin, 1_700_000_500.0, false, Some(1_700_000_000.0), 300.0)
                        .await
                        .unwrap();
                    assert_eq!(snap.payload["outcomes"]["verified_leaves"], 300);
                }
                1 => {
                    let board = svc.leaderboard(1_700_000_500.0, 300.0).await.unwrap();
                    assert_eq!(board["members"].as_array().unwrap().len(), 15);
                }
                _ => {
                    let summary = svc
                        .admin_live_summary(&admin, 1_700_000_500.0, Some(1_700_000_000.0), 300.0)
                        .await
                        .unwrap();
                    assert_eq!(summary["outcomes"]["verified_leaves"], 300);
                }
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    done.store(true, Ordering::Relaxed);
    let (ticks, max_oversleep) = probe.await.unwrap();
    eprintln!("async probe during 6 concurrent 60k-session projections: ticks={ticks}, max_oversleep={max_oversleep:?}");
    assert!(
        ticks >= 3,
        "async worker probe should keep ticking during heavy projections (ticks={ticks})"
    );
    assert!(
        max_oversleep < Duration::from_millis(150),
        "Tokio async workers stalled during heavy projection: max_oversleep={max_oversleep:?}"
    );
}
