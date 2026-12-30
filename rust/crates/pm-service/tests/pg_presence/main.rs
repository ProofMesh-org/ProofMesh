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

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("ping_and_lease_lifecycle.rs");
include!("public_view.rs");
include!("work_activity.rs");
