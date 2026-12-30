//! Issue #870: read-only submission-key status query on `get_verification_job`
//! (`submit_refinement` disconnect recovery). Runs against PostgreSQL 16 in a
//! disposable schema with the real `PgRepositories` commit/reservation paths and a
//! recording `ExternalVerifierRuntime` to prove zero verifier polling / dispatch.

use async_trait::async_trait;
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ChildNodeSpec, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DomainError, PublicVerificationJobRecord,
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

#[path = "pg_submission_status/decomposition.rs"]
mod decomposition;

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
    let schema = format!("pm_subq_{}", hex::encode(nonce));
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

fn job_id(n: u32) -> String {
    format!("vj_{n:032x}")
}

async fn insert_task(pool: &PgPoolHandle, task_id: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) \
         VALUES ($1,'Demo','True','[]','lean')",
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
    member_key: &str,
    lease_epoch: i32,
) {
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,difficulty,claimed_by,\
         lease_expires_at,lease_epoch,model_id,model_family,harness,version) \
         VALUES ($1,$2,'True','[]','LEASED','normal',$3,$4,$5,'model','family','cli',1)",
    )
    .bind(node_id)
    .bind(task_id)
    .bind(agent_id)
    .bind(EXPIRY)
    .bind(lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,\
         member_key,started_at,last_activity_at) VALUES ($1,$2,1,$3,$4,$5,$6,$7)",
    )
    .bind(task_id)
    .bind(node_id)
    .bind(lease_epoch)
    .bind(agent_id)
    .bind(member_key)
    .bind(NOW - 100.0)
    .bind(NOW - 50.0)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_open(pool: &PgPoolHandle, task_id: &str, node_id: &str) {
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,difficulty,status) \
         VALUES ($1,$2,'2 < 3','[]','normal','OPEN')",
    )
    .bind(node_id)
    .bind(task_id)
    .execute(pool.pool())
    .await
    .unwrap();
}

struct RecordingRuntime {
    poll_calls: Mutex<usize>,
    dispatch_calls: Mutex<usize>,
}

impl RecordingRuntime {
    fn new() -> Self {
        Self {
            poll_calls: Mutex::new(0),
            dispatch_calls: Mutex::new(0),
        }
    }

    fn poll_count(&self) -> usize {
        *self.poll_calls.lock().unwrap()
    }

    fn dispatch_count(&self) -> usize {
        *self.dispatch_calls.lock().unwrap()
    }
}

#[async_trait]
impl ExternalVerifierRuntime for RecordingRuntime {
    async fn dispatch_mcp_proof(
        &self,
        _input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        *self.dispatch_calls.lock().unwrap() += 1;
        Err(DomainError::Internal(
            "read-only submission status query must never dispatch proof jobs".into(),
        ))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        _input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        *self.dispatch_calls.lock().unwrap() += 1;
        Err(DomainError::Internal(
            "read-only submission status query must never dispatch decomposition".into(),
        ))
    }

    async fn poll_mcp_job(
        &self,
        _job_id: &str,
        _now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        *self.poll_calls.lock().unwrap() += 1;
        Ok(None)
    }
}

fn prover_session(member: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    })
}

fn service(pool: &PgPoolHandle, runtime: &Arc<RecordingRuntime>) -> McpService<PgRepositories> {
    let mut config = McpConfig::default().with_external_verifier(runtime.clone());
    config.native_decomposition = true;
    McpService::new(PgRepositories::new(pool.clone()), config)
}

async fn call_rpc(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    method: &str,
    params: Value,
) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params
    });
    let McpOutcome::Reply(response) = service.dispatch(session, &request, NOW + 500.0).await else {
        panic!("expected MCP reply");
    };
    response
}

async fn call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    args: Value,
) -> Value {
    call_rpc(
        service,
        session,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await
}

fn ok_payload(reply: &Value) -> Value {
    assert!(
        reply.get("error").is_none(),
        "unexpected RPC error: {reply}"
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON")
}

fn tool_error_text(reply: &Value) -> String {
    assert!(
        reply.get("error").is_none(),
        "expected tool error, not RPC error: {reply}"
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn rpc_error_code(reply: &Value) -> i64 {
    reply["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected JSON-RPC error object, got {reply}"))
}

async fn query_status(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    args: Value,
) -> Value {
    let reply = call_tool(service, session, "get_verification_job", args).await;
    ok_payload(&reply)
}

fn sub_args(operation: &str, node_id: &str, lease_epoch: i32, submission_id: &str) -> Value {
    json!({
        "operation": operation,
        "node_id": node_id,
        "lease_epoch": lease_epoch,
        "submission_id": submission_id
    })
}

#[allow(clippy::too_many_arguments)]
async fn reserve_job(
    repo: &PgRepositories,
    job_num: u32,
    operation: &str,
    task_id: &str,
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    submission_id: &str,
    instance_session: Option<String>,
) -> String {
    let jid = job_id(job_num);
    let outcome = repo
        .reserve_external_job(&CreateExternalVerificationJobRequest {
            job_id: jid.clone(),
            operation: operation.into(),
            node_id: node_id.into(),
            task_id: task_id.into(),
            node_version: 1,
            lease_epoch,
            agent_id: agent_id.into(),
            member_id: member_key.into(),
            authenticated_member: Some(member_key.into()),
            instance_session,
            submission_id: submission_id.into(),
            explicit_submission: true,
            request_digest: format!("{:064x}", job_num),
            payload_json: "{}".into(),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{job_num:016x}"),
            verifier_request_json: "{}".into(),
            lease_ttl_seconds: 1500.0,
            now: NOW,
        })
        .await
        .expect("reserve external job succeeds");
    assert!(outcome.inserted, "job row {jid} should be newly inserted");
    jid
}

#[allow(clippy::too_many_arguments)]
fn decomp_req(
    operation: &str,
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    submission_id: &str,
    child_ids: &[&str],
    shared_ids: &[&str],
    digest: &str,
) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: operation.into(),
        parent_node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member_key.into(),
        lease_epoch: Some(lease_epoch),
        expected_version: Some(1),
        glue_proof: "True".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: child_ids
            .iter()
            .enumerate()
            .map(|(i, id)| ChildNodeSpec {
                node_id: (*id).to_string(),
                statement: format!("{i} + 1 = {}", i + 1),
                difficulty: "normal".into(),
                ..Default::default()
            })
            .collect(),
        shared_child_ids: shared_ids.iter().map(|s| (*s).to_string()).collect(),
        keep_child_id: None,
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 1500.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some(submission_id.into()),
        request_digest: Some(digest.into()),
        now: NOW + 10.0,
    }
}

fn sorted_strings(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = value
        .as_array()
        .expect("child_node_ids array")
        .iter()
        .map(|v| v.as_str().expect("string node id").to_string())
        .collect();
    out.sort();
    out
}

fn str_vec(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| (*s).to_string()).collect()
}

type NodeRow = (
    String,
    String,
    i32,
    i32,
    Option<String>,
    Option<f64>,
    i32,
    Option<String>,
);
type JobRow = (String, String, bool, String, Option<String>, f64, f64);
type ReceiptRow = (String, String, String, String, i32, String, String, String);
type SessionRow = (
    i64,
    String,
    String,
    i32,
    String,
    String,
    Option<f64>,
    f64,
    f64,
    String,
);

#[derive(Debug, PartialEq)]
struct DbSnapshot {
    nodes: Vec<NodeRow>,
    jobs: Vec<JobRow>,
    receipts: Vec<ReceiptRow>,
    sessions: Vec<SessionRow>,
    verifications_count: i64,
}

impl DbSnapshot {
    async fn capture(pool: &PgPoolHandle) -> Self {
        let nodes = sqlx::query_as(
            "SELECT node_id, status, version, lease_epoch, claimed_by, lease_expires_at, \
             verify_attempts_used, contributor FROM nodes ORDER BY node_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let jobs = sqlx::query_as(
            "SELECT job_id, status, pending, verifier_request_id, result_json, updated_at, created_at \
             FROM external_verification_jobs ORDER BY job_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let receipts = sqlx::query_as(
            "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
             request_digest, result_json FROM submission_receipts \
             ORDER BY operation, member_id, agent_id, node_id, lease_epoch, submission_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let sessions = sqlx::query_as(
            "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, ended_at, \
             started_at, last_activity_at, outcome FROM contribution_sessions ORDER BY session_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let verifications_count: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        Self {
            nodes,
            jobs,
            receipts,
            sessions,
            verifications_count,
        }
    }
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("pg_submission_status/lifecycle.rs");
include!("pg_submission_status/isolation.rs");
include!("pg_submission_status/receipts.rs");
include!("pg_submission_status/queries.rs");
