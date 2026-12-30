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
