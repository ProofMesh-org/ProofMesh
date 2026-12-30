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

include!("sessions.rs");
include!("activity.rs");
include!("snapshots.rs");
