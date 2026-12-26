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
use pm_service::ServiceRegistry;
use serde_json::Value;
use tokio::sync::{Barrier, Notify};

use crate::config::HealthExtras;
use crate::wiring::{
    InFlightLiveCoalescer, LiveCoalesceKey, MemberOverrideIndex, PrivateScope, RegistryService,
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
    calls: Arc<AtomicUsize>,
    gate: Arc<Mutex<Option<Arc<Notify>>>>,
    raw: Arc<Mutex<ClusterLiveRaw>>,
}

impl ControlledLiveRepo {
    fn new(raw: ClusterLiveRaw) -> Self {
        Self {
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
        _: &TaskListFilter,
    ) -> Result<
        (
            Vec<TaskSummaryRecord>,
            BTreeMap<String, Vec<NodeSummaryRecord>>,
            BTreeMap<String, Vec<TaskFailureClassRecord>>,
        ),
        DataError,
    > {
        unused()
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
        unused()
    }
    async fn dispatch_read_batch(
        &self,
        _: &[String],
        _: f64,
        _: bool,
        _: bool,
    ) -> Result<DispatchReadBatch, DataError> {
        unused()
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
    let registry = Arc::new(ServiceRegistry::new(
        repo,
        MockSystemRepository::new(info),
        StaticTokenConfig {
            public_dashboard,
            ..Default::default()
        },
        tiers,
    ));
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
