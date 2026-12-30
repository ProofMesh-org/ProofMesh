//! Unit & integration tests for Issue #890-2 authenticated `/api/cluster/live`
//! zero-staleness in-flight singleflight coalescing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pm_data::{
    AuthRepository, ClusterRepository, DataError, MockSystemRepository, TaskCreditRow,
    TaskRepository,
};
use pm_domain::{
    ActiveLeaseRecord, BroadcastOverviewRaw, ClusterLiveRaw, DispatchReadBatch, DispatchTaskRow,
    DomainError, GitHubMemberRecord, GitHubSessionRecord, MaintenanceState, MemberTokenRecord,
    NodeDetailRecord, NodeSummaryRecord, NoticeFeedQuery, ProverInstanceRecord, RuntimeEndpoints,
    RuntimeInfo, SchedulePolicyRecord, SiteNoticeRecord, TaskFailureClassRecord, TaskListFilter,
    TaskNote, TaskRecord, TaskSummaryRecord, HOST_VERSION, SERVICE_NAME,
};
use pm_router::{LiveResponse, ReadService};
use pm_service::auth::{AuthContext, StaticTokenConfig};
use pm_service::live::tiers::TierConfig;
use pm_service::live::{LiveSections, LiveSnapshot, TierSnapshot};
use pm_service::presence::{PresenceActivity, PresenceTracker};
use pm_service::ServiceRegistry;
use serde_json::Value;
use tokio::sync::{Barrier, Notify};

use crate::config::HealthExtras;
use crate::wiring::{
    InFlightLiveCoalescer, LiveCoalesceKey, MemberOverrideIndex, PrivateScope, RegistryService,
    SnapshotCache,
};

const NOW: f64 = 1_700_000_500.0;
const HOST_STARTED: Option<f64> = Some(1_700_000_000.0);
const WINDOW_SECS: f64 = 300.0;
const FULL_DASHBOARD: LiveSections = LiveSections::Dashboard {
    tasks_summary: true,
    leaderboards: true,
};

#[derive(Clone)]
struct ControlledLiveRepo {
    presence: Arc<PresenceTracker>,
    calls: Arc<AtomicUsize>,
    gate: Arc<Mutex<Option<Arc<Notify>>>>,
    raw: Arc<Mutex<ClusterLiveRaw>>,
}

impl ControlledLiveRepo {
    fn new(raw: ClusterLiveRaw) -> Self {
        Self {
            presence: Arc::default(),
            calls: Arc::new(AtomicUsize::new(0)),
            gate: Arc::new(Mutex::new(None)),
            raw: Arc::new(Mutex::new(raw)),
        }
    }

    fn pause_next_loads(&self) -> Arc<Notify> {
        let release = Arc::new(Notify::new());
        *self.gate.lock().unwrap() = Some(release.clone());
        release
    }

    fn clear_gate(&self) {
        *self.gate.lock().unwrap() = None;
    }

    fn set_raw(&self, raw: ClusterLiveRaw) {
        *self.raw.lock().unwrap() = raw;
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    async fn wait_for_calls(&self, expected: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while self.call_count() < expected && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn unused<T>() -> Result<T, DataError> {
    Err(DataError::Unavailable("unused in test".into()))
}

#[async_trait]
impl AuthRepository for ControlledLiveRepo {
    async fn member_token(&self, _: &str, _: f64) -> Result<Option<MemberTokenRecord>, DataError> {
        Ok(None)
    }
    async fn github_member(&self, _: &str) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }
    async fn github_session(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        Ok(None)
    }
    async fn prover_instance(&self, _: &str) -> Result<Option<ProverInstanceRecord>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl TaskRepository for ControlledLiveRepo {
    async fn task_summaries(
        &self,
        _: f64,
        _: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError> {
        unused()
    }
    async fn get_task(&self, _: &str) -> Result<Option<TaskRecord>, DataError> {
        unused()
    }
    async fn task_failure_history(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError> {
        unused()
    }
    async fn task_catalogue(
        &self,
        _: f64,
        filter: &TaskListFilter,
    ) -> Result<
        (
            Vec<TaskSummaryRecord>,
            BTreeMap<String, Vec<NodeSummaryRecord>>,
            BTreeMap<String, Vec<TaskFailureClassRecord>>,
        ),
        DataError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(release) = gate {
            release.notified().await;
        }
        let task_id = match filter.managed_member.as_deref() {
            Some(member) => format!("managed-{member}"),
            None => "shared-task".to_string(),
        };
        Ok((
            vec![TaskSummaryRecord {
                task_id,
                module_name: "Demo".into(),
                status: "ACTIVE".into(),
                backend: "lean".into(),
                owner_planner: filter.managed_member.clone(),
                dispatch_enabled: true,
                ..Default::default()
            }],
            BTreeMap::new(),
            BTreeMap::new(),
        ))
    }
    async fn list_task_nodes(&self, _: &str, _: f64) -> Result<Vec<NodeSummaryRecord>, DataError> {
        unused()
    }
    async fn node_detail(&self, _: &str, _: &str) -> Result<Option<NodeDetailRecord>, DataError> {
        unused()
    }
    async fn list_task_notes(
        &self,
        _: &str,
        _: i64,
        _: Option<i64>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(Vec<TaskNote>, i64), DataError> {
        unused()
    }
    async fn note_node_task(&self, _: &str) -> Result<Option<String>, DataError> {
        unused()
    }
    async fn task_credit_rows(&self, _: &str) -> Result<Vec<TaskCreditRow>, DataError> {
        unused()
    }
}

#[async_trait]
impl ClusterRepository for ControlledLiveRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        Ok(())
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        Ok(MaintenanceState::default())
    }
    async fn schedule_policy(&self, _: f64) -> Result<SchedulePolicyRecord, DataError> {
        Ok(SchedulePolicyRecord::default())
    }
    async fn notice_feed(
        &self,
        _: f64,
        _: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        window: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, window, true, true)
            .await
    }
    // Stable revision until the explicit invalidation exercised by the cache test.
    async fn leaderboard_revision(
        &self,
        _: f64,
        _: f64,
    ) -> Result<Option<(String, ClusterLiveRaw)>, DataError> {
        Ok(Some(("fixture".into(), ClusterLiveRaw::default())))
    }
    async fn live_projection_with_details(
        &self,
        _: f64,
        _: f64,
        _: bool,
        _: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(release) = gate {
            release.notified().await;
        }
        Ok(self.raw.lock().unwrap().clone())
    }
    async fn dispatch_tasks(&self, _: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(release) = gate {
            release.notified().await;
        }
        Ok(vec![DispatchTaskRow {
            task_id: "t-dispatch".into(),
            module_name: "Demo".into(),
            owner_planner: Some("Ops".into()),
            priority: 10,
            tags: Vec::new(),
        }])
    }
    async fn dispatch_read_batch(
        &self,
        _: &[String],
        _: f64,
        _: bool,
        _: bool,
    ) -> Result<DispatchReadBatch, DataError> {
        Ok(DispatchReadBatch::default())
    }
    async fn broadcasts_overview(&self, _: f64) -> Result<BroadcastOverviewRaw, DataError> {
        unused()
    }
}

type TestService = RegistryService<ControlledLiveRepo, MockSystemRepository>;

struct TestHarness {
    service: Arc<TestService>,
    registry: Arc<ServiceRegistry<ControlledLiveRepo, MockSystemRepository>>,
    override_index: Arc<MemberOverrideIndex>,
}

async fn fetch_live(
    svc: &TestService,
    auth: &AuthContext,
    public: bool,
    sections: LiveSections,
) -> Result<LiveResponse, DomainError> {
    svc.cluster_live(auth, NOW, public, HOST_STARTED, WINDOW_SECS, sections)
        .await
}

fn spawn_live(
    svc: &Arc<TestService>,
    auth: AuthContext,
    public: bool,
    sections: LiveSections,
) -> tokio::task::JoinHandle<Result<LiveResponse, DomainError>> {
    let svc = svc.clone();
    tokio::spawn(async move { fetch_live(&svc, &auth, public, sections).await })
}

fn lease_raw(members: &[(&str, &str)]) -> ClusterLiveRaw {
    let active_leases = members
        .iter()
        .enumerate()
        .map(|(i, (member, model_id))| ActiveLeaseRecord {
            node_id: format!("n-{i}"),
            task_id: "t-1".into(),
            claimed_by: Some(format!("{member}:slot1")),
            model_id: (*model_id).into(),
            model_family: Some("lab".into()),
            harness: Some("cli".into()),
            lease_expires_at: NOW + 600.0,
            lease_epoch: 1,
            member_key: Some((*member).into()),
            last_seen_at: Some(NOW - 5.0),
            last_action: "claim_node".into(),
        })
        .collect();
    ClusterLiveRaw {
        active_leases,
        ..Default::default()
    }
}

fn member_auth(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.to_string()),
        roles: [role.to_string()].into_iter().collect(),
        primary_role: Some(role.to_string()),
        trusted_verifier: false,
        instance_enabled: None,
        agent_id: None,
        via_pat: false,
    }
}

fn host_token_auth() -> AuthContext {
    AuthContext {
        member_id: None,
        roles: ["planner".to_string()].into_iter().collect(),
        primary_role: Some("planner".to_string()),
        trusted_verifier: true,
        instance_enabled: None,
        agent_id: None,
        via_pat: false,
    }
}

fn prover_tier(response: &LiveResponse, member: &str) -> String {
    let bytes = response.json_bytes().expect("json bytes");
    let body: Value = serde_json::from_slice(&bytes).expect("valid json");
    body["online"]["provers"]["members"]
        .as_array()
        .expect("provers members array")
        .iter()
        .find(|row| row["member"].as_str() == Some(member))
        .unwrap_or_else(|| panic!("missing prover row for {member}: {body}"))["model_tier"]
        .as_str()
        .expect("model_tier string")
        .to_string()
}

fn build_service(
    repo: ControlledLiveRepo,
    tiers: TierConfig,
    public_dashboard: bool,
    record_overrides: bool,
) -> TestHarness {
    let info = RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard,
        auth_required: true,
        github_login: false,
        endpoints: RuntimeEndpoints::default(),
    };
    let override_keys: BTreeSet<String> = tiers.member_tier_overrides.keys().cloned().collect();
    let presence = repo.presence.clone();
    let registry = Arc::new(
        ServiceRegistry::new(
            repo,
            MockSystemRepository::new(info),
            StaticTokenConfig {
                public_dashboard,
                ..Default::default()
            },
            tiers,
        )
        .with_presence_tracker(presence),
    );
    let override_index = Arc::new(MemberOverrideIndex::default());
    if record_overrides {
        override_index.record(registry.live.tier_snapshot().digest.clone(), override_keys);
    }
    let service = Arc::new(
        RegistryService::new(
            registry.clone(),
            Duration::from_secs(60),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        )
        .with_member_overrides(override_index.clone()),
    );
    TestHarness {
        service,
        registry,
        override_index,
    }
}

// Keep tests in tests::live_singleflight so their libtest names stay unchanged.
include!("requests.rs");
include!("cancellation.rs");
include!("member_overrides.rs");
include!("snapshot_cache.rs");
include!("leaderboard.rs");
include!("tasks_dispatch.rs");
include!("admin_cache.rs");
