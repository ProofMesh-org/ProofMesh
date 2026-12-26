//! Unit tests for Issue #1093 presence decoupling (MCP dispatch + live projection).
//! Uses recording in-memory repository stubs; no real time sleeps and no network.

pub(crate) mod fixtures;
mod metadata_regressions;
mod multi_role_regressions;
mod stub_repo;
mod tracker;

use crate::auth::{AuthContext, StaticTokenConfig};
use crate::live::tiers::TierConfig;
use crate::live::{snapshot_etag, LiveSections, LiveService};
use crate::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use crate::presence::PresenceTracker;
use fixtures::{member_row, prover_state};
use pm_domain::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use stub_repo::StubRepo;

struct Fixture {
    mcp: McpService<StubRepo>,
    live: LiveService<StubRepo, pm_data::MockSystemRepository>,
    repo: StubRepo,
    tracker: Arc<PresenceTracker>,
}

impl Fixture {
    fn new(tiers: TierConfig, secrets_cfg: &StaticTokenConfig) -> Self {
        let tracker = Arc::new(PresenceTracker::default());
        let repo = StubRepo::new();
        let mcp = McpService::new(
            repo.clone(),
            McpConfig::default()
                .with_presence_tracker(tracker.clone())
                .with_planner_tools(Arc::new(fixtures::PreviewStub)),
        );
        let info = RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".into(),
            database_backend: "postgresql".into(),
            backend: "lean".into(),
            verifier_mode: "remote".into(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let live = LiveService::new(
            repo.clone(),
            pm_data::MockSystemRepository::new(info),
            secrets_cfg,
            tiers,
        )
        .with_presence_tracker(tracker.clone());
        Self {
            mcp,
            live,
            repo,
            tracker,
        }
    }

    fn simple() -> Self {
        Self::new(
            TierConfig::new(crate::live::tiers::test_snapshot()),
            &StaticTokenConfig::default(),
        )
    }

    fn session(member: &str, role: &str) -> McpSession {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.to_string()),
            roles: BTreeSet::from([role.to_string()]),
            primary_role: Some(role.to_string()),
            ..Default::default()
        })
    }

    async fn rpc(&self, session: &McpSession, method: &str, params: Value, now: f64) -> McpOutcome {
        self.mcp
            .dispatch(
                session,
                &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
                now,
            )
            .await
    }

    async fn tool(&self, session: &McpSession, name: &str, args: Value, now: f64) -> McpOutcome {
        self.rpc(
            session,
            "tools/call",
            json!({"name": name, "arguments": args}),
            now,
        )
        .await
    }

    async fn snap(&self, now: f64, public: bool) -> Value {
        let auth = AuthContext {
            member_id: Some("Viewer".into()),
            roles: BTreeSet::from(["prover".into()]),
            primary_role: Some("prover".into()),
            ..Default::default()
        };
        self.live
            .cluster_live(&auth, now, public, Some(0.0), 300.0)
            .await
            .expect("live snapshot")
            .payload
    }

    async fn online_section(&self, now: f64, public: bool) -> Value {
        let auth = if public {
            AuthContext::default()
        } else {
            AuthContext {
                member_id: Some("Viewer".into()),
                ..Default::default()
            }
        };
        self.live
            .cluster_live_sections(&auth, now, public, Some(0.0), 300.0, LiveSections::Online)
            .await
            .expect("online section")
            .payload
    }
}

#[tokio::test]
async fn pure_ping_writes_nothing_to_repo_and_keeps_member_connected_until_ttl() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let t0 = 1_700_000_000.0;

    for step in 0..5u32 {
        let now = t0 + f64::from(step) * 60.0;
        let calls_before = fx.repo.total_calls.load(Ordering::SeqCst);
        let out = fx.rpc(&ada, "ping", json!({}), now).await;
        let McpOutcome::Reply(reply) = out else {
            panic!("ping must return a JSON-RPC reply");
        };
        assert_eq!(reply["result"], json!({}));
        assert!(reply.get("error").is_none());
        assert_eq!(fx.repo.total_calls.load(Ordering::SeqCst), calls_before);
        assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
        assert!(fx.repo.presence.lock().unwrap().is_empty());

        let snap = fx.snap(now, false).await;
        assert_eq!(prover_state(&snap, "Ada"), Some("connected"));
        assert_eq!(member_row(&snap, "Ada").unwrap()["active_leased_nodes"], 0);
        assert_eq!(member_row(&snap, "Ada").unwrap()["leased_nodes"], 0);
        assert_eq!(snap["online"]["provers"]["connected_count"], 1);
        assert_eq!(snap["online"]["provers"]["working_count"], 0);
        assert_eq!(snap["online"]["provers"]["count"], 1);
        assert_eq!(snap["online"]["provers"]["active_leased_nodes"], 0);
    }

    let last_ping = t0 + 240.0;
    assert_eq!(
        prover_state(&fx.snap(last_ping + 179.0, false).await, "Ada"),
        Some("connected")
    );
    let after_ttl = fx.snap(last_ping + 180.0, false).await;
    assert!(member_row(&after_ttl, "Ada").is_none());
    assert_eq!(after_ttl["online"]["provers"]["connected_count"], 0);
    assert_eq!(after_ttl["online"]["provers"]["count"], 0);
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anonymous_unbound_and_verifier_sessions_do_not_populate_tracker() {
    let fx = Fixture::simple();
    // member_id = None (e.g. host token): not recorded.
    let unbound = McpSession::from_auth(AuthContext {
        primary_role: Some("prover".into()),
        ..Default::default()
    });
    fx.rpc(&unbound, "ping", json!({}), 100.0).await;
    assert!(fx.tracker.is_empty());

    // Verifier role is rejected with -32003 before ping handling: not recorded.
    let verifier = Fixture::session("Verif", "verifier");
    let out = fx.rpc(&verifier, "ping", json!({}), 100.0).await;
    let McpOutcome::Reply(reply) = out else {
        panic!("reply")
    };
    assert_eq!(reply["error"]["code"], -32003);
    assert!(fx.tracker.is_empty());

    // Planner-only ping refreshes tracker but is excluded from provers.
    let planner = Fixture::session("Plan", "planner");
    fx.rpc(&planner, "ping", json!({}), 100.0).await;
    assert_eq!(fx.tracker.stored_len(), 1);
    assert!(member_row(&fx.snap(101.0, false).await, "Plan").is_none());
}

#[tokio::test]
async fn handshake_only_tools_list_is_connected_not_working_and_expires_at_ttl() {
    let fx = Fixture::simple();
    let bob = Fixture::session("Bob", "prover");
    let t0 = 1_700_000_000.0;

    fx.rpc(
        &bob,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
        t0,
    )
    .await;
    assert_eq!(fx.repo.total_calls.load(Ordering::SeqCst), 0);
    fx.rpc(&bob, "tools/list", json!({}), t0 + 1.0).await;

    let pg_row = fx
        .repo
        .presence
        .lock()
        .unwrap()
        .get("Bob")
        .cloned()
        .unwrap();
    assert_eq!(pg_row.last_action, "tools/list");

    let snap = fx.snap(t0 + 30.0, false).await;
    assert_eq!(prover_state(&snap, "Bob"), Some("connected"));
    assert_eq!(snap["online"]["provers"]["working_count"], 0);
    assert_eq!(snap["online"]["provers"]["connected_count"], 1);

    // PG member_presence is still inside 300s SQL window at t0+185, yet TTL expired.
    assert_eq!(fx.repo.raw(t0 + 185.0, 300.0, true).presence.len(), 1);
    let after = fx.snap(t0 + 185.0, false).await;
    assert!(member_row(&after, "Bob").is_none());
    assert_eq!(after["online"]["provers"]["connected_count"], 0);
}

#[tokio::test]
async fn provers_set_is_driven_by_lease_memory_work_and_heartbeat_not_pg_presence() {
    let fx = Fixture::simple();
    // Seed PG member_presence with substantive last_action and fresh last_seen_at,
    // but NO lease and NO in-memory tracker entry.
    fx.repo.presence.lock().unwrap().insert(
        "PgOnly".into(),
        MemberPresenceRecord {
            member_key: "PgOnly".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: "cli".into(),
            model_id: "m".into(),
            last_seen_at: 1000.0,
            last_action: "claim_node".into(),
        },
    );
    let snap = fx.snap(1001.0, false).await;
    assert!(member_row(&snap, "PgOnly").is_none());
}

#[tokio::test]
async fn active_lease_keeps_working_beyond_300s_and_dedups_active_leased_nodes() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let t0 = 1_700_000_000.0;

    fx.repo.seed_lease("node-a", "Ada", t0 + 1800.0);
    let snap_310 = fx.snap(t0 + 310.0, false).await;
    assert_eq!(prover_state(&snap_310, "Ada"), Some("working"));
    assert_eq!(
        member_row(&snap_310, "Ada").unwrap()["active_leased_nodes"],
        1
    );
    assert_eq!(snap_310["online"]["provers"]["working_count"], 1);
    assert_eq!(snap_310["online"]["provers"]["connected_count"], 0);

    // Duplicate lease row for the same node_id must not double active_leased_nodes,
    // while legacy leased_nodes still counts lease rows (3 vs 2).
    fx.repo.seed_lease("node-a", "Ada", t0 + 1800.0);
    fx.repo.seed_lease("node-b", "Ada", t0 + 1800.0);
    let dedup = fx.snap(t0 + 320.0, false).await;
    assert_eq!(member_row(&dedup, "Ada").unwrap()["active_leased_nodes"], 2);
    assert_eq!(member_row(&dedup, "Ada").unwrap()["leased_nodes"], 3);
    // No PG row, no tracker entry and lease last_seen_at=None -> preserve null.
    assert!(member_row(&dedup, "Ada").unwrap()["last_seen_at"].is_null());

    // Ping while holding lease stays working; active_leased_nodes from leases only,
    // and tracker last_seen_at now supplies a numeric timestamp.
    fx.rpc(&ada, "ping", json!({}), t0 + 330.0).await;
    let pinged = fx.snap(t0 + 331.0, false).await;
    assert_eq!(prover_state(&pinged, "Ada"), Some("working"));
    assert_eq!(
        member_row(&pinged, "Ada").unwrap()["active_leased_nodes"],
        2
    );
    assert_eq!(member_row(&pinged, "Ada").unwrap()["leased_nodes"], 3);
    assert_eq!(
        member_row(&pinged, "Ada").unwrap()["last_seen_at"],
        t0 + 330.0
    );
    assert_eq!(pinged["online"]["provers"]["working_count"], 1);
    assert_eq!(pinged["online"]["provers"]["connected_count"], 0);
    assert_eq!(pinged["online"]["provers"]["active_leased_nodes"], 3);

    // Expired lease on another member neither lists them nor confers working.
    fx.repo.seed_lease("node-exp", "Zed", t0 + 400.0);
    let at_600 = fx.snap(t0 + 600.0, false).await;
    assert!(member_row(&at_600, "Zed").is_none());
    assert_eq!(
        member_row(&at_600, "Ada").unwrap()["active_leased_nodes"],
        2
    );
    // Once Ada's leases expire (t0+1800) and tracker TTL/work windows lapse, Ada leaves.
    let after_exp = fx.snap(t0 + 2000.0, false).await;
    assert!(member_row(&after_exp, "Ada").is_none());
    assert_eq!(after_exp["online"]["provers"]["working_count"], 0);
}

#[tokio::test]
async fn substantive_target_whitelist_and_tools_list_does_not_clear_working() {
    let fx = Fixture::simple();
    let t0 = 1_700_000_000.0;

    // manage_lease status/list resolve to non-substantive targets -> connected.
    for (idx, action) in ["status", "list"].into_iter().enumerate() {
        let member = format!("S{idx}");
        let s = Fixture::session(&member, "prover");
        fx.tool(&s, "manage_lease", json!({"action": action}), t0)
            .await;
        assert_eq!(
            prover_state(&fx.snap(t0 + 5.0, false).await, &member),
            Some("connected"),
            "manage_lease({action}) must be connected"
        );
        assert_eq!(
            member_row(&fx.snap(t0 + 5.0, false).await, &member).unwrap()["last_action"],
            "manage_lease"
        );
    }

    // manage_lease renew -> target renew_lease: failure -> connected, success -> working.
    let renew = Fixture::session("Renew", "prover");
    let failed_renew = fx
        .tool(
            &renew,
            "manage_lease",
            json!({"action": "renew", "node_id": "n"}),
            t0,
        )
        .await;
    assert!(matches!(&failed_renew, McpOutcome::Reply(r) if r["result"]["isError"] == true));
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Renew"),
        Some("connected")
    );
    *fx.repo.renew_ok.lock().unwrap() = true;
    fx.tool(
        &renew,
        "manage_lease",
        json!({"action": "renew", "node_id": "n"}),
        t0 + 5.0,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(t0 + 6.0, false).await, "Renew"),
        Some("working")
    );

    // Canonical draft submission: failure -> connected, success -> working.
    let draft = Fixture::session("Draft", "prover");
    fx.tool(&draft, "submit_proof", json!({"mode": "draft"}), t0)
        .await;
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Draft"),
        Some("connected")
    );
    let draft_ok = fx
        .tool(
            &draft,
            "submit_proof",
            json!({"mode": "draft", "node_id": "n-d", "proof_body": "by trivial"}),
            t0 + 2.0,
        )
        .await;
    assert!(matches!(&draft_ok, McpOutcome::Reply(r) if r["result"]["isError"] == false));
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Draft"),
        Some("working")
    );

    // Substantive canonical search_knowledge -> working at now+310? No: W=300s.
    let ada = Fixture::session("Ada", "prover");
    fx.rpc(&ada, "tools/list", json!({}), t0).await;
    let out = fx
        .tool(
            &ada,
            "search_knowledge",
            json!({"scope": "lemmas", "query": "ring"}),
            t0 + 20.0,
        )
        .await;
    let McpOutcome::Reply(reply) = out else {
        panic!("reply")
    };
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(
        prover_state(&fx.snap(t0 + 30.0, false).await, "Ada"),
        Some("working")
    );

    // Later tools/list overwrites PG last_action to "tools/list": still working.
    fx.rpc(&ada, "tools/list", json!({}), t0 + 100.0).await;
    assert_eq!(
        fx.repo.presence.lock().unwrap()["Ada"].last_action,
        "tools/list"
    );
    assert_eq!(
        prover_state(&fx.snap(t0 + 200.0, false).await, "Ada"),
        Some("working")
    );

    // After W lapses (last_work t0+20 -> expires before t0+330), becomes connected
    // while ping TTL still live (ping at t0+290 -> expires t0+470), not working.
    fx.rpc(&ada, "ping", json!({}), t0 + 290.0).await;
    let after_w = fx.snap(t0 + 330.0, false).await;
    assert_eq!(prover_state(&after_w, "Ada"), Some("connected"));
}

#[tokio::test]
async fn snapshots_views_privacy_and_etag_semantics_hold() {
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Ada".to_string(), vec![("*".to_string(), "S".to_string())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
        ..Default::default()
    };
    let secret_cfg = StaticTokenConfig {
        public_dashboard: true,
        host_token: Some("pm_hosttoken_0123456789abcdef0123456789abcdef".into()),
        ..Default::default()
    };
    let fx = Fixture::new(tiers, &secret_cfg);
    fx.repo.recent_notes.lock().unwrap().push(TaskNote {
        note_id: 1,
        task_id: "secret-task".into(),
        node_id: None,
        author_member: "Ada".into(),
        author_role: "prover".into(),
        kind: "proof_idea".into(),
        authority: "member".into(),
        content: "private note must not leak".into(),
        created_at: 1.0,
    });

    let t0 = 1_700_000_000.0;
    fx.repo.seed_lease("node-secret-id", "Ada", t0 + 3600.0);
    let ada = Fixture::session("Ada", "prover");
    fx.rpc(&ada, "ping", json!({}), t0).await;
    let bob = Fixture::session("Bob", "prover");
    fx.rpc(&bob, "ping", json!({}), t0 + 10.0).await;

    let auth_viewer = AuthContext {
        member_id: Some("Viewer".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let admin = AuthContext {
        member_id: Some("Ops".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    };

    let owner_priv = fx
        .live
        .cluster_live(
            &AuthContext {
                member_id: Some("Ada".into()),
                ..auth_viewer.clone()
            },
            t0 + 20.0,
            false,
            Some(0.0),
            300.0,
        )
        .await
        .unwrap()
        .payload;
    let viewer_priv = fx
        .live
        .cluster_live(&auth_viewer, t0 + 20.0, false, Some(0.0), 300.0)
        .await
        .unwrap()
        .payload;
    let public_full = fx.snap(t0 + 20.0, true).await;
    let online_pub = fx.online_section(t0 + 20.0, true).await;
    let dash_omit = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            t0 + 20.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Dashboard {
                tasks_summary: false,
                leaderboards: false,
            },
        )
        .await
        .unwrap()
        .payload;

    for snap in [
        &owner_priv,
        &viewer_priv,
        &public_full,
        &online_pub,
        &dash_omit,
    ] {
        let provers = &snap["online"]["provers"];
        assert_eq!(
            provers["count"],
            provers["members"].as_array().unwrap().len() as u64
        );
        assert_eq!(provers["working_count"], 1);
        assert_eq!(provers["connected_count"], 1);
        assert_eq!(
            provers["count"],
            provers["working_count"].as_u64().unwrap()
                + provers["connected_count"].as_u64().unwrap()
        );
        assert_eq!(provers["active_leased_nodes"], 1);
        assert_eq!(prover_state(snap, "Ada"), Some("working"));
        assert_eq!(prover_state(snap, "Bob"), Some("connected"));
        assert_eq!(member_row(snap, "Ada").unwrap()["active_leased_nodes"], 1);
        assert_eq!(member_row(snap, "Bob").unwrap()["active_leased_nodes"], 0);
        assert!(!snap
            .to_string()
            .contains("pm_hosttoken_0123456789abcdef0123456789abcdef"));
        assert!(!provers.to_string().contains("node-secret-id"));
        assert_eq!(snap["online"]["total_nodes"], 2);
    }
    assert_eq!(online_pub["online"]["window_seconds"], 300.0);
    assert_ne!(member_row(&viewer_priv, "Ada").unwrap()["model_tier"], "S");
    assert_eq!(member_row(&public_full, "Ada").unwrap()["model_tier"], "U");
    assert_eq!(member_row(&owner_priv, "Ada").unwrap()["model_tier"], "S");
    assert_eq!(public_full["recent_activity"]["recent_notes"], json!([]));
    assert!(!public_full
        .to_string()
        .contains("private note must not leak"));

    // ETag stability across pure heartbeat refresh, changes on state/count change.
    let tag1 = snapshot_etag(&public_full, true);
    fx.rpc(&bob, "ping", json!({}), t0 + 30.0).await;
    fx.rpc(&ada, "ping", json!({}), t0 + 31.0).await;
    let public_after_ping = fx.snap(t0 + 32.0, true).await;
    assert_eq!(snapshot_etag(&public_after_ping, true), tag1);

    fx.tool(
        &bob,
        "search_knowledge",
        json!({"scope": "lemmas", "query": "ring"}),
        t0 + 40.0,
    )
    .await;
    let public_working = fx.snap(t0 + 41.0, true).await;
    assert_eq!(prover_state(&public_working, "Bob"), Some("working"));
    assert_eq!(public_working["online"]["provers"]["working_count"], 2);
    assert_eq!(public_working["online"]["provers"]["connected_count"], 0);
    assert_ne!(snapshot_etag(&public_working, true), tag1);

    let admin_summary = fx
        .live
        .admin_live_summary(&admin, t0 + 41.0, Some(0.0), 300.0)
        .await
        .unwrap();
    assert_eq!(admin_summary["online"]["provers"], 2);

    // Leaderboard online flags use non-empty contribution rows: connected (Bob) and
    // working (Ada) members are online=true; an offline contributor is online=false.
    for (id, who) in [("n-ada", "Ada"), ("n-bob", "Bob"), ("n-eve", "EveOffline")] {
        fx.repo
            .contributions
            .lock()
            .unwrap()
            .nodes
            .push(ContributionNode {
                node_id: id.into(),
                version: 1,
                status: "VERIFIED".into(),
                difficulty: "hard".into(),
                contributor: Some(who.into()),
                model_id: "m".into(),
                harness: Some("cli".into()),
                statement: "True".into(),
                verified_body: Some("by trivial".into()),
                ..Default::default()
            });
    }
    let lb = fx.live.leaderboard(t0 + 41.0, 300.0).await.unwrap();
    let members = lb["members"].as_array().expect("non-empty leaderboard");
    assert!(members.len() >= 3, "expected contributor rows: {lb}");
    let online_of = |who: &str| {
        let rows: Vec<&Value> = members
            .iter()
            .filter(|r| r["member"].as_str() == Some(who))
            .collect();
        assert_eq!(rows.len(), 1, "expected one leaderboard row for {who}");
        rows[0]["online"].as_bool().expect("boolean online flag")
    };
    assert!(
        online_of("Ada"),
        "working Ada must be online in leaderboard"
    );
    assert!(
        online_of("Bob"),
        "connected Bob must be online in leaderboard"
    );
    assert!(!online_of("EveOffline"), "offline Eve must be online=false");
    assert!(
        lb.get("online").is_none(),
        "leaderboard has no online count"
    );
}
