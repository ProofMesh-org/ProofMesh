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

#[tokio::test]
async fn distinguishes_not_found_queued_running_succeeded_failed() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open(&pool, "t", "sh").await;
    for (node, agent) in [
        ("n_q", "Ada"),
        ("n_r", "Ada"),
        ("n_s", "Ada"),
        ("n_f", "Ada"),
        ("n_missing", "Ada"),
        ("n_abort", "Ada"),
    ] {
        insert_leased(&pool, "t", node, agent, "Ada", 3).await;
    }
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let session = prover_session("Ada");

    // 1. queued: reserved row whose verifier_request_id is still local `pending-` placeholder.
    let q_job = reserve_job(
        &repo,
        1,
        "submit_refinement",
        "t",
        "n_q",
        "Ada",
        "Ada",
        3,
        "sub-q",
        None,
    )
    .await;
    let q = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_q", 3, "sub-q"),
    )
    .await;
    assert_eq!(q["status"], "queued", "{q}");
    assert_eq!(q["pending"], true, "{q}");
    assert_eq!(q["job_id"], json!(q_job), "{q}");
    assert_eq!(q["operation"], "submit_refinement");
    assert_eq!(q["lease_epoch"], 3);
    assert_eq!(q["submission_id"], "sub-q");
    assert!(q["child_node_ids"].is_null(), "{q}");
    assert!(q["result"].is_null(), "{q}");

    // 2. running: external request ID attached, still pending.
    let r_job = reserve_job(
        &repo,
        2,
        "submit_refinement",
        "t",
        "n_r",
        "Ada",
        "Ada",
        3,
        "sub-r",
        None,
    )
    .await;
    repo.attach_external_job_request(&r_job, "pmjob-0000000000000002", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached running job");
    let r = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_r", 3, "sub-r"),
    )
    .await;
    assert_eq!(r["status"], "running", "{r}");
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(r["job_id"], json!(r_job), "{r}");
    assert!(r["child_node_ids"].is_null(), "{r}");

    // 3. succeeded: real atomic external decomposition commit (writes receipt + nodes).
    let s_job = reserve_job(
        &repo,
        3,
        "submit_refinement",
        "t",
        "n_s",
        "Ada",
        "Ada",
        3,
        "sub-s",
        None,
    )
    .await;
    repo.attach_external_job_request(&s_job, "pmjob-0000000000000003", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached success job");
    let s_req = decomp_req(
        "submit_refinement",
        "n_s",
        "Ada",
        "Ada",
        3,
        "sub-s",
        &["s_child_2", "s_child_1"],
        &["sh"],
        &format!("{:064x}", 3),
    );
    repo.commit_decomposition_and_complete_job(&s_req, &s_job, "{}", None, NOW + 12.0)
        .await
        .expect("atomic decomposition success commit");
    let s = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_s", 3, "sub-s"),
    )
    .await;
    assert_eq!(s["status"], "succeeded", "{s}");
    assert_eq!(s["pending"], false, "{s}");
    assert_eq!(s["job_id"], json!(s_job), "{s}");
    assert_eq!(
        sorted_strings(&s["child_node_ids"]),
        str_vec(&["s_child_1", "s_child_2"]),
        "must return only newly created children, not shared child 'sh': {s}"
    );
    // With a committed receipt, `result` is the receipt JSON itself (not the job
    // wrapper with `ok`/`decomposition`).
    assert_eq!(s["result"]["status"], "DECOMPOSED", "{s}");
    assert_eq!(s["result"]["node_id"], "n_s", "{s}");
    assert_eq!(s["result"]["lease_epoch"], 3, "{s}");
    assert_eq!(
        s["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{s}"
    );
    assert!(s["result"].get("ok").is_none(), "{s}");
    assert!(s["result"].get("decomposition").is_none(), "{s}");

    // 4. failed: settled job with non-passing result_json.
    let f_job = reserve_job(
        &repo,
        4,
        "submit_refinement",
        "t",
        "n_f",
        "Ada",
        "Ada",
        3,
        "sub-f",
        None,
    )
    .await;
    repo.attach_external_job_request(&f_job, "pmjob-0000000000000004", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached failure job");
    let fail_json = json!({
        "ok": false,
        "verified": false,
        "execution_class": "PROOF_REJECTED",
        "retryable": false,
        "error": "glue verification failed",
        "diagnostic": "type mismatch in glue",
        "errors": ["type mismatch in glue"]
    })
    .to_string();
    repo.complete_external_job(&f_job, "{}", &fail_json, false, NOW + 20.0)
        .await
        .unwrap()
        .expect("failed job settled");
    let f = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_f", 3, "sub-f"),
    )
    .await;
    assert_eq!(f["status"], "failed", "{f}");
    assert_eq!(f["pending"], false, "{f}");
    assert_eq!(f["job_id"], json!(f_job), "{f}");
    assert!(f["child_node_ids"].is_null(), "{f}");
    assert_eq!(f["result"]["ok"], false, "{f}");
    assert_eq!(f["result"]["execution_class"], "PROOF_REJECTED", "{f}");
    assert_eq!(f["result"]["diagnostic"], "type mismatch in glue", "{f}");

    // 5a. not_found: node leased by Ada, but this submission_id was never enqueued.
    let nf = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_missing", 3, "sub-never"),
    )
    .await;
    assert_eq!(nf["status"], "not_found", "{nf}");
    assert_eq!(nf["pending"], false, "{nf}");
    assert!(nf["job_id"].is_null(), "{nf}");
    assert!(nf["child_node_ids"].is_null(), "{nf}");
    assert!(nf["result"].is_null(), "{nf}");

    // 5b. not_found: reserved job aborted before external verifier accepted it (row deleted).
    let aborted_job = reserve_job(
        &repo,
        9,
        "submit_refinement",
        "t",
        "n_abort",
        "Ada",
        "Ada",
        3,
        "sub-abort",
        None,
    )
    .await;
    repo.abort_reserved_external_job(&aborted_job, "n_abort", 3)
        .await
        .expect("abort fresh reservation");
    let ab = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_abort", 3, "sub-abort"),
    )
    .await;
    assert_eq!(ab["status"], "not_found", "{ab}");
    assert!(ab["job_id"].is_null(), "{ab}");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn max_verify_attempts_only_limits_drafts_and_keeps_idempotent_retries() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t_budget").await;
    insert_leased(&pool, "t_budget", "n_budget", "Ada:1", "Ada", 1).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts=1 WHERE node_id='n_budget'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let make_request =
        |job_num: u32, operation: &str, submission_id: &str| CreateExternalVerificationJobRequest {
            job_id: job_id(job_num),
            operation: operation.into(),
            node_id: "n_budget".into(),
            task_id: "t_budget".into(),
            node_version: 1,
            lease_epoch: 1,
            agent_id: "Ada:1".into(),
            member_id: "Ada".into(),
            authenticated_member: Some("Ada".into()),
            instance_session: None,
            submission_id: submission_id.into(),
            explicit_submission: true,
            request_digest: format!("{job_num:064x}"),
            payload_json: "{}".into(),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{job_num:016x}"),
            verifier_request_json: "{}".into(),
            lease_ttl_seconds: 1500.0,
            now: NOW,
        };

    let draft = make_request(901, "verify_draft", "draft-1");
    assert!(repo.reserve_external_job(&draft).await.unwrap().inserted);
    assert!(!repo.reserve_external_job(&draft).await.unwrap().inserted);
    assert!(
        repo.reserve_external_job(&make_request(902, "submit_proof", "final-1"))
            .await
            .unwrap()
            .inserted
    );
    repo.abort_reserved_external_job(&job_id(902), "n_budget", 1)
        .await
        .unwrap();
    let used: i32 =
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id='n_budget'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(used, 1);
    assert!(matches!(
        repo.reserve_external_job(&make_request(903, "verify_draft", "draft-2"))
            .await,
        Err(DataError::Conflict(_))
    ));

    repo.abort_reserved_external_job(&draft.job_id, "n_budget", 1)
        .await
        .unwrap();
    let retry = make_request(904, "verify_draft", "draft-3");
    let other = make_request(905, "verify_draft", "draft-4");
    let (first, second) = tokio::join!(
        repo.reserve_external_job(&retry),
        repo.reserve_external_job(&other)
    );
    let (accepted, rejected) = if first.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert!(accepted.unwrap().inserted);
    assert!(
        matches!(rejected, Err(DataError::Conflict(message)) if message.contains("max_verify_attempts"))
    );

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn cross_member_agent_and_operation_key_isolation() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "ada_node", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "bob_node", "Bob", "Bob", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Ada's queued job on `ada_node`.
    let ada_job = reserve_job(
        &repo,
        30,
        "submit_refinement",
        "t",
        "ada_node",
        "Ada",
        "Ada",
        3,
        "shared-sub-id",
        None,
    )
    .await;

    // Cross-member lookup by Bob (default agent_id = "Bob") must be not_found, never Ada's job.
    let cross = query_status(
        &service,
        &bob,
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(cross["status"], "not_found", "{cross}");
    assert!(cross["job_id"].is_null(), "{cross}");
    assert!(cross["child_node_ids"].is_null(), "{cross}");
    assert!(!cross.to_string().contains(&ada_job), "{cross}");

    // Same submission_id on Bob's own node/job does not collide with Ada's key.
    let bob_job = reserve_job(
        &repo,
        31,
        "submit_refinement",
        "t",
        "bob_node",
        "Bob",
        "Bob",
        3,
        "shared-sub-id",
        None,
    )
    .await;
    repo.complete_external_job(
        &bob_job,
        "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "error": "bob failed"})
            .to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("bob job failed");
    let bob_view = query_status(
        &service,
        &bob,
        sub_args("submit_refinement", "bob_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(bob_view["status"], "failed");
    assert_eq!(bob_view["job_id"], json!(bob_job));
    let ada_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(ada_view["status"], "queued");
    assert_eq!(ada_view["job_id"], json!(ada_job));

    // Spoofing another member's agent_id is rejected with -32003 by resolve_agent_id.
    let mut spoof = sub_args("submit_refinement", "ada_node", 3, "shared-sub-id");
    spoof["agent_id"] = json!("Ada:1");
    let spoof_reply = call_tool(&service, &bob, "get_verification_job", spoof.clone()).await;
    assert_eq!(rpc_error_code(&spoof_reply), -32003, "{spoof_reply}");
    spoof["agent_id"] = json!("Ada");
    let spoof_reply = call_tool(&service, &bob, "get_verification_job", spoof).await;
    assert_eq!(rpc_error_code(&spoof_reply), -32003, "{spoof_reply}");

    // Same member with a different agent_id is part of the receipt key: not matched.
    let mut other_agent = sub_args("submit_refinement", "ada_node", 3, "shared-sub-id");
    other_agent["agent_id"] = json!("Ada:2");
    let miss_agent = query_status(&service, &ada, other_agent).await;
    assert_eq!(miss_agent["status"], "not_found", "{miss_agent}");

    // Explicit non-default agent_id resolves when caller supplies the same agent_id, and only then.
    insert_leased(&pool, "t", "explicit_agent_node", "Ada:7", "Ada", 8).await;
    reserve_job(
        &repo,
        33,
        "submit_refinement",
        "t",
        "explicit_agent_node",
        "Ada:7",
        "Ada",
        8,
        "exp-sub",
        None,
    )
    .await;
    let mut exp_args = sub_args("submit_refinement", "explicit_agent_node", 8, "exp-sub");
    exp_args["agent_id"] = json!("Ada:7");
    let exp_view = query_status(&service, &ada, exp_args).await;
    assert_eq!(exp_view["status"], "queued", "{exp_view}");
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "explicit_agent_node", 8, "exp-sub")
        )
        .await["status"],
        "not_found"
    );

    // lease_epoch, operation, and node_id are all part of the exact correlation key.
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "ada_node", 4, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_skeleton", "ada_node", 3, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "bob_node", 3, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );

    // Instance-session privacy follows existing job_readable semantics.
    insert_leased(&pool, "t", "inst_node", "Ada:slot-1", "Ada", 6).await;
    reserve_job(
        &repo,
        32,
        "submit_refinement",
        "t",
        "inst_node",
        "Ada:slot-1",
        "Ada",
        6,
        "inst-sub",
        Some("inst-hash-1".into()),
    )
    .await;
    let mut inst1 = prover_session("Ada");
    inst1.auth.instance_enabled = Some(true);
    inst1.auth.agent_id = Some("Ada:slot-1".into());
    inst1.instance_session = Some("inst-hash-1".into());
    let own_inst = query_status(
        &service,
        &inst1,
        sub_args("submit_refinement", "inst_node", 6, "inst-sub"),
    )
    .await;
    assert_eq!(own_inst["status"], "queued", "{own_inst}");

    let mut inst2 = inst1.clone();
    inst2.instance_session = Some("inst-hash-2".into());
    let other_inst_reply = call_tool(
        &service,
        &inst2,
        "get_verification_job",
        sub_args("submit_refinement", "inst_node", 6, "inst-sub"),
    )
    .await;
    assert_eq!(
        rpc_error_code(&other_inst_reply),
        -32003,
        "{other_inst_reply}"
    );

    // Instance credential cannot omit/supply a different agent_id.
    let wrong_inst_agent = call_tool(
        &service,
        &inst1,
        "get_verification_job",
        json!({
            "operation": "submit_refinement", "node_id": "inst_node", "lease_epoch": 6,
            "submission_id": "inst-sub", "agent_id": "Ada:1"
        }),
    )
    .await;
    assert_eq!(
        rpc_error_code(&wrong_inst_agent),
        -32003,
        "{wrong_inst_agent}"
    );

    // Verifier-only role cannot access MCP tools at all.
    let verifier_session = McpSession::from_auth(AuthContext {
        primary_role: Some("verifier".into()),
        roles: BTreeSet::from(["verifier".to_string()]),
        ..Default::default()
    });
    let denied = call_tool(
        &service,
        &verifier_session,
        "get_verification_job",
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(rpc_error_code(&denied), -32003, "{denied}");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn cross_member_receipt_isolation_and_key_fields() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "ada_only_n", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "ada_both_n", "Ada", "Ada", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Ada receipt-only row (commit_mock_decomposition writes only the receipt, no job row).
    repo.commit_mock_decomposition(&decomp_req(
        "submit_refinement",
        "ada_only_n",
        "Ada",
        "Ada",
        3,
        "rcpt-only",
        &["only_c1", "only_c2"],
        &[],
        &"d".repeat(64),
    ))
    .await
    .expect("receipt-only commit succeeds");

    // Ada receipt + job row (succeeded via atomic commit + job completion).
    let both_job = reserve_job(
        &repo,
        34,
        "submit_refinement",
        "t",
        "ada_both_n",
        "Ada",
        "Ada",
        3,
        "rcpt-both",
        None,
    )
    .await;
    repo.commit_decomposition_and_complete_job(
        &decomp_req(
            "submit_refinement",
            "ada_both_n",
            "Ada",
            "Ada",
            3,
            "rcpt-both",
            &["both_c1", "both_c2"],
            &[],
            &"e".repeat(64),
        ),
        &both_job,
        "{}",
        None,
        NOW + 12.0,
    )
    .await
    .expect("receipt+job commit succeeds");

    fn assert_clean_not_found(v: &Value, secrets: &[&str]) {
        assert_eq!(v["status"], "not_found", "{v}");
        assert_eq!(v["pending"], false, "{v}");
        assert!(v["job_id"].is_null(), "{v}");
        assert!(v["child_node_ids"].is_null(), "{v}");
        assert!(v["result"].is_null(), "{v}");
        let raw = v.to_string();
        for secret in secrets {
            assert!(!raw.contains(secret), "leaked {secret:?} in {raw}");
        }
    }

    let secrets: Vec<&str> = vec![
        both_job.as_str(),
        "only_c1",
        "only_c2",
        "both_c1",
        "both_c2",
    ];

    for (node_id, sub_id, other_node, expected_children) in [
        (
            "ada_only_n",
            "rcpt-only",
            "ada_both_n",
            &["only_c1", "only_c2"][..],
        ),
        (
            "ada_both_n",
            "rcpt-both",
            "ada_only_n",
            &["both_c1", "both_c2"][..],
        ),
    ] {
        // Sanity: Ada herself sees the committed receipt(s) via the exact key.
        let own = query_status(
            &service,
            &ada,
            sub_args("submit_refinement", node_id, 3, sub_id),
        )
        .await;
        assert_eq!(own["status"], "succeeded", "{own}");
        assert_eq!(own["pending"], false, "{own}");
        assert_eq!(
            sorted_strings(&own["child_node_ids"]),
            str_vec(expected_children)
        );
        assert_eq!(own["result"]["status"], "DECOMPOSED", "{own}");

        // 1. Bob's default identity gets not_found with zero leakage of job_id/children/result.
        let cross = query_status(
            &service,
            &bob,
            sub_args("submit_refinement", node_id, 3, sub_id),
        )
        .await;
        assert_clean_not_found(&cross, &secrets);

        // 2. Bob explicitly supplying Ada's agent_id is a -32003 JSON-RPC error (not tool isError).
        for spoof_agent in ["Ada", "Ada:1"] {
            let mut spoof_args = sub_args("submit_refinement", node_id, 3, sub_id);
            spoof_args["agent_id"] = json!(spoof_agent);
            let reply = call_tool(&service, &bob, "get_verification_job", spoof_args).await;
            assert_eq!(rpc_error_code(&reply), -32003, "{reply}");
            assert!(reply.get("result").is_none(), "{reply}");
        }

        // 3. Ada querying her receipt with mismatched key fields all gets not_found.
        // Same-member sibling agent_id (`Ada:2`) passes resolve_agent_id but misses the key.
        let mut wrong_agent = sub_args("submit_refinement", node_id, 3, sub_id);
        wrong_agent["agent_id"] = json!("Ada:2");
        assert_clean_not_found(&query_status(&service, &ada, wrong_agent).await, &secrets);

        for wrong_epoch in [2, 4] {
            assert_clean_not_found(
                &query_status(
                    &service,
                    &ada,
                    sub_args("submit_refinement", node_id, wrong_epoch, sub_id),
                )
                .await,
                &secrets,
            );
        }

        for wrong_op in ["submit_skeleton", "submit_proof"] {
            assert_clean_not_found(
                &query_status(&service, &ada, sub_args(wrong_op, node_id, 3, sub_id)).await,
                &secrets,
            );
        }

        // Wrong node_id (a different Ada node that also holds a receipt) misses too.
        assert_clean_not_found(
            &query_status(
                &service,
                &ada,
                sub_args("submit_refinement", other_node, 3, sub_id),
            )
            .await,
            &secrets,
        );
    }

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn later_submissions_and_new_epochs_never_overwrite_prior_results() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "m1", "Ada", "Ada", 5).await;
    insert_leased(&pool, "t", "k", "Ada", "Ada", 3).await;
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // Case A: earlier sub-A failed at (node m1, epoch 5); later sub-B on the SAME node
    // and SAME epoch succeeds. Querying sub-A still returns sub-A's failure.
    let a_job = reserve_job(
        &repo,
        40,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-A",
        None,
    )
    .await;
    repo.complete_external_job(
        &a_job, "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "retryable": false, "error": "first attempt rejected"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("sub-A failed");
    let b_job = reserve_job(
        &repo,
        41,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        None,
    )
    .await;
    let b_req = decomp_req(
        "submit_refinement",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        &["b_child_1", "b_child_2"],
        &["sh"],
        &"4".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&b_req, &b_job, "{}", None, NOW + 30.0)
        .await
        .expect("sub-B succeeds on same node and epoch");

    let view_a = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-A"),
    )
    .await;
    assert_eq!(view_a["status"], "failed", "{view_a}");
    assert_eq!(view_a["job_id"], json!(a_job), "{view_a}");
    assert_eq!(
        view_a["result"]["error"], "first attempt rejected",
        "{view_a}"
    );
    assert!(view_a["child_node_ids"].is_null(), "{view_a}");
    let view_b = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(view_b["status"], "succeeded", "{view_b}");
    assert_eq!(view_b["job_id"], json!(b_job), "{view_b}");
    assert_eq!(
        sorted_strings(&view_b["child_node_ids"]),
        str_vec(&["b_child_1", "b_child_2"])
    );

    // Reusing sub-B's submission_id with a different request digest conflicts and does not
    // overwrite the original committed receipt or its query result.
    let mut conflict_req = b_req.clone();
    conflict_req.request_digest = Some("5".repeat(64));
    conflict_req.now = NOW + 40.0;
    let conflict = repo.commit_decomposition(&conflict_req).await;
    assert!(
        matches!(conflict, Err(DataError::Conflict(_))),
        "{conflict:?}"
    );
    let view_b_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(
        view_b_after, view_b,
        "conflicting replay must not mutate queried result"
    );

    // Case C: same submission_id string under an earlier lease_epoch vs a later lease_epoch.
    let old_epoch_job = reserve_job(
        &repo,
        42,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        3,
        "reused-sub",
        None,
    )
    .await;
    repo.complete_external_job(
        &old_epoch_job, "{}",
        &json!({"ok": false, "execution_class": "TRANSPORT", "retryable": true, "error": "epoch 3 timeout"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("epoch 3 job failed");
    let epoch3_before = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(epoch3_before["status"], "failed");
    assert_eq!(epoch3_before["job_id"], json!(old_epoch_job));

    // Simulate lease release + re-claim advancing lease_epoch from 3 to 4 on node k.
    sqlx::query(
        "UPDATE nodes SET lease_epoch = 4, status = 'LEASED', claimed_by = 'Ada', \
         lease_expires_at = $1 WHERE node_id = 'k'",
    )
    .bind(EXPIRY)
    .execute(pool.pool())
    .await
    .unwrap();
    let new_epoch_job = reserve_job(
        &repo,
        43,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        None,
    )
    .await;
    let new_req = decomp_req(
        "submit_refinement",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        &["e4_child_x", "e4_child_y"],
        &[],
        &"6".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&new_req, &new_epoch_job, "{}", None, NOW + 50.0)
        .await
        .expect("epoch 4 decomposition commits");

    let epoch4_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 4, "reused-sub"),
    )
    .await;
    assert_eq!(epoch4_view["status"], "succeeded", "{epoch4_view}");
    assert_eq!(epoch4_view["job_id"], json!(new_epoch_job));
    assert_eq!(
        sorted_strings(&epoch4_view["child_node_ids"]),
        str_vec(&["e4_child_x", "e4_child_y"])
    );

    // Querying original epoch 3 is unaffected by epoch 4 job or current node state.
    let epoch3_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(
        epoch3_after, epoch3_before,
        "epoch 4 submission must not overwrite epoch 3 result"
    );

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn receipt_priority_and_receipt_only_and_same_sub_id_across_nodes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "p_node", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "mock_parent", "Ada", "Ada", 2).await;
    insert_leased(&pool, "t", "leaf_node", "Ada", "Ada", 4).await;
    insert_leased(&pool, "t", "node_x", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "node_y", "Ada", "Ada", 3).await;
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // 1. Receipt exists while external job row is STILL pending (reserved, never attached).
    let pri_job = reserve_job(
        &repo,
        50,
        "submit_refinement",
        "t",
        "p_node",
        "Ada",
        "Ada",
        3,
        "sub-prio",
        None,
    )
    .await;
    let pri_req = decomp_req(
        "submit_refinement",
        "p_node",
        "Ada",
        "Ada",
        3,
        "sub-prio",
        &["prio_c1", "prio_c2"],
        &["sh"],
        &"7".repeat(64),
    );
    let pri_outcome = repo
        .commit_decomposition(&pri_req)
        .await
        .expect("direct commit writes receipt");
    assert_eq!(pri_outcome.status, "DECOMPOSED");
    let still_pending: bool =
        sqlx::query_scalar("SELECT pending FROM external_verification_jobs WHERE job_id = $1")
            .bind(&pri_job)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(
        still_pending,
        "seed leaves job row pending while receipt is committed"
    );

    let pri_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "p_node", 3, "sub-prio"),
    )
    .await;
    assert_eq!(pri_view["status"], "succeeded", "{pri_view}");
    assert_eq!(pri_view["pending"], false, "{pri_view}");
    assert_eq!(
        pri_view["job_id"],
        json!(pri_job),
        "job_id returned when a job row exists"
    );
    assert_eq!(
        sorted_strings(&pri_view["child_node_ids"]),
        str_vec(&["prio_c1", "prio_c2"])
    );
    assert_eq!(pri_view["result"]["status"], "DECOMPOSED", "{pri_view}");
    assert_eq!(pri_view["result"]["node_id"], "p_node", "{pri_view}");
    assert_eq!(pri_view["result"]["lease_epoch"], 3, "{pri_view}");
    assert_eq!(
        pri_view["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{pri_view}"
    );
    assert_eq!(
        pri_view["result"]["shared_child_ids"],
        json!(["sh"]),
        "{pri_view}"
    );
    assert!(pri_view["result"].get("ok").is_none(), "{pri_view}");

    // Even if the still-pending job row later settles with a stale failure result,
    // top-level status/child_node_ids AND result all still come from the receipt.
    repo.complete_external_job(
        &pri_job, "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "retryable": false, "error": "stale failure after commit"}).to_string(),
        false,
        NOW + 30.0,
    )
    .await
    .unwrap()
    .expect("stale failure completes still-pending job row");
    let pri_after_stale = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "p_node", 3, "sub-prio"),
    )
    .await;
    assert_eq!(pri_after_stale["status"], "succeeded", "{pri_after_stale}");
    assert_eq!(
        pri_after_stale["job_id"],
        json!(pri_job),
        "{pri_after_stale}"
    );
    assert_eq!(
        pri_after_stale["child_node_ids"], pri_view["child_node_ids"],
        "{pri_after_stale}"
    );
    assert_eq!(
        pri_after_stale["result"], pri_view["result"],
        "stale failed job result_json must never leak into result when a receipt exists: {pri_after_stale}"
    );

    // 2. Receipt-only (mock/direct commit without any external_verification_jobs row).
    let mock_req = decomp_req(
        "submit_refinement",
        "mock_parent",
        "Ada",
        "Ada",
        2,
        "sub-mock-only",
        &["m_c1", "m_c2"],
        &[],
        &"8".repeat(64),
    );
    repo.commit_mock_decomposition(&mock_req)
        .await
        .expect("mock commit writes receipt without external job row");
    let mock_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "mock_parent", 2, "sub-mock-only"),
    )
    .await;
    assert_eq!(mock_view["status"], "succeeded", "{mock_view}");
    assert!(
        mock_view["job_id"].is_null(),
        "no job_id when no job row exists: {mock_view}"
    );
    assert_eq!(
        sorted_strings(&mock_view["child_node_ids"]),
        str_vec(&["m_c1", "m_c2"])
    );
    assert_eq!(mock_view["result"]["status"], "DECOMPOSED", "{mock_view}");
    assert_eq!(mock_view["result"]["node_id"], "mock_parent", "{mock_view}");
    assert_eq!(mock_view["result"]["lease_epoch"], 2, "{mock_view}");
    assert_eq!(mock_view["result"]["replayed"], false, "{mock_view}");
    assert_eq!(
        mock_view["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{mock_view}"
    );
    assert!(mock_view["result"].get("ok").is_none(), "{mock_view}");
    // receipt-only and receipt+job return the identical receipt JSON schema.
    let mut receipt_plus_job_keys: Vec<_> = pri_view["result"]
        .as_object()
        .expect("receipt+job result object")
        .keys()
        .cloned()
        .collect();
    let mut receipt_only_keys: Vec<_> = mock_view["result"]
        .as_object()
        .expect("receipt-only result object")
        .keys()
        .cloned()
        .collect();
    receipt_plus_job_keys.sort();
    receipt_only_keys.sort();
    assert_eq!(receipt_plus_job_keys, receipt_only_keys);

    // 3. Leaf submit_proof receipt-only success -> child_node_ids = [].
    repo.commit_verified_proof(&CommitVerifiedProofRequest {
        node_id: "leaf_node".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        lease_epoch: 4,
        expected_version: 1,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: Vec::new(),
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some("sub-leaf-ok".into()),
        request_digest: Some("9".repeat(64)),
        now: NOW + 10.0,
    })
    .await
    .expect("leaf proof commit writes receipt");
    let leaf_view = query_status(
        &service,
        &ada,
        sub_args("submit_proof", "leaf_node", 4, "sub-leaf-ok"),
    )
    .await;
    assert_eq!(leaf_view["status"], "succeeded", "{leaf_view}");
    assert!(leaf_view["job_id"].is_null(), "{leaf_view}");
    assert_eq!(leaf_view["child_node_ids"], json!([]), "{leaf_view}");
    assert_eq!(leaf_view["result"]["status"], "VERIFIED", "{leaf_view}");
    assert_eq!(leaf_view["result"]["node_id"], "leaf_node", "{leaf_view}");
    assert_eq!(leaf_view["result"]["lease_epoch"], 4, "{leaf_view}");
    assert!(leaf_view["result"].get("ok").is_none(), "{leaf_view}");

    // 4. Same submission_id on two different nodes resolves independently by node_id.
    reserve_job(
        &repo,
        51,
        "submit_refinement",
        "t",
        "node_x",
        "Ada",
        "Ada",
        3,
        "dup-sid",
        None,
    )
    .await;
    let y_job = reserve_job(
        &repo,
        52,
        "submit_refinement",
        "t",
        "node_y",
        "Ada",
        "Ada",
        3,
        "dup-sid",
        None,
    )
    .await;
    repo.complete_external_job(
        &y_job,
        "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "error": "node y failed"})
            .to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("node_y job failed");
    let x_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "node_x", 3, "dup-sid"),
    )
    .await;
    let y_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "node_y", 3, "dup-sid"),
    )
    .await;
    assert_eq!(x_view["status"], "queued");
    assert_eq!(y_view["status"], "failed");
    assert_ne!(x_view["job_id"], y_view["job_id"]);

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn query_is_strictly_read_only_and_never_polls_or_writes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    for node in ["ro_q", "ro_r", "ro_s", "ro_f"] {
        insert_leased(&pool, "t", node, "Ada", "Ada", 3).await;
    }
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());

    let q_job = reserve_job(
        &repo,
        60,
        "submit_refinement",
        "t",
        "ro_q",
        "Ada",
        "Ada",
        3,
        "ro-sub-q",
        None,
    )
    .await;
    let r_job = reserve_job(
        &repo,
        61,
        "submit_refinement",
        "t",
        "ro_r",
        "Ada",
        "Ada",
        3,
        "ro-sub-r",
        None,
    )
    .await;
    repo.attach_external_job_request(&r_job, "pmjob-0000000000000061", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attach ro_r");
    let s_job = reserve_job(
        &repo,
        62,
        "submit_refinement",
        "t",
        "ro_s",
        "Ada",
        "Ada",
        3,
        "ro-sub-s",
        None,
    )
    .await;
    let s_req = decomp_req(
        "submit_refinement",
        "ro_s",
        "Ada",
        "Ada",
        3,
        "ro-sub-s",
        &["ro_c1", "ro_c2"],
        &["sh"],
        &"a".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&s_req, &s_job, "{}", None, NOW + 12.0)
        .await
        .expect("ro_s commits");
    let f_job = reserve_job(
        &repo,
        63,
        "submit_refinement",
        "t",
        "ro_f",
        "Ada",
        "Ada",
        3,
        "ro-sub-f",
        None,
    )
    .await;
    repo.complete_external_job(
        &f_job, "{}",
        &json!({"ok": false, "execution_class": "ENV_FAULT", "retryable": true, "error": "env fault"}).to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("ro_f fails");

    let before = DbSnapshot::capture(&pool).await;
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // Contrast: legacy job_id mode on a pending job DOES trigger poll_mcp_job.
    let legacy = call_tool(
        &service,
        &ada,
        "get_verification_job",
        json!({"job_id": q_job}),
    )
    .await;
    let legacy_payload = ok_payload(&legacy);
    assert_eq!(legacy_payload["status"], "QUEUED", "{legacy_payload}");
    assert_eq!(legacy_payload["pending"], true, "{legacy_payload}");
    assert_eq!(
        runtime.poll_count(),
        1,
        "legacy job_id read polls external verifier runtime"
    );
    let polls_after_legacy = runtime.poll_count();

    // Now run submission_id queries for all states, repeated, with and without explicit agent_id.
    for _round in 0..3 {
        for (node, sub, expected) in [
            ("ro_q", "ro-sub-q", "queued"),
            ("ro_r", "ro-sub-r", "running"),
            ("ro_s", "ro-sub-s", "succeeded"),
            ("ro_f", "ro-sub-f", "failed"),
            ("ro_q", "never-submitted", "not_found"),
        ] {
            let mut args = sub_args("submit_refinement", node, 3, sub);
            let p = query_status(&service, &ada, args.clone()).await;
            assert_eq!(p["status"], expected, "{p}");
            if _round % 2 == 1 {
                args["agent_id"] = json!("Ada");
                let p2 = query_status(&service, &ada, args).await;
                assert_eq!(
                    p2, p,
                    "optional agent_id equal to resolved default must not alter result"
                );
            }
        }
        // Even an invalid mixed job_id + submission_id call does not poll.
        let mixed = call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": q_job, "submission_id": "ro-sub-q", "operation": "submit_refinement", "node_id": "ro_q", "lease_epoch": 3}),
        )
        .await;
        assert!(
            tool_error_text(&mixed).contains("job_id or submission_id"),
            "{mixed}"
        );
    }

    assert_eq!(
        runtime.poll_count(),
        polls_after_legacy,
        "submission_id queries must never call poll_mcp_job"
    );
    assert_eq!(
        runtime.dispatch_count(),
        0,
        "submission_id queries must never dispatch verification"
    );

    let after = DbSnapshot::capture(&pool).await;
    assert_eq!(before, after, "read-only queries must leave nodes, leases, jobs (incl. updated_at), receipts, contribution_sessions and verifications identical");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn validation_legacy_job_id_compatibility_and_tools_list_gate() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "val_node", "Ada", "Ada", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let q_job = reserve_job(
        &repo,
        70,
        "submit_refinement",
        "t",
        "val_node",
        "Ada",
        "Ada",
        3,
        "val-sub",
        None,
    )
    .await;

    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Legacy job_id mode unchanged (including -32003 for cross-member job_id read and QUEUED/DONE status).
    let legacy = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": q_job}),
        )
        .await,
    );
    assert_eq!(legacy["status"], "QUEUED", "{legacy}");
    assert_eq!(legacy["pending"], true, "{legacy}");
    assert_eq!(legacy["job_id"], json!(q_job));
    assert_eq!(legacy["submission_id"], "val-sub");
    let bob_legacy = call_tool(
        &service,
        &bob,
        "get_verification_job",
        json!({"job_id": q_job}),
    )
    .await;
    assert_eq!(rpc_error_code(&bob_legacy), -32003, "{bob_legacy}");

    // Missing both job_id and submission_id falls back to legacy job_id-required error.
    let missing = call_tool(&service, &ada, "get_verification_job", json!({})).await;
    assert!(tool_error_text(&missing).contains("job_id"), "{missing}");
    let null_sub = call_tool(
        &service,
        &ada,
        "get_verification_job",
        json!({"submission_id": null}),
    )
    .await;
    assert!(tool_error_text(&null_sub).contains("job_id"), "{null_sub}");

    // Invalid submission_id lookup arguments are rejected with tool errors and zero polls.
    let base = sub_args("submit_refinement", "val_node", 3, "val-sub");
    let mut invalid_cases = Vec::new();
    let mut c1 = base.clone();
    c1.as_object_mut().unwrap().remove("operation");
    invalid_cases.push(c1);
    let mut c2 = base.clone();
    c2["operation"] = json!("delete_everything");
    invalid_cases.push(c2);
    let mut c2b = base.clone();
    c2b["operation"] = json!("decompose_node");
    invalid_cases.push(c2b);
    let mut c3 = base.clone();
    c3.as_object_mut().unwrap().remove("node_id");
    invalid_cases.push(c3);
    for bad_epoch in [json!(0), json!(-2), json!("3"), Value::Null] {
        let mut c = base.clone();
        c["lease_epoch"] = bad_epoch;
        invalid_cases.push(c);
    }
    let mut c4 = base.clone();
    c4["lease_epoch"] = Value::Null;
    invalid_cases.push(c4);
    let mut c5 = base.clone();
    c5["submission_id"] = json!("bad submission id with spaces");
    invalid_cases.push(c5);
    let mut c6 = base.clone();
    c6["submission_id"] = json!(12345);
    invalid_cases.push(c6);
    for (bad, expected_keyword) in invalid_cases.into_iter().map(|bad| {
        let keyword = if bad.get("operation") != Some(&json!("submit_refinement")) {
            "operation"
        } else if bad.get("node_id").is_none() {
            "node_id"
        } else if bad.get("lease_epoch") != Some(&json!(3)) {
            "lease_epoch"
        } else {
            "submission_id"
        };
        (bad, keyword)
    }) {
        let reply = call_tool(&service, &ada, "get_verification_job", bad.clone()).await;
        // Exact `isError == true` and non-RPC-error contract via tool_error_text, plus parameter keyword.
        assert_eq!(reply["result"]["isError"], json!(true), "{bad}: {reply}");
        let msg = tool_error_text(&reply);
        assert!(
            msg.contains(expected_keyword) && msg != "internal_error",
            "expected error for {expected_keyword} (got {msg:?}) for {bad}"
        );
    }
    assert_eq!(
        runtime.poll_count(),
        1,
        "only the single legacy job_id read above polled"
    );

    // tools/list still exposes 13 canonical tools to Prover and includes get_verification_job schema.
    let list_reply = call_rpc(&service, &ada, "tools/list", json!({})).await;
    let tools = list_reply["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 13, "{list_reply}");
    let get_job_tool = tools
        .iter()
        .find(|t| t["name"] == "get_verification_job")
        .expect("get_verification_job listed");
    assert!(get_job_tool["description"]
        .as_str()
        .unwrap_or("")
        .contains("submission_id"));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn auto_close_settles_only_the_current_plan_and_keeps_the_original_receipt_key() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let op = "submit_refinement";
    for (number, node, closed) in [(81, "first", "easy"), (82, "second", "first")] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada", "Ada", 3).await;
        let id = reserve_job(&repo, number, op, node, node, "Ada", "Ada", 3, "sub", None).await;
        let job = repo.get_external_job(&id).await.unwrap().unwrap();
        let mut req = decomp_req(
            op,
            node,
            "Ada",
            "Ada",
            3,
            "sub",
            &[],
            &[],
            &job.request_digest,
        );
        req.glue_proof = "by trivial".into();
        let binding = r#"{"request_id":"inline"}"#;
        let payload = json!({"auto_close":[closed],"original":req});
        repo.replace_decomposition_plan(&job, "inline", binding, &payload.to_string(), NOW + 1.)
            .await
            .unwrap()
            .unwrap();
        let stale = repo
            .commit_decomposition_and_complete_job(&req, &id, "{}", None, NOW + 2.)
            .await
            .unwrap();
        assert!(stale.pending);
        // A second reconciler can report an enqueue error after the first
        // has already switched this same job to another formal request.
        let late = repo
            .complete_external_job(
                &id,
                &job.verifier_request_json,
                r#"{"ok":false,"execution_class":"ENV_FAULT"}"#,
                false,
                NOW + 3.,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(late.pending && late.result_json.is_none());
        assert_eq!(late.verifier_request_json, binding);
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(runs, 0);
        let settled = repo
            .commit_decomposition_and_complete_job(&req, &id, binding, None, NOW + 10.)
            .await
            .unwrap();
        assert!(!settled.pending);
        let status = query_status(
            &service,
            &prover_session("Ada"),
            sub_args(op, node, 3, "sub"),
        )
        .await;
        if node == "second" {
            assert_eq!(status["status"], "failed", "{status}");
            let state: String =
                sqlx::query_scalar("SELECT status FROM nodes WHERE node_id='second'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(state, "LEASED");
            continue;
        }
        assert_eq!(status["result"]["status"], "VERIFIED", "{status}");
        assert_eq!(status["result"]["children"], json!([]));
        let row: (String,String,i32,String,i64) = sqlx::query_as(
            "SELECT n.verified_body,s.outcome,t.merge_version,v.tier,(SELECT count(*) FROM nodes)
             FROM nodes n JOIN contribution_sessions s USING(node_id,task_id)
             JOIN tasks t USING(task_id) JOIN verifications v USING(node_id) WHERE n.node_id='first'"
        ).fetch_one(pool.pool()).await.unwrap();
        assert_eq!(
            row,
            ("by trivial".into(), "VERIFIED".into(), 1, "L1".into(), 1)
        );
    }
    pool.close().await;
    cleanup.finish().await;
}
