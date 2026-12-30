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

#[tokio::test]
async fn concurrent_shared_member_requests_coalesce_into_single_load() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);

    let handles: Vec<_> = (0..10)
        .map(|i| {
            let name = if i % 2 == 0 { "Alice" } else { "Bob" };
            spawn_live(&service, member_auth(name, "prover"), false, FULL_DASHBOARD)
        })
        .collect();

    repo.wait_for_calls(1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(repo.call_count(), 1, "all 10 callers must share 1 load");
    assert_eq!(service.live_in_flight_len(), 1);

    release.notify_waiters();
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.expect("join").expect("live response"));
    }

    assert_eq!(repo.call_count(), 1);
    assert_eq!(service.live_in_flight_len(), 0);
    let expected_bytes = results[0].json_bytes().expect("bytes");
    for resp in &results[1..] {
        assert_eq!(resp.etag, results[0].etag);
        assert_eq!(resp.json_bytes().expect("bytes"), expected_bytes);
    }
}

#[tokio::test]
async fn sequential_authenticated_requests_always_load_fresh_zero_staleness() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);
    let alice = member_auth("Alice", "prover");

    let first = fetch_live(&service, &alice, false, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 1);
    assert_eq!(service.live_in_flight_len(), 0);

    // Mutate underlying data; immediate sequential private call sees fresh data.
    repo.set_raw(lease_raw(&[("Alice", "lab-model"), ("Bob", "lab-model")]));
    let second = fetch_live(&service, &alice, false, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 2);
    assert_ne!(first.etag, second.etag);

    // Authenticated public=true also stays zero-staleness (bypasses 60s public TTL cache).
    let pub_first = fetch_live(&service, &alice, true, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 3);
    repo.set_raw(lease_raw(&[("Alice", "lab-model")]));
    let pub_second = fetch_live(&service, &alice, true, FULL_DASHBOARD)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 4);
    assert_ne!(pub_first.etag, pub_second.etag);
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn privacy_isolation_partitions_admin_personal_override_shared_public_and_sections() {
    let repo = ControlledLiveRepo::new(lease_raw(&[
        ("Carol", "lab-secret"),
        ("Alice", "lab-secret"),
    ]));
    let release = repo.pause_next_loads();
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-*".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, true);

    // Named admin + host token share Admin; Alice + Bob share SharedMember;
    // Carol gets PersonalMember("Carol"); Vera gets Public; Alice(Online) gets
    // a separate section flight. Total: 5 distinct in-flight loads for 7 callers.
    let h_admin = spawn_live(&service, member_auth("Ops", "admin"), false, FULL_DASHBOARD);
    let h_host = spawn_live(&service, host_token_auth(), false, FULL_DASHBOARD);
    let h_carol = spawn_live(
        &service,
        member_auth("Carol", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_alice = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_bob = spawn_live(
        &service,
        member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h_vera = spawn_live(
        &service,
        member_auth("Vera", "verifier"),
        false,
        FULL_DASHBOARD,
    );
    let h_online = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        LiveSections::Online,
    );

    repo.wait_for_calls(5).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        repo.call_count(),
        5,
        "expected 5 distinct flights: Admin(Ops+Host), Personal(Carol), Shared(Alice+Bob), Public(Vera), Online(Alice)"
    );
    assert_eq!(service.live_in_flight_len(), 5);

    release.notify_waiters();
    let r_admin = h_admin.await.unwrap().unwrap();
    let r_host = h_host.await.unwrap().unwrap();
    let r_carol = h_carol.await.unwrap().unwrap();
    let r_alice = h_alice.await.unwrap().unwrap();
    let r_bob = h_bob.await.unwrap().unwrap();
    let r_vera = h_vera.await.unwrap().unwrap();
    let r_online = h_online.await.unwrap().unwrap();

    // Admin, Host, and Carol see Carol's personal S-tier override; Alice, Bob, Vera MUST NOT.
    assert_eq!(prover_tier(&r_admin, "Carol"), "S");
    assert_eq!(prover_tier(&r_host, "Carol"), "S");
    assert_eq!(prover_tier(&r_carol, "Carol"), "S");
    assert_eq!(prover_tier(&r_alice, "Carol"), "U");
    assert_eq!(prover_tier(&r_bob, "Carol"), "U");
    assert_eq!(prover_tier(&r_vera, "Carol"), "U");
    assert_eq!(prover_tier(&r_online, "Carol"), "U");
    assert_eq!(r_admin.json_bytes().unwrap(), r_host.json_bytes().unwrap());
    assert_eq!(r_alice.json_bytes().unwrap(), r_bob.json_bytes().unwrap());
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn concurrent_tier_reload_never_serves_pre_reload_inflight_snapshot() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-new")]));
    let release_v1 = repo.pause_next_loads();
    let TestHarness {
        service,
        registry,
        override_index,
    } = build_service(repo.clone(), TierConfig::default(), true, true);

    let h_v1 = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;
    assert_eq!(service.live_in_flight_len(), 1);

    // Publish a new tier generation while v1 is still paused in-flight.
    repo.clear_gate();
    let next_snapshot = TierSnapshot::prepare(TierConfig {
        tier_overrides: vec![("lab-new".into(), "A".into())],
        member_tier_overrides: BTreeMap::new(),
    });
    override_index.record(next_snapshot.digest.clone(), BTreeSet::new());
    registry.tier_resolver.publish(next_snapshot);

    let alice_v2 = member_auth("Alice", "prover");
    let r_v2 = tokio::time::timeout(
        Duration::from_secs(1),
        fetch_live(&service, &alice_v2, false, FULL_DASHBOARD),
    )
    .await
    .expect("post-reload caller must not wait on pre-reload flight")
    .expect("v2 response");
    assert_eq!(prover_tier(&r_v2, "Alice"), "A");
    assert_eq!(repo.call_count(), 2);

    release_v1.notify_waiters();
    h_v1.await.unwrap().expect("v1 completes");
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn unauthorized_and_forbidden_requests_fail_immediately_without_waiting() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), false, true);

    let h_legit = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;

    let anon = AuthContext::default();
    let mut instance_auth = member_auth("Alice", "prover");
    instance_auth.instance_enabled = Some(true);

    for (auth, public, expect_forbidden) in [
        (&anon, false, false),
        (&anon, true, false),
        (&instance_auth, false, true),
    ] {
        let err = tokio::time::timeout(
            Duration::from_millis(200),
            fetch_live(&service, auth, public, FULL_DASHBOARD),
        )
        .await
        .expect("unauthorized/forbidden caller must not block")
        .expect_err("caller must be rejected");
        if expect_forbidden {
            assert!(matches!(err, DomainError::Forbidden(_)), "{err:?}");
        } else {
            assert!(matches!(err, DomainError::Unauthorized(_)), "{err:?}");
        }
    }

    assert_eq!(repo.call_count(), 1);
    release.notify_waiters();
    h_legit
        .await
        .unwrap()
        .expect("legitimate request completes");
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn leader_cancellation_hands_off_to_follower_and_drains_map() {
    let coalescer = Arc::new(InFlightLiveCoalescer::default());
    let key = LiveCoalesceKey {
        sections_index: 3,
        tier_digest: "digest-1".into(),
        scope: PrivateScope::SharedMember,
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };

    let leader_entered = Arc::new(Barrier::new(2));
    let b1 = leader_entered.clone();
    let c1 = coalescer.clone();
    let k1 = key.clone();
    let leader = tokio::spawn(async move {
        c1.get_or_load(k1, async move {
            b1.wait().await;
            std::future::pending::<Result<LiveSnapshot, DomainError>>().await
        })
        .await
    });

    leader_entered.wait().await;
    assert_eq!(coalescer.in_flight_len(), 1);

    let c2 = coalescer.clone();
    let k2 = key.clone();
    let follower = tokio::spawn(async move {
        c2.get_or_load(k2, async move {
            Ok(LiveSnapshot {
                payload: serde_json::json!({"ok": true, "from": "follower"}),
                etag: "W/\"follower\"".into(),
            })
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(coalescer.in_flight_len(), 1);

    // Abort leader mid-flight: follower takes over cleanly without hanging.
    leader.abort();
    let _ = leader.await;

    let (resp, hit) = tokio::time::timeout(Duration::from_secs(1), follower)
        .await
        .expect("follower must not hang after leader cancel")
        .unwrap()
        .unwrap();
    assert!(!hit, "follower executed the takeover load");
    assert_eq!(resp.etag, "W/\"follower\"");
    assert_eq!(coalescer.in_flight_len(), 0);

    // Cancelling the sole caller also drains the map to 0 (zero leaks).
    let sole_entered = Arc::new(Barrier::new(2));
    let b2 = sole_entered.clone();
    let c3 = coalescer.clone();
    let k3 = key.clone();
    let sole = tokio::spawn(async move {
        c3.get_or_load(k3, async move {
            b2.wait().await;
            std::future::pending::<Result<LiveSnapshot, DomainError>>().await
        })
        .await
    });
    sole_entered.wait().await;
    assert_eq!(coalescer.in_flight_len(), 1);
    sole.abort();
    let _ = sole.await;
    assert_eq!(coalescer.in_flight_len(), 0);

    // Errors detach immediately so the next caller retries fresh.
    let err = coalescer
        .get_or_load(key.clone(), async {
            Err(DomainError::ServiceUnavailable("transient".into()))
        })
        .await
        .expect_err("error propagates");
    assert!(matches!(err, DomainError::ServiceUnavailable(_)));
    assert_eq!(coalescer.in_flight_len(), 0);

    let (recovered, hit) = coalescer
        .get_or_load(key, async {
            Ok(LiveSnapshot {
                payload: serde_json::json!({"ok": true}),
                etag: "W/\"recovered\"".into(),
            })
        })
        .await
        .expect("retry succeeds");
    assert!(!hit);
    assert_eq!(recovered.etag, "W/\"recovered\"");
    assert_eq!(coalescer.in_flight_len(), 0);
}

#[tokio::test]
async fn member_override_index_fails_closed_for_untracked_digest() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Carol", "lab-secret")]));
    let release = repo.pause_next_loads();
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-secret".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, false);

    let h1 = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    let h2 = spawn_live(
        &service,
        member_auth("Carol", "prover"),
        false,
        FULL_DASHBOARD,
    );

    repo.wait_for_calls(2).await;
    assert_eq!(
        repo.call_count(),
        2,
        "untracked digest with member_count > 0 must fail closed to per-member flights"
    );

    release.notify_waiters();
    assert_eq!(prover_tier(&h1.await.unwrap().unwrap(), "Carol"), "U");
    assert_eq!(prover_tier(&h2.await.unwrap().unwrap(), "Carol"), "S");
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn shared_member_flight_never_leaks_leader_personal_override_added_mid_flight() {
    // Regression test for P1-1: Alice (leader) and Bob (follower) coalesce on
    // `SharedMember` under T1 (no personal overrides; Alice has active lease on
    // `lab-secret`, global tier "U"). While Alice's I/O is paused, T2 is
    // published adding a personal "S" override for Alice and invalidating the
    // coalescer. When Alice's in-flight load finishes projection under T2, the
    // member-less non-admin `AuthContext` guarantees Bob NEVER sees "S".
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-secret")]));
    let release = repo.pause_next_loads();
    let TestHarness {
        service,
        registry,
        override_index,
    } = build_service(repo.clone(), TierConfig::default(), true, true);

    // 1. Alice enters first as leader, then Bob joins the same SharedMember flight.
    let h_alice = spawn_live(
        &service,
        member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    );
    repo.wait_for_calls(1).await;
    let h_bob = spawn_live(
        &service,
        member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        repo.call_count(),
        1,
        "Alice and Bob must coalesce onto 1 SharedMember flight"
    );
    assert_eq!(service.live_in_flight_len(), 1);

    // 2. Mid-flight `reload_model_tiers`: publish T2 granting Alice personal "S".
    let mut member_tier_overrides = BTreeMap::new();
    member_tier_overrides.insert("Alice".to_string(), vec![("lab-secret".into(), "S".into())]);
    let t2 = TierSnapshot::prepare(TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides,
    });
    override_index.record(t2.digest.clone(), BTreeSet::from(["Alice".to_string()]));
    registry.tier_resolver.publish(t2);
    service.invalidate_live_coalescer();
    repo.clear_gate();

    // 3. Resume the in-flight load: neither Bob nor the shared response leaks "S".
    release.notify_waiters();
    let r_alice_shared = h_alice.await.unwrap().expect("alice shared response");
    let r_bob_shared = h_bob.await.unwrap().expect("bob shared response");
    assert_eq!(
        prover_tier(&r_bob_shared, "Alice"),
        "U",
        "Bob must NEVER receive Alice's private personal tier override"
    );
    assert_eq!(prover_tier(&r_alice_shared, "Alice"), "U");
    assert_eq!(
        r_alice_shared.json_bytes().unwrap(),
        r_bob_shared.json_bytes().unwrap()
    );
    assert_eq!(service.live_in_flight_len(), 0);

    // 4. Subsequent fresh requests under T2: Alice (now PersonalMember) sees "S",
    //    while Bob (still SharedMember) continues seeing "U".
    let r_alice_fresh = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .expect("alice fresh response");
    let r_bob_fresh = fetch_live(
        &service,
        &member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .expect("bob fresh response");
    assert_eq!(prover_tier(&r_alice_fresh, "Alice"), "S");
    assert_eq!(prover_tier(&r_bob_fresh, "Alice"), "U");
    assert_eq!(repo.call_count(), 3);
    assert_eq!(service.live_in_flight_len(), 0);
}

#[tokio::test]
async fn private_live_ttl_cache_coalesces_sequential_authenticated_reads() {
    let repo = ControlledLiveRepo::new(lease_raw(&[("Alice", "lab-model")]));
    let info = RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: RuntimeEndpoints::default(),
    };
    let registry = Arc::new(ServiceRegistry::new(
        repo.clone(),
        MockSystemRepository::new(info),
        StaticTokenConfig::default(),
        TierConfig::default(),
    ));
    let service = RegistryService::new(
        registry,
        Duration::from_secs(60),
        HealthExtras {
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            metacognition: false,
        },
    )
    .with_private_live_cache_ttl(Duration::from_secs(2));

    let first = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    let second = fetch_live(
        &service,
        &member_auth("Bob", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    assert_eq!(
        repo.call_count(),
        1,
        "TTL cache should serve sequential shared member read"
    );
    assert_eq!(first.json_bytes().unwrap(), second.json_bytes().unwrap());

    service.invalidate_live_coalescer();
    let _third = fetch_live(
        &service,
        &member_auth("Alice", "prover"),
        false,
        FULL_DASHBOARD,
    )
    .await
    .unwrap();
    assert_eq!(
        repo.call_count(),
        2,
        "invalidation must flush private TTL cache"
    );
}

#[tokio::test]
async fn snapshot_cache_swr_serves_stale_refreshes_once_and_fences_invalidation() {
    let cache =
        SnapshotCache::with_swr_window(Duration::from_millis(25), Duration::from_millis(120));
    let snap = |tag: &str| LiveSnapshot {
        payload: serde_json::json!({"tag": tag}),
        etag: format!("W/\"{tag}\""),
    };

    // 1. Cold load populates cache.
    let (v1, hit) = cache
        .get_or_load(async move { Ok(snap("v1")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(v1.etag, "W/\"v1\"");

    // 2. Enter SWR window: loader is paused behind Notify, yet callers get v1
    //    immediately and concurrent callers trigger at most ONE background refresh.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let s1 = started.clone();
    let r1 = release.clone();
    let (stale_a, hit_a) = tokio::time::timeout(
        Duration::from_millis(200),
        cache.get_or_load(async move {
            s1.fetch_add(1, Ordering::SeqCst);
            r1.notified().await;
            Ok(snap("v2"))
        }),
    )
    .await
    .expect("SWR hit must not block on background refresh")
    .unwrap();
    assert!(hit_a);
    assert_eq!(stale_a.etag, "W/\"v1\"");

    let s2 = started.clone();
    let (stale_b, hit_b) = cache
        .get_or_load(async move {
            s2.fetch_add(1, Ordering::SeqCst);
            Ok(snap("duplicate"))
        })
        .await
        .unwrap();
    assert!(hit_b);
    assert_eq!(stale_b.etag, "W/\"v1\"");

    // Wait for the single background refresh task to start and verify no duplicate ran.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while started.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 1);

    // Release background refresh -> cache transitions to fresh v2.
    release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let (cur, hit) = cache
            .get_or_load(async move { Ok(snap("unexpected")) })
            .await
            .unwrap();
        if cur.etag == "W/\"v2\"" {
            assert!(hit);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "SWR background refresh never published v2"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 3. Invalidate while an SWR refresh is in-flight: the stale pre-invalidation
    //    refresh MUST be discarded and never overwrite post-invalidation state.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let inv_started = Arc::new(Notify::new());
    let inv_release = Arc::new(Notify::new());
    let is1 = inv_started.clone();
    let ir1 = inv_release.clone();
    let (stale_c, _) = cache
        .get_or_load(async move {
            is1.notify_one();
            ir1.notified().await;
            Ok(snap("stale-pre-invalidate"))
        })
        .await
        .unwrap();
    assert_eq!(stale_c.etag, "W/\"v2\"");
    inv_started.notified().await;

    cache.invalidate();
    inv_release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (post_inv, hit) = cache
        .get_or_load(async move { Ok(snap("v3-fresh")) })
        .await
        .unwrap();
    assert!(!hit, "invalidation must force a fresh foreground load");
    assert_eq!(post_inv.etag, "W/\"v3-fresh\"");

    // 4. Hard expiry (> ttl + swr_window) blocks synchronously for a fresh load.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let (expired_fresh, hit) = cache
        .get_or_load(async move { Ok(snap("v4-after-hard-expiry")) })
        .await
        .unwrap();
    assert!(!hit, "hard-expired entry must not be served stale");
    assert_eq!(expired_fresh.etag, "W/\"v4-after-hard-expiry\"");
}

#[tokio::test]
async fn private_live_coalescer_swr_serves_stale_refreshes_and_fences_invalidation() {
    let coalescer = InFlightLiveCoalescer::with_ttl_and_swr(
        Duration::from_millis(25),
        Duration::from_millis(120),
    );
    let key = LiveCoalesceKey {
        sections_index: 3,
        tier_digest: "digest-swr".into(),
        scope: PrivateScope::SharedMember,
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };
    let snap = |tag: &str| LiveSnapshot {
        payload: serde_json::json!({"tag": tag}),
        etag: format!("W/\"{tag}\""),
    };

    let (v1, hit) = coalescer
        .get_or_load(key.clone(), async move { Ok(snap("p1")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(v1.etag, "W/\"p1\"");

    // Enter SWR window: serve p1 immediately while p2 loads in background.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let s1 = started.clone();
    let r1 = release.clone();
    let (stale, hit) = coalescer
        .get_or_load(key.clone(), async move {
            s1.notify_one();
            r1.notified().await;
            Ok(snap("p2"))
        })
        .await
        .unwrap();
    assert!(hit);
    assert_eq!(stale.etag, "W/\"p1\"");
    started.notified().await;

    release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let (cur, hit) = coalescer
            .get_or_load(key.clone(), async move { Ok(snap("unexpected")) })
            .await
            .unwrap();
        if cur.etag == "W/\"p2\"" {
            assert!(hit);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Invalidate during in-flight SWR refresh: old refresh must not poison cache.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    let s2 = started2.clone();
    let r2 = release2.clone();
    let _ = coalescer
        .get_or_load(key.clone(), async move {
            s2.notify_one();
            r2.notified().await;
            Ok(snap("stale-pre-inv"))
        })
        .await
        .unwrap();
    started2.notified().await;
    coalescer.invalidate();
    release2.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (fresh, hit) = coalescer
        .get_or_load(key.clone(), async move { Ok(snap("p3")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(fresh.etag, "W/\"p3\"");

    // Hard expiry forces synchronous reload.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let (after_expiry, hit) = coalescer
        .get_or_load(key, async move { Ok(snap("p4")) })
        .await
        .unwrap();
    assert!(!hit);
    assert_eq!(after_expiry.etag, "W/\"p4\"");
}

fn ping(tracker: &PresenceTracker, member: &str, now: f64) {
    tracker.record(
        member,
        &PresenceActivity {
            action: "ping",
            is_prover: true,
            ..Default::default()
        },
        now,
    );
}

// Poll through revision validation up to the closed repo gate or a flight wait.
async fn assert_pending(future: &mut (impl std::future::Future + Unpin)) {
    tokio::select! {
        biased;
        _ = future => panic!("leaderboard returned before the gate opened"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn leaderboard_reconnect_after_expiry_during_projection_matches_cold_read() {
    let mut raw = ClusterLiveRaw::default();
    raw.contributions.nodes.push(pm_domain::ContributionNode {
        node_id: "n".into(),
        contributor: Some("Ada".into()),
        status: "VERIFIED".into(),
        difficulty: "normal".into(),
        proof_lines: Some(1),
        ..Default::default()
    });
    let repo = ControlledLiveRepo::new(raw);
    let TestHarness {
        service, registry, ..
    } = build_service(repo.clone(), TierConfig::default(), true, true);
    ping(
        &repo.presence,
        "Ada",
        NOW - repo.presence.ttl_seconds() + 0.05,
    );
    let release = repo.pause_next_loads();
    let mut first = service.leaderboard(NOW, WINDOW_SECS);
    assert_pending(&mut first).await;
    repo.clear_gate();
    let expired = service.leaderboard(NOW + 0.1, WINDOW_SECS).await.unwrap();
    assert_eq!(expired["members"][0]["online"], false);
    release.notify_waiters();
    let original = first.await.unwrap();

    ping(&repo.presence, "Ada", NOW + 0.2);
    let cached = service.leaderboard(NOW + 0.3, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 2);
    let cold = registry
        .live
        .leaderboard(NOW + 0.3, WINDOW_SECS)
        .await
        .unwrap();
    assert_eq!(cold["members"][0]["online"], true);
    assert_eq!(cached, cold);
    assert_eq!(original, cold);
}

#[tokio::test]
async fn leaderboard_rotating_presence_keys_keep_active_flights_and_bound_loads() {
    let repo = ControlledLiveRepo::new(ClusterLiveRaw::default());
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);
    let members = ["Ada", "Bob", "Carol", "Dan"];
    for (i, member) in members.iter().enumerate() {
        ping(
            &repo.presence,
            member,
            NOW - repo.presence.ttl_seconds() + 0.05 + i as f64 * 0.1,
        );
    }
    let release = repo.pause_next_loads();
    let mut requests = Vec::new();
    for i in 0..5 {
        let mut read = service.leaderboard(NOW + i as f64 * 0.1, WINDOW_SECS);
        assert_pending(&mut read).await;
        requests.push(read);
    }
    for member in members {
        ping(&repo.presence, member, NOW + 0.49);
    }
    let mut repeated = service.leaderboard(NOW + 0.5, WINDOW_SECS);
    assert_pending(&mut repeated).await;
    let peak = repo.call_count();
    repo.clear_gate();
    release.notify_waiters();
    for read in requests {
        read.await.unwrap();
    }
    repeated.await.unwrap();
    assert_eq!(repo.call_count(), 5, "the original flight must be reused");
    assert_eq!(peak, 4, "the fifth distinct load must wait for capacity");
}

#[tokio::test]
async fn leaderboard_cache_coalesces_caches_invalidates_and_respects_zero_ttl() {
    let mut raw = ClusterLiveRaw::default();
    raw.totals.tasks_total = 42;
    raw.totals.tasks_merged = 7;
    let repo = ControlledLiveRepo::new(raw);
    let release = repo.pause_next_loads();
    let TestHarness { service, .. } =
        build_service(repo.clone(), TierConfig::default(), true, true);

    // Concurrent calls coalesce into 1 repo load.
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let svc = service.clone();
            tokio::spawn(async move { svc.leaderboard(NOW, WINDOW_SECS).await })
        })
        .collect();
    repo.wait_for_calls(1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(repo.call_count(), 1);
    release.notify_waiters();
    for h in handles {
        let board = h.await.unwrap().unwrap();
        assert_eq!(board["tasks_total"], 42);
        assert_eq!(board["tasks_merged"], 7);
    }

    // Sequential call within TTL hits cache without touching repo.
    repo.clear_gate();
    let mut updated = ClusterLiveRaw::default();
    updated.totals.tasks_total = 99;
    repo.set_raw(updated);
    let cached = service.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 1);
    assert_eq!(cached["tasks_total"], 42);

    // Invalidation immediately forces a fresh load.
    service.invalidate_leaderboard_cache();
    let refreshed = service.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(repo.call_count(), 2);
    assert_eq!(refreshed["tasks_total"], 99);

    // Zero TTL passes through on every call without caching.
    let info = RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: RuntimeEndpoints::default(),
    };
    let zero_registry = Arc::new(ServiceRegistry::new(
        repo.clone(),
        MockSystemRepository::new(info),
        StaticTokenConfig::default(),
        TierConfig::default(),
    ));
    let zero_svc = RegistryService::new(
        zero_registry,
        Duration::ZERO,
        HealthExtras {
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            metacognition: false,
        },
    );
    let _ = zero_svc.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    let _ = zero_svc.leaderboard(NOW, WINDOW_SECS).await.unwrap();
    assert_eq!(
        repo.call_count(),
        4,
        "Duration::ZERO leaderboard cache must pass through synchronously"
    );
}

#[tokio::test]
async fn tasks_and_dispatch_queue_coalesce_concurrent_bursts_with_zero_staleness_and_isolation() {
    let repo = ControlledLiveRepo::new(ClusterLiveRaw::default());
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-x".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, true);

    // 1. /api/tasks: Alice + Bob coalesce on shared list; Plan1 + Plan2 managed_only stay isolated.
    let release = repo.pause_next_loads();
    let q_all = pm_domain::TaskQuery::default();
    let q_managed = pm_domain::TaskQuery {
        managed_only: true,
        ready_only: false,
    };
    let t_alice = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Alice", "prover"), NOW, q_all)
                .await
        })
    };
    let t_bob = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Bob", "prover"), NOW, q_all)
                .await
        })
    };
    let t_plan1 = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Plan1", "planner"), NOW, q_managed)
                .await
        })
    };
    let t_plan2 = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Plan2", "planner"), NOW, q_managed)
                .await
        })
    };

    repo.wait_for_calls(3).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        repo.call_count(),
        3,
        "Alice+Bob must coalesce while Plan1 and Plan2 stay partitioned"
    );
    assert_eq!(service.tasks_in_flight_len(), 3);
    release.notify_waiters();
    assert_eq!(t_alice.await.unwrap().unwrap()[0]["task_id"], "shared-task");
    assert_eq!(t_bob.await.unwrap().unwrap()[0]["task_id"], "shared-task");
    assert_eq!(
        t_plan1.await.unwrap().unwrap()[0]["task_id"],
        "managed-Plan1"
    );
    assert_eq!(
        t_plan2.await.unwrap().unwrap()[0]["task_id"],
        "managed-Plan2"
    );
    assert_eq!(service.tasks_in_flight_len(), 0);

    // Sequential list_tasks is zero-staleness (always hits repo fresh).
    repo.clear_gate();
    let _ = service
        .list_tasks(&member_auth("Alice", "prover"), NOW, q_all)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 4);

    // 2. /api/dispatch/queue: Alice+Bob coalesce; Carol (personal tier override) stays isolated.
    let release2 = repo.pause_next_loads();
    let dq = pm_service::dispatch::DispatchQuery::parse(
        None,
        Vec::new(),
        Some("10"),
        Some("lab-x"),
        Some("false"),
    )
    .unwrap();
    let d_alice = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Alice", "prover"), NOW, &q)
                .await
        })
    };
    let d_bob = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Bob", "prover"), NOW, &q)
                .await
        })
    };
    let d_carol = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Carol", "prover"), NOW, &q)
                .await
        })
    };
    repo.wait_for_calls(6).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        repo.call_count(),
        6,
        "Alice+Bob must share 1 dispatch flight while Carol gets her personal flight"
    );
    assert_eq!(service.dispatch_in_flight_len(), 2);
    release2.notify_waiters();
    assert_eq!(d_alice.await.unwrap().unwrap()["caller_tier"], "U");
    assert_eq!(d_bob.await.unwrap().unwrap()["caller_tier"], "U");
    assert_eq!(d_carol.await.unwrap().unwrap()["caller_tier"], "S");
    assert_eq!(service.dispatch_in_flight_len(), 0);
}

#[tokio::test]
async fn admin_live_cache_coalesces_caches_invalidates_and_handles_zero_ttl() {
    use crate::wiring::{AdminLiveCache, AdminLiveKey};

    let key_v1 = AdminLiveKey {
        tier_digest: "tier-v1".into(),
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };
    let key_v2 = AdminLiveKey {
        tier_digest: "tier-v2".into(),
        online_window_bits: WINDOW_SECS.to_bits(),
        host_started_bits: HOST_STARTED.map(f64::to_bits),
    };

    // 1. TTL > 0: concurrent callers coalesce into 1 load, sequential callers hit cache,
    //    tier_digest changes partition cleanly, and invalidate() forces fresh load.
    let cache = Arc::new(AdminLiveCache::new(Duration::from_secs(60)));
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let mut handles = Vec::new();
    for _ in 0..6 {
        let c = Arc::clone(&cache);
        let k = key_v1.clone();
        let calls = Arc::clone(&calls);
        let gate = Arc::clone(&gate);
        handles.push(tokio::spawn(async move {
            c.get_or_load(k, async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                gate.notified().await;
                Ok(serde_json::json!({"gen": n}))
            })
            .await
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while calls.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "all 6 concurrent admin overview live loads must coalesce into 1"
    );
    gate.notify_waiters();
    for h in handles {
        let (val, _) = h.await.unwrap().unwrap();
        assert_eq!(val["gen"], 1);
    }

    // Sequential hit within TTL reuses cached value.
    let (cached, hit) = cache
        .get_or_load(key_v1.clone(), async {
            Ok(serde_json::json!({"gen": 999}))
        })
        .await
        .unwrap();
    assert!(hit);
    assert_eq!(cached["gen"], 1);

    // Different tier_digest misses independently.
    let (v2_val, hit_v2) = cache
        .get_or_load(key_v2, async { Ok(serde_json::json!({"gen": 2})) })
        .await
        .unwrap();
    assert!(!hit_v2);
    assert_eq!(v2_val["gen"], 2);

    // Explicit invalidation flushes cached live summary immediately.
    cache.invalidate();
    let (refreshed, hit_after_inv) = cache
        .get_or_load(key_v1.clone(), async { Ok(serde_json::json!({"gen": 3})) })
        .await
        .unwrap();
    assert!(!hit_after_inv);
    assert_eq!(refreshed["gen"], 3);

    // 2. TTL == ZERO: concurrent callers STILL singleflight-coalesce, while sequential
    //    callers always reload fresh (zero staleness).
    let zero_cache = Arc::new(AdminLiveCache::new(Duration::ZERO));
    let zero_calls = Arc::new(AtomicUsize::new(0));
    let zero_gate = Arc::new(Notify::new());
    let mut zero_handles = Vec::new();
    for _ in 0..5 {
        let c = Arc::clone(&zero_cache);
        let k = key_v1.clone();
        let zero_calls = Arc::clone(&zero_calls);
        let zero_gate = Arc::clone(&zero_gate);
        zero_handles.push(tokio::spawn(async move {
            c.get_or_load(k, async move {
                let n = zero_calls.fetch_add(1, Ordering::SeqCst) + 1;
                zero_gate.notified().await;
                Ok(serde_json::json!({"gen": n}))
            })
            .await
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while zero_calls.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        zero_calls.load(Ordering::SeqCst),
        1,
        "zero-TTL admin live cache must still singleflight concurrent callers"
    );
    zero_gate.notify_waiters();
    for h in zero_handles {
        let (val, _) = h.await.unwrap().unwrap();
        assert_eq!(val["gen"], 1);
    }
    let (next_val, next_hit) = zero_cache
        .get_or_load(key_v1, async { Ok(serde_json::json!({"gen": 2})) })
        .await
        .unwrap();
    assert!(!next_hit);
    assert_eq!(next_val["gen"], 2);
}
