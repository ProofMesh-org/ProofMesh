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
        Ok(McpDecompositionOutcome::Committed(Box::new(outcome)))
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

#[tokio::test]
async fn refinement_keep_child_commits_leases_and_replays_without_duplicates() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();
    let shared_before: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    let args = refinement_args(json!("c1"));
    let first = call(&service, &session, "decompose_node", args.clone()).await;
    let payload = ok_payload(&first);
    assert_eq!(payload["status"], "DECOMPOSED", "{payload}");
    assert_eq!(payload["replayed"], false, "{payload}");
    assert_eq!(payload["kept_claim"]["node_id"], "c1", "{payload}");
    assert_eq!(payload["kept_claim"]["task_id"], "t", "{payload}");
    assert_eq!(payload["kept_claim"]["status"], "LEASED", "{payload}");
    assert_eq!(payload["kept_claim"]["claimed_by"], "Ada:1", "{payload}");
    assert_eq!(payload["kept_claim"]["lease_epoch"], 1, "{payload}");
    assert!(payload["keep_status"].is_null(), "{payload}");
    assert!(payload["keep_reason"].is_null(), "{payload}");

    // The parent is split, the retained child is leased to the submitting
    // agent, the sibling stays open, and the shared node's lease is untouched.
    let parent: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("DECOMPOSED".to_string(), None));
    let kept: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='c1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(kept.0, "LEASED");
    assert_eq!(kept.1.as_deref(), Some("Ada:1"));
    assert_eq!(kept.2, 1);
    assert!(kept.3.unwrap() > NOW);
    let sibling: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='c2'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(sibling, ("OPEN".to_string(), None));
    let shared_after: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);

    let session_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions \
         WHERE node_id='c1' AND member_key='Ada' AND agent_id='Ada:1' AND outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_count, 1);
    let receipt: (String, String, Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT operation, request_digest, kept_node_id, kept_epoch FROM submission_receipts",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(receipt.0, "submit_refinement");
    assert_eq!(receipt.1.len(), 64);
    assert_eq!(receipt.2.as_deref(), Some("c1"));
    assert_eq!(receipt.3, Some(1));

    let calls = runtime.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].auth.member_id.as_deref(), Some("Ada"));
    assert_eq!(calls[0].auth.primary_role.as_deref(), Some("prover"));
    assert_eq!(calls[0].commit_req.keep_child_id.as_deref(), Some("c1"));
    assert_eq!(calls[0].commit_req.keep_fallback, "rollback");
    assert_eq!(calls[0].commit_req.operation, "submit_refinement");
    assert_eq!(
        calls[0].commit_req.request_digest.as_deref(),
        Some(calls[0].request_digest.as_str())
    );
    let first_digest = calls[0].request_digest.clone();

    // Replay the same request through the canonical mode: digest, outcome, and
    // kept lease are unchanged.
    let replay = call(&service, &session, "decompose_node", args.clone()).await;
    let replay_payload = ok_payload(&replay);
    assert_eq!(replay_payload["replayed"], true, "{replay_payload}");
    assert_eq!(replay_payload["kept_claim"]["node_id"], "c1");
    assert_eq!(replay_payload["kept_claim"]["lease_epoch"], 1);
    let calls = runtime.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].request_digest, first_digest);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c1')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (4, 1, 1));
    let kept_epoch: (i32, i32) =
        sqlx::query_as("SELECT lease_epoch, (SELECT lease_epoch FROM nodes WHERE node_id='sh') FROM nodes WHERE node_id='c1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(kept_epoch, (1, 2));

    // `keep_child_id` participates in the canonical request digest: reusing the
    // same submission id with another retained child conflicts and mutates nothing.
    let mut changed = args.clone();
    changed["keep_child_id"] = json!("c2");
    let conflict = call(&service, &session, "decompose_node", changed).await;
    let message = error_text(&conflict);
    assert!(
        message.contains("submission_id already used with a different request digest"),
        "{message}"
    );
    let calls = runtime.calls();
    assert_eq!(calls.len(), 3);
    assert_ne!(calls[2].request_digest, first_digest);
    let counts_after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c2')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts_after, (4, 1, 0));
    let c2: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='c2'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(c2, ("OPEN".to_string(), None));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn refinement_keep_child_validation_rejects_before_verification() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();

    let mut cases: Vec<(Value, &str)> = vec![
        (json!({"keep_child_id": "sh"}), "child_specs"),
        (json!({"keep_child_id": "missing"}), "child_specs"),
        (json!({"keep_child_id": ""}), "keep_child_id"),
        (json!({"keep_child_id": 7}), "keep_child_id"),
        (
            json!({"keep_child_id": "c1", "keep_hole": "h"}),
            "keep_hole is only valid",
        ),
        (
            json!({"keep_child_id": "c1", "keep_fallback": "open"}),
            "keep_fallback",
        ),
        (json!({"keep_fallback": "open"}), "keep_fallback"),
        (json!({"keep_fallback": 7}), "keep_fallback"),
    ];
    cases.push((
        json!({"keep_child_id": "c1", "shared_child_ids": ["sh", "c1"]}),
        "shared_child_ids",
    ));

    for (patch, expected) in cases {
        let mut args = refinement_args(Value::Null);
        args.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let reply = call(&service, &session, "decompose_node", args.clone()).await;
        let message = error_text(&reply);
        assert!(
            message.contains(expected),
            "{args} => {message} (expected {expected})"
        );
        assert_eq!(
            runtime.call_count(),
            0,
            "{args} must be rejected before verification dispatch"
        );
    }

    // Skeleton mode keeps its existing keep_hole flow and rejects the
    // refinement-only field explicitly.
    let skeleton = json!({
        "mode": "skeleton",
        "node_id": "root",
        "agent_id": "Ada:1",
        "skeleton_proof": "have h : True := by sorry",
        "lease_epoch": 3,
        "submission_id": "skel-keep-1",
        "keep_child_id": "c1"
    });
    let reply = call(&service, &session, "decompose_node", skeleton).await;
    let message = error_text(&reply);
    assert!(message.contains("keep_child_id is only valid"), "{message}");
    assert_eq!(runtime.call_count(), 0);

    // None of the rejected calls changed the graph or issued a lease/receipt.
    let parent: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string())));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (2, 0));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn refinement_keep_child_rolls_back_on_quota_failure_then_plain_retry_succeeds() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    // Another active lease held by the same member makes the retained-child
    // lease exceed max_active_leases_per_member=1 after the parent is split.
    insert_leased(&pool, "t", "hold", "Ada:1", 1).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, Some(1));
    let session = prover_session();
    let shared_before: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    let args = refinement_args(json!("c1"));
    let failed = call(&service, &session, "decompose_node", args.clone()).await;
    let message = error_text(&failed);
    assert!(message.contains("LEASE_LIMIT_REACHED"), "{message}");
    assert_eq!(runtime.call_count(), 1);

    // Default rollback: the whole split is absent, the parent lease survives,
    // no kept lease was issued, and shared/other leases are unchanged.
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 3));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    let shared_after: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);
    let hold: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='hold'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(hold, ("LEASED".to_string(), Some("Ada:1".to_string()), 1));

    // Release the extra lease and retry without keep_child_id: the original
    // refinement behaviour (both children open, no kept_claim) is preserved.
    sqlx::query(
        "UPDATE nodes SET status='OPEN', claimed_by=NULL, lease_expires_at=NULL WHERE node_id='hold'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut plain = args.clone();
    plain.as_object_mut().unwrap().remove("keep_child_id");
    plain["submission_id"] = json!("ref-keep-2");
    let retried = call(&service, &session, "decompose_node", plain).await;
    let payload = ok_payload(&retried);
    assert_eq!(payload["status"], "DECOMPOSED", "{payload}");
    assert!(payload["kept_claim"].is_null(), "{payload}");
    assert_eq!(payload["replayed"], false, "{payload}");
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE status='LEASED'), \
         (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2') AND status='OPEN')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(rows, (1, 2));
    let calls = runtime.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].commit_req.keep_child_id, None);
    assert_eq!(calls[1].commit_req.keep_fallback, "rollback");
    assert_ne!(calls[0].request_digest, calls[1].request_digest);

    pool.close().await;
    cleanup.finish().await;
}

fn child(node_id: &str, difficulty: &str) -> ChildNodeSpec {
    let statement = match node_id {
        "c1" => "0 + 1 = 1",
        "c2" => "1 + 1 = 2",
        _ => "1 + 2 = 3",
    };
    ChildNodeSpec {
        node_id: node_id.into(),
        statement: statement.into(),
        difficulty: difficulty.into(),
        ..Default::default()
    }
}

fn data_request(
    task_root: &str,
    shared: &str,
    allowed_tiers: &[&str],
) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: task_root.into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(2),
        expected_version: Some(1),
        glue_proof: "True".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: vec![child("c1", "hard"), child("c2", "normal")],
        shared_child_ids: vec![shared.into()],
        keep_child_id: Some("c1".into()),
        keep_fallback: "rollback".into(),
        allowed_tiers: allowed_tiers.iter().map(|t| (*t).to_string()).collect(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some("data-ref-1".into()),
        request_digest: Some("a".repeat(64)),
        now: NOW,
    }
}

#[tokio::test]
async fn production_drain_fences_retained_children_after_receipt_replay() {
    #[derive(Debug)]
    struct Draining;
    impl pm_domain::ClaimDrain for Draining {
        fn active(&self) -> bool {
            true
        }
    }
    for mode in ["open", "no_keep", "replay"] {
        let Some((pool, cleanup)) = fixture().await else {
            return;
        };
        insert_task(&pool, "t").await;
        insert_leased(&pool, "t", "root", "Ada:1", 2).await;
        insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
        let repo = PgRepositories::new(pool.clone());
        let draining = repo.clone().with_claim_drain(Some(Arc::new(Draining)));
        let mut req = data_request("root", "sh", &[]);
        if mode == "replay" {
            let before = repo.commit_decomposition(&req).await.unwrap();
            assert!(before.kept_claim.is_some());
            let replay = draining.commit_decomposition(&req).await.unwrap();
            assert!(replay.replayed);
            // JSON receipt round-tripping may round an epoch by one f64 ULP.
            // Require the original identity and all other metadata unchanged.
            let original = before.kept_claim.unwrap();
            let mut kept = replay.kept_claim.unwrap();
            assert!((kept.lease_expires_at - original.lease_expires_at).abs() < 1e-6);
            let old_deadline = original.initial_activity_deadline_at.unwrap();
            assert!((kept.initial_activity_deadline_at.unwrap() - old_deadline).abs() < 1e-6);
            kept.lease_expires_at = original.lease_expires_at;
            kept.initial_activity_deadline_at = original.initial_activity_deadline_at;
            assert_eq!(kept, original);
        } else {
            let error = draining.commit_decomposition(&req).await.unwrap_err();
            assert!(error.to_string().contains("HOST_DRAINING"), "{error}");
            let parent: (String, i32, f64) = sqlx::query_as(
                "SELECT status,lease_epoch,lease_expires_at FROM nodes WHERE node_id='root'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(parent, ("LEASED".into(), 2, EXPIRY));
            if mode == "open" {
                req.operation = "submit_skeleton".into();
                req.shared_child_ids.clear();
                req.keep_fallback = "open".into();
            } else {
                req.keep_child_id = None;
            }
            let outcome = draining.commit_decomposition(&req).await.unwrap();
            assert!(outcome.kept_claim.is_none());
            if mode == "open" {
                assert_eq!(outcome.keep_status.as_deref(), Some("OPEN"));
                assert_eq!(outcome.keep_reason.as_deref(), Some("HOST_DRAINING"));
            }
            let idle: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')
                 AND status='OPEN' AND lease_epoch=0 AND claimed_by IS NULL",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(idle, 2);
            assert!(draining.commit_decomposition(&req).await.unwrap().replayed);
        }
        pool.close().await;
        cleanup.finish().await;
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_child_tier_rollback_and_receipt_replay() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    sqlx::query("UPDATE nodes SET min_tier='A' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let shared_before: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    // The hard child inherits root's A min tier, which is not in allowed_tiers:
    // the default rollback aborts with a refinement-specific message and leaves
    // the parent, shared node, and receipt set untouched.
    let rejected = data_request("root", "sh", &["S"]);
    let err = repo
        .commit_decomposition(&rejected)
        .await
        .expect_err("tier mismatch must roll back the refinement");
    let message = err.to_string();
    assert!(message.contains("KEEP_TIER_CHANGED"), "{message}");
    assert!(message.contains("refinement rolled back"), "{message}");
    assert!(message.contains("retry without keep_child_id"), "{message}");
    assert!(!message.contains("keep_fallback=open"), "{message}");
    assert!(!message.contains("keep_hole"), "{message}");
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));

    // Without the tier restriction the same request commits atomically and
    // records the kept node/epoch on the receipt.
    let accepted = data_request("root", "sh", &[]);
    let outcome = repo
        .commit_decomposition(&accepted)
        .await
        .expect("refinement keep_child_id commits");
    let kept = outcome.kept_claim.as_ref().expect("kept claim leased");
    assert_eq!(kept.node_id, "c1");
    assert_eq!(kept.claimed_by, "Ada:1");
    assert_eq!(kept.lease_epoch, 1);
    assert_eq!(outcome.keep_status, None);
    let receipt: (String, Option<String>, Option<i32>) =
        sqlx::query_as("SELECT request_digest, kept_node_id, kept_epoch FROM submission_receipts")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(receipt.0, "a".repeat(64));
    assert_eq!(receipt.1.as_deref(), Some("c1"));
    assert_eq!(receipt.2, Some(1));
    let shared_after: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);

    // Replaying the identical request returns the stored receipt with
    // `replayed=true` and creates neither nodes nor another retained lease.
    let replayed = repo
        .commit_decomposition(&accepted)
        .await
        .expect("identical refinement request replays");
    assert!(replayed.replayed);
    assert_eq!(
        replayed.kept_claim.as_ref().map(|c| c.node_id.as_str()),
        Some("c1")
    );
    assert_eq!(replayed.kept_claim.as_ref().map(|c| c.lease_epoch), Some(1));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c1')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (4, 1, 1));
    let kept_epoch: (i32, Option<String>) =
        sqlx::query_as("SELECT lease_epoch, claimed_by FROM nodes WHERE node_id='c1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(kept_epoch, (1, Some("Ada:1".into())));

    pool.close().await;
    cleanup.finish().await;
}

fn ordinary_claim(node_id: &str) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node_id.into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_ttl_seconds: 600.0,
        now: NOW,
        ..Default::default()
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_rechecks_task_and_new_sibling_before_leasing() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,parent_node_id) VALUES
         ('root','t','2 + 2 = 4','[]','OPEN',NULL),
         ('sh','t','2 < 3','[]','DECOMPOSED',NULL),
         ('leaf','t','3 < 4','[]','VERIFIED','sh')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let lease = repo
        .claim_node(&ordinary_claim("root"), &|_| false)
        .await
        .unwrap();
    let mut req = data_request("root", "sh", &[]);
    req.lease_epoch = Some(lease.lease_epoch);
    req.keep_child_id = Some("c2".into());

    for (status, enabled, dependency, reason) in [
        ("ACTIVE", 0, "leaf", "TASK_DISPATCH_DISABLED"),
        ("ARCHIVED", 1, "leaf", "TASK_DISPATCH_DISABLED"),
        ("ACTIVE", 1, "c1", "DEPENDENCIES_NOT_READY"),
    ] {
        sqlx::query("UPDATE tasks SET status=$1, dispatch_enabled=$2 WHERE task_id='t'")
            .bind(status)
            .bind(enabled)
            .execute(pool.pool())
            .await
            .unwrap();
        req.children[1].depends_on = vec![dependency.into()];
        let err = repo.commit_decomposition(&req).await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        let unchanged: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
                    WHERE n.node_id='root' AND n.status='LEASED' AND n.claimed_by='Ada:1'
                    AND n.lease_epoch=$1 AND s.outcome='ACTIVE' AND s.ended_at IS NULL)
             AND NOT EXISTS(SELECT 1 FROM nodes WHERE node_id IN ('c1','c2'))
             AND NOT EXISTS(SELECT 1 FROM node_edges)
             AND NOT EXISTS(SELECT 1 FROM submission_receipts)",
        )
        .bind(lease.lease_epoch)
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(unchanged, "partial commit on {reason}");
    }

    req.children[1].depends_on = vec!["leaf".into(), "sh".into()];
    let kept = repo
        .commit_decomposition(&req)
        .await
        .unwrap()
        .kept_claim
        .unwrap();
    assert_eq!(kept.node_id, "c2");
    assert_eq!(kept.status, "LEASED");
    assert_eq!(kept.depends_on, req.children[1].depends_on);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn data_layer_skeleton_open_fallback_leaves_no_lease_until_ordinary_claim_is_eligible() {
    for (paused, reason, ordinary_reason) in [
        (true, "TASK_DISPATCH_DISABLED", "task dispatch is disabled"),
        (
            false,
            "DEPENDENCIES_NOT_READY",
            "node dependencies are not yet",
        ),
    ] {
        let Some((pool, cleanup)) = fixture().await else {
            return;
        };
        insert_task(&pool, "t").await;
        insert_leased(&pool, "t", "root", "Ada:1", 2).await;
        insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
        let repo = PgRepositories::new(pool.clone());
        let mut req = data_request("root", "sh", &[]);
        req.operation = "submit_skeleton".into();
        req.shared_child_ids.clear();
        if paused {
            sqlx::query("UPDATE tasks SET dispatch_enabled=0 WHERE task_id='t'")
                .execute(pool.pool())
                .await
                .unwrap();
        } else {
            // A skeleton hole may select only the parent's declared dependencies.
            sqlx::query(r#"UPDATE nodes SET depends_on='["sh"]' WHERE node_id='root'"#)
                .execute(pool.pool())
                .await
                .unwrap();
            req.children[0].depends_on.push("sh".into());
        }
        let err = repo.commit_decomposition(&req).await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        req.keep_fallback = "open".into();
        let outcome = repo.commit_decomposition(&req).await.unwrap();
        assert!(outcome.kept_claim.is_none());
        assert_eq!(outcome.keep_status.as_deref(), Some("OPEN"));
        assert_eq!(outcome.keep_reason.as_deref(), Some(reason));
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id='c1' AND status='OPEN'
                    AND claimed_by IS NULL AND lease_epoch=0 AND lease_expires_at IS NULL)
             AND NOT EXISTS(SELECT 1 FROM contribution_sessions WHERE node_id='c1')
             AND EXISTS(SELECT 1 FROM submission_receipts WHERE kept_node_id IS NULL AND kept_epoch IS NULL)",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(open, "unexpected retained lease on {reason}");
        let claim = ordinary_claim("c1");
        let err = repo.claim_node(&claim, &|_| false).await.unwrap_err();
        assert!(err.to_string().contains(ordinary_reason), "{err}");

        sqlx::query(if paused {
            "UPDATE tasks SET dispatch_enabled=1 WHERE task_id='t'"
        } else {
            "UPDATE nodes SET status='VERIFIED',claimed_by=NULL,lease_expires_at=NULL WHERE node_id='sh'"
        })
        .execute(pool.pool())
        .await
        .unwrap();
        let replay = repo.commit_decomposition(&req).await.unwrap();
        assert!(replay.replayed && replay.kept_claim.is_none());
        assert_eq!(replay.keep_reason.as_deref(), Some(reason));
        let lease = repo.claim_node(&claim, &|_| false).await.unwrap();
        assert_eq!(lease.lease_epoch, 1);
        pool.close().await;
        cleanup.finish().await;
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_child_rejects_shared_child_reference() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    let repo = PgRepositories::new(pool.clone());
    let mut req = data_request("root", "sh", &[]);
    req.keep_child_id = Some("sh".into());
    let err = repo
        .commit_decomposition(&req)
        .await
        .expect_err("a shared child cannot be retained as a new child lease");
    assert!(
        err.to_string()
            .contains("keep_child_id must name a newly created child, not a shared child"),
        "{err}"
    );
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM nodes WHERE node_id='sh' AND status='LEASED' AND claimed_by='Bob:1' AND lease_epoch=5)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 1));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn data_layer_keep_fallback_fails_closed_and_skeleton_open_still_works() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    let repo = PgRepositories::new(pool.clone());

    for (fallback, operation) in [
        ("bogus", "submit_refinement"),
        ("open", "submit_refinement"),
    ] {
        let mut req = data_request("root", "sh", &[]);
        req.operation = operation.into();
        req.keep_fallback = fallback.into();
        let err = repo
            .commit_decomposition(&req)
            .await
            .expect_err("an illegal keep_fallback must fail closed");
        assert!(err.to_string().contains("invalid keep_fallback"), "{err}");
        let parent: (String, Option<String>, i32) = sqlx::query_as(
            "SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
             (SELECT count(*) FROM submission_receipts), \
             (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
    }

    // The legal skeleton fallback=open path is unchanged.
    let mut skeleton = data_request("root", "sh", &[]);
    skeleton.operation = "submit_skeleton".into();
    skeleton.keep_fallback = "open".into();
    skeleton.submission_id = Some("data-skel-1".into());
    let outcome = repo
        .commit_decomposition(&skeleton)
        .await
        .expect("legal skeleton keep_fallback=open still commits");
    let kept = outcome.kept_claim.as_ref().expect("kept claim leased");
    assert_eq!(kept.node_id, "c1");
    assert_eq!(kept.claimed_by, "Ada:1");
    assert_eq!(outcome.keep_status, None);

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn refinement_keep_child_submission_key_lookup_returns_receipt_read_only() {
    type NodeLeaseRow = (String, String, Option<String>, Option<f64>, i32, i32);
    type ReceiptRow = (
        String,
        String,
        String,
        String,
        i32,
        String,
        String,
        String,
        Option<String>,
        Option<i32>,
    );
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

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();

    // Full submission path: canonical decompose_node(mode="refinement") with
    // children c1/c2, shared sh, keep_child_id=c1, parent lease_epoch=3.
    let submission_id = "ref-keep-joint-1114";
    let mut submit_args = refinement_args(json!("c1"));
    submit_args["submission_id"] = json!(submission_id);
    let submit = call(&service, &session, "decompose_node", submit_args).await;
    let submit_payload = ok_payload(&submit);
    assert_eq!(submit_payload["status"], "DECOMPOSED", "{submit_payload}");
    assert_eq!(submit_payload["replayed"], false, "{submit_payload}");
    assert_eq!(submit_payload["kept_claim"]["node_id"], "c1");
    assert_eq!(submit_payload["kept_claim"]["lease_epoch"], 1);
    assert_eq!(runtime.call_count(), 1);
    assert_eq!(runtime.poll_call_count(), 0);

    // CommitRuntime dispatches synchronously through PgRepositories::commit_decomposition
    // and never inserts external_verification_jobs rows: only submission_receipts
    // records this commit, and lookup must succeed from the receipt alone.
    let jobs_before: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs_before, 0, "CommitRuntime creates no external job row");

    // Read-only query by the original six-field receipt key
    // (operation, member_id, agent_id, node_id, lease_epoch, submission_id):
    // member_id="Ada" comes from prover_session, and agent_id must explicitly be
    // the original "Ada:1" (omitting it would default to member_id "Ada").
    // No job_id, keep_child_id, child_specs, or glue_proof is sent.
    let query_args = json!({
        "operation": "submit_refinement",
        "node_id": "root",
        "lease_epoch": 3,
        "submission_id": submission_id,
        "agent_id": "Ada:1"
    });
    let query_obj = query_args.as_object().unwrap();
    assert_eq!(query_obj.len(), 5);
    for absent in [
        "job_id",
        "keep_child_id",
        "child_specs",
        "glue_proof",
        "shared_child_ids",
        "mode",
    ] {
        assert!(
            !query_obj.contains_key(absent),
            "unexpected {absent} in query"
        );
    }

    // Pre-lookup graph/lease/receipt/session baseline captured after commit.
    let nodes_before: Vec<NodeLeaseRow> = sqlx::query_as(
        "SELECT node_id, status, claimed_by, lease_expires_at, lease_epoch, version \
         FROM nodes WHERE node_id IN ('root','c1','c2','sh') ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(nodes_before.len(), 4);
    let receipts_before: Vec<ReceiptRow> = sqlx::query_as(
        "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
         request_digest, result_json, kept_node_id, kept_epoch \
         FROM submission_receipts ORDER BY submission_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let sessions_before: Vec<SessionRow> = sqlx::query_as(
        "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, \
         ended_at, started_at, last_activity_at, outcome \
         FROM contribution_sessions ORDER BY session_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let receipt_count_before: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let session_count_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM contribution_sessions")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(receipt_count_before, 1);
    assert_eq!(receipts_before.len(), 1);
    assert_eq!(session_count_before, sessions_before.len() as i64);
    assert_eq!(runtime.call_count(), 1);
    assert_eq!(runtime.poll_call_count(), 0);

    // Issue the MCP tools/call directly so both JSON-RPC `error` and tool
    // `isError` are checked explicitly.
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "get_verification_job", "arguments": query_args}
    });
    let McpOutcome::Reply(response) = service.dispatch(&session, &request, NOW).await else {
        panic!("expected MCP reply");
    };
    assert!(
        response.get("error").is_none(),
        "unexpected RPC error: {response}"
    );
    let reply = &response["result"];
    assert_eq!(reply["isError"], false, "{reply}");
    let view: Value = serde_json::from_str(
        reply["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON");

    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(view["pending"], false, "{view}");
    assert!(view["job_id"].is_null(), "{view}");

    // Keys echoed only by read_submission_status (#1114/#870 path), proving the
    // submission_id branch handled the call and never fell back to legacy
    // required job_id handling (which would fail `job_id is required` as isError).
    assert_eq!(view["operation"], "submit_refinement", "{view}");
    assert_eq!(view["node_id"], "root", "{view}");
    assert_eq!(view["lease_epoch"], 3, "{view}");
    assert_eq!(view["submission_id"], submission_id, "{view}");
    assert_eq!(view["agent_id"], "Ada:1", "{view}");

    // child_node_ids lists only newly created children, never the shared node.
    let child_ids: Vec<&str> = view["child_node_ids"]
        .as_array()
        .expect("child_node_ids array")
        .iter()
        .map(|v| v.as_str().expect("child node id string"))
        .collect();
    assert_eq!(child_ids.len(), 2, "{view}");
    assert!(child_ids.contains(&"c1"), "{view}");
    assert!(child_ids.contains(&"c2"), "{view}");
    assert!(!child_ids.contains(&"sh"), "{view}");

    // result is the stored receipt payload (CommitDecompositionOutcome JSON).
    let result = &view["result"];
    assert_eq!(result["status"], "DECOMPOSED", "{result}");
    assert_eq!(result["lease_epoch"], 3, "{result}");
    assert_eq!(result["node_id"], "root", "{result}");
    let result_children: Vec<&str> = result["children"]
        .as_array()
        .expect("result.children array")
        .iter()
        .map(|c| c["node_id"].as_str().expect("child node_id string"))
        .collect();
    assert_eq!(result_children.len(), 2, "{result}");
    assert!(result_children.contains(&"c1"), "{result}");
    assert!(result_children.contains(&"c2"), "{result}");
    let shared_ids: Vec<&str> = result["shared_child_ids"]
        .as_array()
        .expect("result.shared_child_ids array")
        .iter()
        .map(|v| v.as_str().expect("shared child id string"))
        .collect();
    assert!(shared_ids.contains(&"sh"), "{result}");
    assert_eq!(result["kept_claim"]["node_id"], "c1", "{result}");
    assert_eq!(result["kept_claim"]["lease_epoch"], 1, "{result}");
    assert!(
        result.get("ok").is_none(),
        "receipt result must not contain job-level `ok`: {result}"
    );
    assert_eq!(result, &submit_payload, "{result}");

    // Zero side effects from the read-only lookup.
    let nodes_after: Vec<NodeLeaseRow> = sqlx::query_as(
        "SELECT node_id, status, claimed_by, lease_expires_at, lease_epoch, version \
         FROM nodes WHERE node_id IN ('root','c1','c2','sh') ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        nodes_after, nodes_before,
        "node leases/status/epochs changed"
    );

    let receipts_after: Vec<ReceiptRow> = sqlx::query_as(
        "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
         request_digest, result_json, kept_node_id, kept_epoch \
         FROM submission_receipts ORDER BY submission_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let sessions_after: Vec<SessionRow> = sqlx::query_as(
        "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, \
         ended_at, started_at, last_activity_at, outcome \
         FROM contribution_sessions ORDER BY session_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let receipt_count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let session_count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM contribution_sessions")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(receipt_count_after, receipt_count_before);
    assert_eq!(receipts_after, receipts_before);
    assert_eq!(session_count_after, session_count_before);
    assert_eq!(sessions_after, sessions_before);

    let jobs_after: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs_after, jobs_before);
    assert_eq!(jobs_after, 0);
    assert_eq!(
        runtime.call_count(),
        1,
        "read-only lookup must not dispatch decomposition"
    );
    assert_eq!(
        runtime.poll_call_count(),
        0,
        "read-only lookup must never call poll_mcp_job"
    );

    pool.close().await;
    cleanup.finish().await;
}

// Opt-in integration with an isolated local unified verifier and its Lean worker.
#[tokio::test]
#[ignore = "requires PostgreSQL 16 and a local lean436 verifier"]
async fn auto_close_through_mcp_and_lean() {
    use pm_service::verifier::{
        ExternalVerifierBridge, ExternalVerifierConfig, HttpExternalVerifier, TrustedVerifierConfig,
    };
    let (pool, cleanup) = fixture().await.unwrap();
    let api = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: std::env::var("PM_VERIFY_URL").unwrap(),
            submit_token: std::env::var("PM_VERIFY_SUBMIT_TOKEN").unwrap(),
            receipt_key: std::env::var("PM_VERIFY_RECEIPT_KEY").unwrap(),
            fallback_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: std::time::Duration::from_secs(1),
    })
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(api));
    let mut config = McpConfig::default().with_external_verifier(Arc::new(bridge));
    config.native_decomposition = true;
    let service = McpService::new(repo, config);
    let session = prover_session();
    for (node, mut args, status, remaining) in [
        (
            "root",
            json!({
                "mode":"skeleton", "keep_hole":"h",
                "skeleton_proof":"by\n  have h : (4 = 2 + 2) ∧ True := by sorry\n  exact h.1.symm"
            }),
            "VERIFIED",
            0,
        ),
        (
            "named",
            json!({
                "mode":"refinement", "glue_proof":"by intro n; exact (allNat n).symm",
                "child_specs":[{"node_id":"conj","statement":"True ∧ True"},{"node_id":"allNat","statement":"∀ n : Nat, n + 0 = n"}]
            }),
            "VERIFIED",
            0,
        ),
        (
            "partial",
            json!({
                "mode":"refinement", "keep_child_id":"easy", "glue_proof":"by decide",
                "child_specs":[{"node_id":"easy","statement":"True ∧ True"},{"node_id":"hard","difficulty":"chore","statement":"∀ a b : Nat, a * b = b * a"}]
            }),
            "DECOMPOSED",
            1,
        ),
        // Both standalone drafts pass, but the generated helper collides
        // with an author declaration. Only the original glue can pass L1.
        (
            "fallback",
            json!({
                "mode":"refinement", "glue_proof":"by decide",
                "helpers":"theorem autoClosed'612d31 : True := by trivial",
                "child_specs":[{"node_id":"a-1","statement":"True ∧ True"},{"node_id":"a:2","statement":"1 + 1 = 2"}]
            }),
            "DECOMPOSED",
            2,
        ),
        (
            "punctuated",
            json!({
                "mode":"refinement", "keep_child_id":"child-1",
                "glue_proof":"by have _ := child_slot; have _ := child_10; rw [child_1]; decide",
                "child_specs":[
                    {"node_id":"child-1","statement":"4 = 3 + 1"},
                    {"node_id":"child:slot","statement":"True ∧ True"},
                    {"node_id":"child-10","statement":"∀ a b : Nat, a * b = b * a","difficulty":"chore"}
                ]
            }),
            "DECOMPOSED",
            1,
        ),
    ] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada:1", 3).await;
        sqlx::query("UPDATE tasks SET imports='[\"Init\"]' WHERE task_id=$1")
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
        if node == "named" {
            sqlx::query(
                "UPDATE nodes SET statement='theorem demo (n : Nat) : n = n + 0' WHERE node_id=$1",
            )
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        args["node_id"] = json!(node);
        args["agent_id"] = json!("Ada:1");
        args["lease_epoch"] = json!(3);
        args["submission_id"] = json!(format!("auto-{node}"));
        let started = std::time::Instant::now();
        let result = ok_payload(&call(&service, &session, "decompose_node", args.clone()).await);
        eprintln!("{node} {:?} {result}", started.elapsed());
        assert_eq!(result["status"], status);
        assert_eq!(result["children"].as_array().unwrap().len(), remaining);
        assert!(result["kept_claim"].is_null());
        let replay = ok_payload(&call(&service, &session, "decompose_node", args).await);
        assert_eq!(replay["replayed"], true);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE task_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(count, remaining as i64 + 1);
        if remaining == 1 {
            let survivor = if node == "punctuated" {
                "child-10"
            } else {
                "hard"
            };
            let difficulty: String =
                sqlx::query_scalar("SELECT difficulty FROM nodes WHERE task_id=$1 AND node_id=$2")
                    .bind(node)
                    .bind(survivor)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(difficulty, "normal");
        } else if remaining == 0 {
            let contributor: String =
                sqlx::query_scalar("SELECT contributor FROM nodes WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(contributor, "Ada:1");
        }
    }
    pool.close().await;
    cleanup.finish().await;
}
