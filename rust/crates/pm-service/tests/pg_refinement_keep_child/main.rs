//! Issue #869: `decompose_node(mode="refinement")` / `submit_refinement`
//! optionally retains one newly created child as a lease for the submitting
//! member. These tests run against PostgreSQL 16 in a disposable schema and
//! exercise the MCP handler plus the real atomic decomposition transaction
//! through a recording verifier runtime (no Lean compilation involved).

use async_trait::async_trait;
use pm_data::{DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    ChildNodeSpec, ClaimNodeRequest, CommitDecompositionRequest, DomainError,
    PublicVerificationJobRecord,
};
use pm_service::auth::AuthContext;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::verifier::{
    ExternalVerifierRuntime, McpDecompositionDispatchInput, McpDecompositionOutcome,
    McpProofDispatchInput,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const NOW: f64 = 1_700_000_100.0;
const EXPIRY: f64 = 1_800_000_000.0;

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
    let schema = format!("pm_ref_keep_{}", hex::encode(nonce));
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

async fn insert_task(pool: &PgPoolHandle, task_id: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner) \
         VALUES ($1,'Demo','True','[]','lean','Ada')",
    )
    .bind(task_id)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_leased(
    pool: &PgPoolHandle,
    task_id: &str,
    node_id: &str,
    agent_id: &str,
    lease_epoch: i32,
) {
    let statement = match node_id {
        "root" => "2 + 2 = 4",
        "sh" => "2 < 3",
        _ => "3 < 4",
    };
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,difficulty,claimed_by,\
         lease_expires_at,lease_epoch,model_id,model_family,harness,version) \
         VALUES ($1,$2,$3,'[]','LEASED','normal',$4,$5,$6,'model','family','cli',1)",
    )
    .bind(node_id)
    .bind(task_id)
    .bind(statement)
    .bind(agent_id)
    .bind(EXPIRY)
    .bind(lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
}

/// Records every decomposition request and commits it through the real
/// PostgreSQL transaction implementation (stand-in for a trusted verifier that
/// accepted the glue proof).
struct CommitRuntime {
    repo: PgRepositories,
    calls: Mutex<Vec<McpDecompositionDispatchInput>>,
    poll_calls: Mutex<Vec<String>>,
}

impl CommitRuntime {
    fn new(repo: PgRepositories) -> Self {
        Self {
            repo,
            calls: Mutex::new(Vec::new()),
            poll_calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<McpDecompositionDispatchInput> {
        self.calls.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn poll_call_count(&self) -> usize {
        self.poll_calls.lock().unwrap().len()
    }
}

#[async_trait]
impl ExternalVerifierRuntime for CommitRuntime {
    async fn dispatch_mcp_proof(
        &self,
        _input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        Err(DomainError::Internal(
            "proof dispatch is not used in refinement keep tests".into(),
        ))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        {
            let mut calls = self.calls.lock().unwrap();
            calls.push(input.clone());
        }
        let outcome = self
            .repo
            .commit_decomposition(&input.commit_req)
            .await
            .map_err(DataError::into_domain)?;
        let did_commit = !outcome.replayed;
        Ok(McpDecompositionOutcome::Committed {
            outcome: Box::new(outcome),
            did_commit,
        })
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        _now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        self.poll_calls.lock().unwrap().push(job_id.to_string());
        Ok(None)
    }
}

fn prover_session() -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    })
}

fn service(
    pool: &PgPoolHandle,
    runtime: &Arc<CommitRuntime>,
    max_active_leases_per_member: Option<i64>,
) -> McpService<PgRepositories> {
    let mut config = McpConfig::default().with_external_verifier(runtime.clone());
    config.native_decomposition = true;
    config.max_active_leases_per_member = max_active_leases_per_member;
    McpService::new(PgRepositories::new(pool.clone()), config)
}

async fn call(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    args: Value,
) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": args}
    });
    let McpOutcome::Reply(response) = service.dispatch(session, &request, NOW).await else {
        panic!("expected MCP reply");
    };
    response["result"].clone()
}

fn ok_payload(reply: &Value) -> Value {
    assert_eq!(reply["isError"], false, "{reply}");
    serde_json::from_str(
        reply["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON")
}

fn error_text(reply: &Value) -> String {
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(
        reply.get("error").is_none(),
        "expected a tool error, not an RPC error: {reply}"
    );
    reply["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn refinement_args(keep_child: Value) -> Value {
    let mut args = json!({
        "mode": "refinement",
        "node_id": "root",
        "agent_id": "Ada:1",
        "glue_proof": "True",
        "child_specs": [
            {"node_id": "c1", "statement": "0 + 1 = 1"},
            {"node_id": "c2", "statement": "1 + 1 = 2"}
        ],
        "shared_child_ids": ["sh"],
        "lease_epoch": 3,
        "submission_id": "ref-keep-1"
    });
    if !keep_child.is_null() {
        args["keep_child_id"] = keep_child;
    }
    args
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("mcp_refinement.rs");
include!("data_layer.rs");
include!("submission_lookup.rs");
include!("auto_close.rs");
