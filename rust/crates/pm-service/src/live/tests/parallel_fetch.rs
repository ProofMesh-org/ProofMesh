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
