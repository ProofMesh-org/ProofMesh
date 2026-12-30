use super::*;
use crate::auth::StaticTokenConfig;
use pm_data::{ClusterRepository, DataError};
use pm_domain::{
    BroadcastOverviewRaw, ClusterLiveRaw, DispatchReadBatch, DispatchTaskRow, MaintenanceState,
    NoticeFeedQuery, RuntimeEndpoints, RuntimeInfo, SchedulePolicyRecord, SiteNoticeRecord,
};
use serde_json::json;

#[test]
fn mcp_points_only_leaderboard_redacts_host_secrets() {
    let context = LeaderboardContext {
        scores: Default::default(),
        tier_resolver: Arc::new(ModelTierResolver::new(TierConfig::default())),
        secrets: Arc::from(vec!["host-secret".to_owned()]),
        presence: Arc::new(crate::presence::PresenceTracker::default()),
        online_window_seconds: 300.0,
    };
    let mut payload = json!({
        "scoring_source": "proofmesh-points",
        "leaderboard_markdown": "host-secret",
        "members": [{"member": "host-secret"}]
    });
    context.redact_value(&mut payload);
    assert_eq!(payload["leaderboard_markdown"], "[redacted]");
    assert_eq!(payload["members"][0]["member"], "[redacted]");
}

#[test]
fn scores_reuse_exact_compact_inputs_and_reject_same_version_edits() {
    let cache = ScoreCache::default();
    let tiers = ModelTierResolver::default().snapshot();
    let mut input = ContributionInputs {
        nodes: vec![ContributionNode {
            node_id: "n".into(),
            contributor: Some("Ada".into()),
            status: "VERIFIED".into(),
            difficulty: "normal".into(),
            proof_lines: Some(1),
            ..Default::default()
        }],
        session_rollup: Some(Arc::new(SessionRollup::default())),
        ..Default::default()
    };
    let online = Default::default();
    let read = |inputs: &ContributionInputs| {
        let expected = aggregate(inputs, &online, &tiers.config, Boards::Full).unwrap();
        let board = cache.boards(inputs.clone(), tiers.clone()).unwrap();
        assert_eq!(board, expected.leaderboards);
        cache.0.lock().unwrap().clone().unwrap()
    };
    let first = read(&input);
    assert!(Arc::ptr_eq(&first, &read(&input)));
    input.nodes[0].proof_lines = Some(2);
    let corrected = read(&input);
    assert!(!Arc::ptr_eq(&first, &corrected));
    input.session_rollup = Some(Arc::new(SessionRollup::default()));
    assert!(!Arc::ptr_eq(&corrected, &read(&input)));
}

struct SecretLeaderboardRepo {
    secret: String,
}

#[async_trait::async_trait]
impl ClusterRepository for SecretLeaderboardRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        Ok(())
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        Ok(MaintenanceState::default())
    }
    async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
        Ok(SchedulePolicyRecord::default())
    }
    async fn notice_feed(
        &self,
        _now: f64,
        _query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn cluster_live_snapshot(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut raw = ClusterLiveRaw::default();
        raw.contributions.nodes.push(ContributionNode {
            node_id: "leaf-1".into(),
            contributor: Some("Ada".into()),
            model_id: format!("model-{}", self.secret),
            harness: Some(format!("harness-pmt_{}", "a".repeat(43))),
            difficulty: "hard".into(),
            status: "VERIFIED".into(),
            ..Default::default()
        });
        Ok(raw)
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        _private: bool,
        _task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.cluster_live_snapshot(now, online_window_seconds).await
    }
    async fn dispatch_tasks(&self, _backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        Ok(Vec::new())
    }
    async fn dispatch_read_batch(
        &self,
        _task_ids: &[String],
        _now: f64,
        _include_failures: bool,
        _include_holes: bool,
    ) -> Result<DispatchReadBatch, DataError> {
        Ok(DispatchReadBatch::default())
    }
    async fn broadcasts_overview(&self, _now: f64) -> Result<BroadcastOverviewRaw, DataError> {
        Ok(BroadcastOverviewRaw {
            schedule: SchedulePolicyRecord::default(),
            notices: Vec::new(),
            leases: Vec::new(),
        })
    }
}

#[tokio::test]
async fn leaderboard_context_redacts_secrets_and_matches_live_service() {
    let secret = "static-secret-xyz-0123456789";
    let repo = SecretLeaderboardRepo {
        secret: secret.into(),
    };
    let tracker = Arc::new(crate::presence::PresenceTracker::default());
    tracker.record(
        "Ada",
        &crate::presence::PresenceActivity {
            action: "ping",
            is_prover: true,
            ..Default::default()
        },
        1000.0,
    );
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
        endpoints: RuntimeEndpoints::default(),
    };
    let cfg = StaticTokenConfig {
        host_token: Some(secret.into()),
        ..Default::default()
    };
    let svc = LiveService::new(
        SecretLeaderboardRepo {
            secret: secret.into(),
        },
        pm_data::MockSystemRepository::new(info),
        &cfg,
        TierConfig::default(),
    )
    .with_presence_tracker(tracker);

    let via_http = svc.leaderboard(1005.0, 300.0).await.unwrap();
    let via_ctx = leaderboard_with_context(&repo, &svc.leaderboard_context(300.0), 1005.0)
        .await
        .unwrap();
    assert_eq!(via_http, via_ctx);
    let rendered = via_ctx.to_string();
    assert!(!rendered.contains(secret));
    assert!(!rendered.contains("pmt_"));
    assert!(rendered.contains("[redacted]"));
    assert_eq!(via_ctx["members"][0]["online"], json!(true));
}
