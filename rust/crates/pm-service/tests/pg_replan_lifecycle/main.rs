//! End-to-end PostgreSQL 16 integration tests for the native replan lifecycle:
//! - `replan_node(action="propose")` (`propose_replan`) with trusted Lean glue check
//! - `replan_node(action="list")` (`list_replan_proposals`) returning full review fields
//! - Retired MCP review tool rejection and proposal review via `PlannerWriteService`
//! - Stale proposal auto-superseding without wasting a Lean verifier call
//! - Child-preserving `replan_node(action="execute")` (`keep_children` + `shared_child_ids` + `child_specs`)
//! - Externally shared descendant protection & bare `replan_node` superseding pending proposals

use async_trait::async_trait;
use pm_data::{NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{ClaimNodeRequest, DomainError, PlannerActor};
use pm_service::auth::AuthContext;
use pm_service::mcp::planner_tools::RepositoryPlannerTools;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::planner::PlannerWriteService;
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, TrustedJobStatus, VerifierLeanPayload,
    VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

mod durable;
mod execution;
mod preflight;
mod task_status;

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

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_replan_lc_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

struct MockTrustedApi {
    probe_barrier: Option<tokio::sync::Barrier>,
    status: Mutex<TrustedJobStatus>,
    payloads: Mutex<Vec<VerifierLeanPayload>>,
    requests: Mutex<Vec<VerifierRequestEnvelope>>,
}

impl MockTrustedApi {
    fn passing() -> Self {
        Self {
            probe_barrier: None,
            status: Mutex::new(TrustedJobStatus::Completed {
                outcome: "passed".into(),
                trusted: true,
                failure_class: None,
                verified: true,
                receipt_json: json!({"verified": true}),
            }),
            payloads: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn set_status(&self, next: TrustedJobStatus) {
        *self.status.lock().unwrap() = next;
    }

    fn enqueue_count(&self) -> usize {
        self.payloads.lock().unwrap().len()
    }

    fn last_source(&self) -> String {
        self.payloads
            .lock()
            .unwrap()
            .last()
            .map(|payload| payload.source.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ExternalVerifierApi for MockTrustedApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.requests.lock().unwrap().push(payload.request.clone());
        self.payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Ok("enqueued".into())
    }

    async fn probe_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if let Some(barrier) = &self.probe_barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
        self.poll_trusted_status(request).await
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if !self.requests.lock().unwrap().contains(request) {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        Ok(self.status.lock().unwrap().clone())
    }
}

async fn catalog_config(repo: &PgRepositories) -> McpConfig {
    let tiers = repo
        .init_model_tiers(&[], &Default::default())
        .await
        .unwrap();
    let live = pm_service::live::LiveService::new(
        (),
        (),
        &Default::default(),
        pm_service::live::tiers::TierConfig::new(tiers),
    );
    McpConfig {
        model_tiers: live.model_tier_catalog(),
        ..Default::default()
    }
}

async fn call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    args: Value,
    now: f64,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": args}
    });
    let McpOutcome::Reply(resp) = service.dispatch(session, &req, now).await else {
        panic!("expected MCP reply");
    };
    resp
}

fn decode_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid JSON {text:?}: {e}"))
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("bare_reset.rs");
include!("lifecycle.rs");
include!("audit.rs");
include!("proposal_limits.rs");
include!("glue_limits.rs");
