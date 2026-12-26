//! Issue #1093 PostgreSQL 16 integration tests for MCP presence decoupling.
//! Runs against real `PgRepositories` (`member_presence`, `nodes`, `ACTIVE_LEASES`
//! SQL) with injected `now` timestamps — zero real-time sleeps for TTL expiry.

use pm_data::{
    apply_schema_migrations, load_schema_bundle, ClusterRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository,
};
use pm_service::auth::{AuthContext, StaticTokenConfig};
use pm_service::live::tiers::TierConfig;
use pm_service::live::{LiveSections, LiveService};
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::presence::PresenceTracker;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::BTreeSet;
use std::sync::Arc;

const T0: f64 = 1_700_000_000.0;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

struct PgFixture {
    pool: PgPoolHandle,
    mcp: McpService<PgRepositories>,
    live: LiveService<PgRepositories, PgSystemRepository>,
    repo: PgRepositories,
    cleanup: Option<Cleanup>,
}

impl PgFixture {
    async fn fixture() -> Option<Self> {
        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
            );
            return None;
        };
        Some(Self::connect(&dsn).await)
    }

    async fn connect(dsn: &str) -> Self {
        let mut nonce = [0u8; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let schema = format!("pm_pres_{}", hex::encode(nonce));
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
            .await
            .unwrap();
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(admin.pool())
            .await
            .unwrap();
        // Isolated pool: search_path is ONLY this schema (never falls back to public),
        // preventing cross-schema trigger/function dependencies on shared dev DBs.
        let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(dsn).with_schema(&schema))
            .await
            .unwrap();
        apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), T0)
            .await
            .unwrap();
        let repo = PgRepositories::new(pool.clone());
        let tracker = Arc::new(PresenceTracker::default());
        let system = PgSystemRepository::new(pool.clone(), runtime_info());
        let live = LiveService::new(
            repo.clone(),
            system,
            &StaticTokenConfig {
                public_dashboard: true,
                host_token: Some(SECRET_TOKEN.into()),
                ..Default::default()
            },
            TierConfig::new(
                repo.init_model_tiers(&[], &Default::default())
                    .await
                    .unwrap(),
            ),
        )
        .with_presence_tracker(tracker.clone());
        let mcp = McpService::new(
            repo.clone(),
            McpConfig {
                model_tiers: live.model_tier_catalog(),
                ..Default::default()
            }
            .with_presence_tracker(tracker.clone())
            .with_planner_tools(Arc::new(
                pm_service::mcp::RepositoryPlannerTools::new(repo.clone(), "lean"),
            )),
        );
        Self {
            pool,
            mcp,
            live,
            repo,
            cleanup: Some(Cleanup { admin, schema }),
        }
    }

    async fn close(mut self) {
        self.pool.close().await;
        if let Some(c) = self.cleanup.take() {
            c.finish().await;
        }
    }

    fn session(member: &str) -> McpSession {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.to_string()),
            roles: BTreeSet::from(["prover".into()]),
            primary_role: Some("prover".into()),
            ..Default::default()
        })
    }

    async fn rpc(&self, member: &str, method: &str, params: Value, now: f64) -> McpOutcome {
        self.mcp
            .dispatch(
                &Self::session(member),
                &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
                now,
            )
            .await
    }

    async fn call_tool(&self, member: &str, name: &str, args: Value, now: f64) -> Value {
        let out = self
            .rpc(
                member,
                "tools/call",
                json!({"name": name, "arguments": args}),
                now,
            )
            .await;
        let McpOutcome::Reply(reply) = out else {
            panic!("expected reply for {name}");
        };
        assert_eq!(
            reply["result"]["isError"], false,
            "tool {name} failed: {reply}"
        );
        reply
    }

    async fn snap(&self, now: f64, public: bool) -> Value {
        let auth = if public {
            AuthContext::default()
        } else {
            AuthContext {
                member_id: Some("Viewer".into()),
                roles: BTreeSet::from(["prover".into()]),
                primary_role: Some("prover".into()),
                ..Default::default()
            }
        };
        self.live
            .cluster_live(&auth, now, public, Some(0.0), 300.0)
            .await
            .expect("cluster_live")
            .payload
    }

    async fn member_presence_rows(&self) -> Vec<(String, String, f64)> {
        sqlx::query(
            "SELECT member_key, last_action, last_seen_at FROM member_presence ORDER BY member_key",
        )
        .fetch_all(self.pool.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
    }

    async fn node_lease_rows(&self) -> Vec<(String, String, Option<f64>, i32)> {
        sqlx::query(
            "SELECT node_id, status, lease_expires_at, lease_epoch FROM nodes ORDER BY node_id",
        )
        .fetch_all(self.pool.pool())
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
    }

    async fn insert_task_and_node(&self, task_id: &str, node_id: &str) {
        sqlx::query(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,dispatch_enabled) \
             VALUES ($1,'Demo','True','[]','lean','ACTIVE',1) ON CONFLICT DO NOTHING",
        )
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes(node_id,task_id,statement,imports,version,status,lease_epoch) \
             VALUES ($1,$2,'True','[]',1,'OPEN',0)",
        )
        .bind(node_id)
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }
}

const SECRET_TOKEN: &str = "pm_hosttoken_presence_0123456789abcdef01234567";

fn runtime_info() -> pm_domain::RuntimeInfo {
    pm_domain::RuntimeInfo {
        service: pm_domain::SERVICE_NAME.to_string(),
        version: pm_domain::HOST_VERSION.to_string(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: pm_domain::RuntimeEndpoints::default(),
    }
}

fn member_row<'a>(snap: &'a Value, member: &str) -> Option<&'a Value> {
    snap["online"]["provers"]["members"]
        .as_array()?
        .iter()
        .find(|m| m["member"].as_str() == Some(member))
}

fn prover_state(snap: &Value, member: &str) -> Option<&'static str> {
    match member_row(snap, member).map(|m| m["state"].as_str()) {
        Some(Some("working")) => Some("working"),
        Some(Some("connected")) => Some("connected"),
        _ => None,
    }
}

#[tokio::test]
async fn pg_pure_ping_never_writes_member_presence_or_extends_leases() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-ping", "n-ping").await;

    // Real claim_node via MCP -> real lease + member_presence row.
    fx.call_tool(
        "Ada",
        "claim_node",
        json!({"node_id": "n-ping", "agent_id": "Ada:1", "model_id": "gpt-6.2-astra"}),
        T0,
    )
    .await;
    let presence_before = fx.member_presence_rows().await;
    let leases_before = fx.node_lease_rows().await;
    assert_eq!(presence_before.len(), 1);
    assert_eq!(presence_before[0].0, "Ada");
    assert_eq!(leases_before.len(), 1);
    let expires_at = leases_before[0].2.unwrap();
    let epoch = leases_before[0].3;
    assert!(
        expires_at > T0 + 450.0,
        "initial lease expiry {expires_at} should exceed T0+450"
    );

    // 50 pure MCP heartbeats from multiple authenticated members + initialize.
    for step in 0..50 {
        let now = T0 + 10.0 + f64::from(step);
        for member in ["Ada", "Bob", "Cara"] {
            let out = fx.rpc(member, "ping", json!({}), now).await;
            let McpOutcome::Reply(reply) = out else {
                panic!("ping reply expected");
            };
            assert_eq!(reply["result"], json!({}));
        }
        fx.rpc("Bob", "initialize", json!({}), now).await;
    }

    // PG `member_presence` and `nodes` lease fields are byte-for-byte unchanged.
    assert_eq!(fx.member_presence_rows().await, presence_before);
    assert_eq!(fx.node_lease_rows().await, leases_before);

    // Monotonic snapshot reads:
    // 1) At T0+100 Bob/Cara's last heartbeat (T0+59) is still within 180s TTL.
    let snap_100 = fx.snap(T0 + 100.0, false).await;
    assert_eq!(prover_state(&snap_100, "Bob"), Some("connected"));
    assert_eq!(prover_state(&snap_100, "Cara"), Some("connected"));
    assert_eq!(snap_100["online"]["provers"]["connected_count"], 2);
    assert_eq!(prover_state(&snap_100, "Ada"), Some("working"));

    // 2) At T0+450 (>300s after claim, lease still valid) Ada stays working from
    // lease while Bob/Cara's 180s heartbeat TTL has lapsed and they leave.
    let snap = fx.snap(T0 + 450.0, false).await;
    assert_eq!(prover_state(&snap, "Ada"), Some("working"));
    assert_eq!(member_row(&snap, "Ada").unwrap()["active_leased_nodes"], 1);
    assert!(member_row(&snap, "Bob").is_none());
    assert!(member_row(&snap, "Cara").is_none());
    assert_eq!(snap["online"]["provers"]["working_count"], 1);
    assert_eq!(snap["online"]["provers"]["connected_count"], 0);
    assert_eq!(snap["online"]["provers"]["active_leased_nodes"], 1);

    // Far past lease expiry and all TTL windows: heartbeat never extended lease
    // and nobody is synthesized as working.
    let future = fx.snap(expires_at + 1.0, false).await;
    assert_eq!(future["online"]["provers"]["count"], 0);
    assert_eq!(future["online"]["provers"]["working_count"], 0);
    assert_eq!(future["online"]["provers"]["connected_count"], 0);
    assert_eq!(future["online"]["provers"]["active_leased_nodes"], 0);
    assert_eq!(fx.node_lease_rows().await, leases_before);
    assert_eq!(epoch, leases_before[0].3);

    fx.close().await;
}

#[tokio::test]
async fn pg_lease_idle_over_300s_handshake_ttl_and_work_window_lifecycle() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-life", "n-lease").await;

    fx.call_tool(
        "Ada",
        "claim_node",
        json!({"node_id": "n-lease", "agent_id": "Ada:1", "model_id": "gpt-6.2-astra"}),
        T0,
    )
    .await;

    // 400s later (>300s online window) with no MCP since claim: SQL PRESENCE is
    // empty for Ada, yet she stays `working` from the unexpired LEASED lease.
    let now_400 = T0 + 400.0;
    let raw = fx.repo.online_projection(now_400, 300.0).await.unwrap();
    assert!(raw.presence.iter().all(|p| p.member_key != "Ada"));
    assert_eq!(raw.active_leases.len(), 1);

    let priv_snap = fx.snap(now_400, false).await;
    assert_eq!(prover_state(&priv_snap, "Ada"), Some("working"));
    assert_eq!(
        member_row(&priv_snap, "Ada").unwrap()["active_leased_nodes"],
        1
    );
    assert_eq!(priv_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(priv_snap["online"]["provers"]["connected_count"], 0);

    let pub_snap = fx.snap(now_400, true).await;
    assert_eq!(prover_state(&pub_snap, "Ada"), Some("working"));
    assert_eq!(pub_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(
        member_row(&pub_snap, "Ada").unwrap()["last_action"],
        "claim_node"
    );

    // Lease-only pure ping: PG presence is >300s old and Ada's tracker entry from
    // T0 has expired. A fresh tracker `ping` entry must NOT replace lease's display
    // `last_action` ("claim_node") or churn ETag; state/counts stay `working`.
    let online_etag_before = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            now_400,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap()
        .etag;
    fx.rpc("Ada", "ping", json!({}), now_400 + 1.0).await;
    let online_after_ping = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            now_400 + 2.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();
    assert_eq!(online_after_ping.etag, online_etag_before);
    let ada_after_ping = member_row(&online_after_ping.payload, "Ada").unwrap();
    assert_eq!(ada_after_ping["last_action"], "claim_node");
    assert_eq!(ada_after_ping["state"], "working");
    assert_eq!(ada_after_ping["active_leased_nodes"], 1);
    assert_eq!(online_after_ping.payload["online"]["provers"]["count"], 1);
    assert_eq!(
        online_after_ping.payload["online"]["provers"]["working_count"],
        1
    );
    assert_eq!(
        online_after_ping.payload["online"]["provers"]["connected_count"],
        0
    );

    // Handshake-only client Bob: initialize + tools/list -> connected, not working.
    fx.rpc("Bob", "initialize", json!({}), now_400).await;
    fx.rpc("Bob", "tools/list", json!({}), now_400 + 1.0).await;
    let with_bob = fx.snap(now_400 + 30.0, false).await;
    assert_eq!(prover_state(&with_bob, "Bob"), Some("connected"));
    assert_eq!(
        member_row(&with_bob, "Bob").unwrap()["active_leased_nodes"],
        0
    );
    assert_eq!(with_bob["online"]["provers"]["connected_count"], 1);
    assert_eq!(with_bob["online"]["provers"]["working_count"], 1);
    assert_eq!(with_bob["online"]["provers"]["count"], 2);

    // After 1 TTL period from Bob's last handshake (last_seen T0+401 => expires T0+581),
    // Bob is gone even though his `member_presence` row is still inside SQL 300s.
    let after_bob_ttl = fx.snap(now_400 + 185.0, false).await;
    assert!(member_row(&after_bob_ttl, "Bob").is_none());
    assert_eq!(after_bob_ttl["online"]["provers"]["connected_count"], 0);
    assert_eq!(after_bob_ttl["online"]["provers"]["working_count"], 1);
    assert_eq!(prover_state(&after_bob_ttl, "Ada"), Some("working"));

    // Cara: ping and read-only tools keep `connected`, never `working`.
    let carar_t = now_400 + 200.0;
    fx.rpc("Cara", "ping", json!({}), carar_t).await;
    fx.call_tool(
        "Cara",
        "list_work",
        json!({"view": "open_nodes", "task_id": "t-life"}),
        carar_t + 1.0,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(carar_t + 10.0, false).await, "Cara"),
        Some("connected")
    );

    // Substantive `search_knowledge` -> working within W, then decays back to
    // `connected` (still heartbeating) once W lapses, then disappears after TTL.
    let work_t = carar_t + 50.0;
    fx.call_tool(
        "Cara",
        "search_knowledge",
        json!({"scope": "lemmas", "query": "lemma"}),
        work_t,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(work_t + 60.0, false).await, "Cara"),
        Some("working")
    );
    // Keep heartbeating so `connected` never lapses. Ping refreshes tracker
    // `last_seen_at` only, never `last_work_at` and never PG `member_presence`.
    fx.rpc("Cara", "ping", json!({}), work_t + 120.0).await;
    let last_ping = work_t + 240.0;
    fx.rpc("Cara", "ping", json!({}), last_ping).await;
    assert_eq!(
        fx.member_presence_rows()
            .await
            .into_iter()
            .find(|r| r.0 == "Cara")
            .map(|r| r.1),
        Some("search_knowledge".into())
    );
    // Past work window (work_t + 320 > work_t + 300) but within connected TTL
    // (last_ping = work_t + 240 -> expires work_t + 420): now `connected`, not `working`.
    let between = fx.snap(work_t + 320.0, false).await;
    assert_eq!(prover_state(&between, "Cara"), Some("connected"));
    assert!(member_row(&between, "Cara").is_some_and(|m| m["active_leased_nodes"] == 0));
    // After connected TTL also lapses (at last_ping + 180): Cara leaves provers.
    let after_all = fx.snap(last_ping + 180.0, false).await;
    assert!(member_row(&after_all, "Cara").is_none());
    assert_eq!(after_all["online"]["provers"]["connected_count"], 0);

    fx.close().await;
}

#[tokio::test]
async fn pg_public_redaction_online_section_and_etag_compatibility() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-pub", "node-private-id").await;
    // Seed expiring lease + presence with secret-bearing strings via report_presence.
    sqlx::query(
        "UPDATE nodes SET status='LEASED', claimed_by='Ada:slot1', lease_expires_at=$2, lease_epoch=4, model_id=$3, harness='cli' WHERE node_id=$1",
    )
    .bind("node-private-id")
    .bind(T0 + 60.0)
    .bind(format!("model-{SECRET_TOKEN}"))
    .execute(fx.pool.pool())
    .await
    .unwrap();
    fx.repo
        .report_presence(&pm_domain::ReportPresenceRequest {
            member_key: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("h-{SECRET_TOKEN}"),
            model_id: format!("m-{SECRET_TOKEN}"),
            last_action: "claim_node".into(),
            now: T0,
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,member_key,started_at,last_activity_at,ended_at,outcome) \
         VALUES ('t-pub','node-private-id',1,3,'Ada:slot1','Ada', $1, $2, $2, 'VERIFIED')",
    )
    .bind(T0 - 100.0)
    .bind(T0 - 10.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at) \
         VALUES ('t-pub','node-private-id','Ada','prover','proof_idea','member','PRIVATE_NOTE_XYZ',$1)",
    )
    .bind(T0)
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // Ping Ada via in-memory tracker (also verify no PG overwrite).
    let presence_before = fx.member_presence_rows().await;
    fx.rpc("Ada", "ping", json!({}), T0 + 5.0).await;
    assert_eq!(fx.member_presence_rows().await, presence_before);

    let public_snap = fx.snap(T0 + 10.0, true).await;
    let private_snap = fx.snap(T0 + 10.0, false).await;
    let online_section = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            T0 + 10.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();

    for snap in [&public_snap, &private_snap, &online_section.payload] {
        let p = &snap["online"]["provers"];
        assert!(p["count"].is_i64() || p["count"].is_u64());
        assert!(p["members"].is_array());
        assert!(p["active_leased_nodes"].is_i64());
        assert!(p["working_count"].is_u64());
        assert!(p["connected_count"].is_u64());
        let row = member_row(snap, "Ada").expect("Ada present");
        for legacy in [
            "member",
            "last_seen_at",
            "last_action",
            "harness",
            "model_id",
            "leased_nodes",
            "model_tier",
        ] {
            assert!(row.get(legacy).is_some(), "missing legacy field {legacy}");
        }
        assert_eq!(row["state"], "working");
        assert_eq!(row["active_leased_nodes"], 1);
        assert_eq!(row["leased_nodes"], 1);
        assert!(member_row(snap, "Ada").is_some());
    }
    assert_eq!(public_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(public_snap["online"]["provers"]["connected_count"], 0);

    // Privacy boundaries preserved on public + view=online snapshots.
    for snap in [&public_snap, &online_section.payload] {
        let text = snap.to_string();
        assert!(!text.contains(SECRET_TOKEN), "secret leaked: {text}");
        assert!(!text.contains("PRIVATE_NOTE_XYZ"), "private note leaked");
        if let Some(activity) = snap.get("recent_activity") {
            assert_eq!(activity["recent_notes"], json!([]));
            if let Some(completions) = activity["recent_completions"].as_array() {
                for c in completions {
                    assert!(c.get("member_key").is_none(), "member_key leaked in public");
                }
            }
        }
        if let Some(alerts) = snap["alerts"].as_array() {
            for a in alerts {
                assert!(
                    !a.to_string().contains("node-private-id"),
                    "node id leaked in public alert"
                );
            }
        }
    }
    assert_eq!(
        private_snap["recent_activity"]["recent_notes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    fx.close().await;
}

#[tokio::test]
async fn pg_failed_renew_empty_claim_poll_and_rejections_do_not_mark_working() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-m1", "n-free").await;

    // 1. Failed renew on a nonexistent node and on an unleased (non-LEASED) node:
    //    native error (`isError: true`) -> `connected` only, never `working`.
    let missing = fx
        .rpc(
            "RenewMiss",
            "tools/call",
            json!({"name":"manage_lease","arguments":{"action":"renew","node_id":"n-absent"}}),
            T0,
        )
        .await;
    let McpOutcome::Reply(r_missing) = missing else {
        panic!("reply expected");
    };
    assert_eq!(r_missing["result"]["isError"], true);

    let free = fx
        .rpc(
            "RenewFree",
            "tools/call",
            json!({"name":"manage_lease","arguments":{"action":"renew","node_id":"n-free"}}),
            T0 + 1.0,
        )
        .await;
    let McpOutcome::Reply(r_free) = free else {
        panic!("reply expected");
    };
    assert_eq!(r_free["result"]["isError"], true);

    let snap_fail = fx.snap(T0 + 10.0, false).await;
    assert_eq!(prover_state(&snap_fail, "RenewMiss"), Some("connected"));
    assert_eq!(prover_state(&snap_fail, "RenewFree"), Some("connected"));
    assert_eq!(snap_fail["online"]["provers"]["working_count"], 0);
    assert_eq!(snap_fail["online"]["provers"]["connected_count"], 2);
    // Pre-execute `touch_mcp_presence` still recorded liveness metadata in PG.
    let mp = fx.member_presence_rows().await;
    assert!(mp
        .iter()
        .any(|r| r.0 == "RenewMiss" && r.1 == "manage_lease"));
    assert!(mp
        .iter()
        .any(|r| r.0 == "RenewFree" && r.1 == "manage_lease"));

    // 2. `claim_node` without node_id resolves to `claim_next_node`: empty poll on a
    //    nonexistent task filter returns `claimed:false` with `isError:false` -> connected.
    let poll = fx
        .rpc(
            "Poller",
            "tools/call",
            json!({"name":"claim_node","arguments":{"task_id":"t-does-not-exist"}}),
            T0 + 20.0,
        )
        .await;
    let McpOutcome::Reply(r_poll) = poll else {
        panic!("reply expected");
    };
    assert_eq!(r_poll["result"]["isError"], false, "{r_poll}");
    let poll_text = r_poll["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    let poll_payload: Value = serde_json::from_str(poll_text).expect("JSON tool text");
    assert_eq!(poll_payload["claimed"], false);
    assert_eq!(
        prover_state(&fx.snap(T0 + 30.0, false).await, "Poller"),
        Some("connected")
    );

    // Once an open node is claimable, the same call succeeds -> `working`.
    fx.insert_task_and_node("t-m1-open", "n-claimable").await;
    let claimed = fx
        .rpc(
            "Poller",
            "tools/call",
            json!({"name":"claim_node","arguments":{"model_id":"gpt-6-luna"}}),
            T0 + 40.0,
        )
        .await;
    let McpOutcome::Reply(r_claimed) = claimed else {
        panic!("reply expected");
    };
    assert_eq!(r_claimed["result"]["isError"], false, "{r_claimed}");
    assert_eq!(
        prover_state(&fx.snap(T0 + 50.0, false).await, "Poller"),
        Some("working")
    );

    // 3. RBAC rejection, unknown tool, resolve failure and non-object params write
    //    neither tracker liveness nor PG `member_presence`.
    let before_mp = fx.member_presence_rows().await;
    let rejected_calls = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_work","arguments":{"view":"tasks"}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope_tool","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"manage_lease","arguments":{"action":"bogus"}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"ping","params":"bad"}),
        json!({"jsonrpc":"2.0","method":"ping"}),
    ];
    for msg in rejected_calls {
        let out = fx
            .mcp
            .dispatch(&PgFixture::session("GhostPro"), &msg, T0 + 60.0)
            .await;
        if let McpOutcome::Reply(r) = out {
            assert!(
                r.get("error").is_some() || r["result"]["isError"] == true,
                "expected error reply: {r}"
            );
        }
    }
    assert_eq!(fx.member_presence_rows().await, before_mp);
    assert!(member_row(&fx.snap(T0 + 70.0, false).await, "GhostPro").is_none());

    fx.close().await;
}

#[tokio::test]
async fn pg_multi_role_planner_pings_do_not_extend_prover_h_or_hide_sw_in_w() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-multi", "n-multi").await;
    let planner_only_multi = McpSession::from_auth(AuthContext {
        member_id: Some("Multi".into()),
        roles: BTreeSet::from(["planner".into()]),
        primary_role: Some("planner".into()),
        ..Default::default()
    });
    let pure_planner = McpSession::from_auth(AuthContext {
        member_id: Some("PurePlan".into()),
        roles: BTreeSet::from(["planner".into()]),
        primary_role: Some("planner".into()),
        ..Default::default()
    });

    // Prover substantive search (no lease) at T0.
    fx.call_tool(
        "Multi",
        "search_knowledge",
        json!({"scope": "lemmas", "query": "ring"}),
        T0,
    )
    .await;
    let presence_after_work = fx.member_presence_rows().await;
    assert_eq!(presence_after_work.len(), 1);
    assert_eq!(presence_after_work[0].1, "search_knowledge");

    // Planner-only pings for the same member keep general tracker liveness fresh
    // without writing PG `member_presence` or refreshing `last_prover_seen_at`.
    for now in [T0 + 60.0, T0 + 120.0, T0 + 180.0, T0 + 240.0] {
        for s in [&planner_only_multi, &pure_planner] {
            let out = fx
                .mcp
                .dispatch(
                    s,
                    &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
                    now,
                )
                .await;
            assert!(matches!(out, McpOutcome::Reply(ref r) if r["result"] == json!({})));
        }
    }
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    // Within W=300s from last Prover work: still `working` even though Prover TTL
    // (180s from T0) expired and only planner heartbeats continued.
    let in_w = fx.snap(T0 + 250.0, false).await;
    assert_eq!(prover_state(&in_w, "Multi"), Some("working"));
    assert_eq!(in_w["online"]["provers"]["count"], 1);
    assert_eq!(in_w["online"]["provers"]["working_count"], 1);
    assert_eq!(in_w["online"]["provers"]["connected_count"], 0);
    assert!(member_row(&in_w, "PurePlan").is_none());

    // Past W while planner-only heartbeats continue (T0+290, T0+300): Multi is
    // removed from `online.provers` despite tracker liveness and lingering PG row.
    for now in [T0 + 290.0, T0 + 300.0] {
        fx.mcp
            .dispatch(
                &planner_only_multi,
                &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
                now,
            )
            .await;
    }
    let past_w = fx.snap(T0 + 305.0, false).await;
    assert!(member_row(&past_w, "Multi").is_none());
    assert!(member_row(&past_w, "PurePlan").is_none());
    assert_eq!(past_w["online"]["provers"]["count"], 0);
    assert_eq!(past_w["online"]["provers"]["working_count"], 0);
    assert_eq!(past_w["online"]["provers"]["connected_count"], 0);
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    // One Prover ping re-connects Multi; pure planner ping still does not.
    let out = fx.rpc("Multi", "ping", json!({}), T0 + 310.0).await;
    assert!(matches!(out, McpOutcome::Reply(ref r) if r["result"] == json!({})));
    fx.mcp
        .dispatch(
            &pure_planner,
            &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
            T0 + 311.0,
        )
        .await;
    let re = fx.snap(T0 + 320.0, false).await;
    assert_eq!(prover_state(&re, "Multi"), Some("connected"));
    assert!(member_row(&re, "PurePlan").is_none());
    assert_eq!(re["online"]["provers"]["count"], 1);
    assert_eq!(re["online"]["provers"]["connected_count"], 1);
    assert_eq!(re["online"]["provers"]["working_count"], 0);
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    fx.close().await;
}
