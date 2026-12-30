//! Issue #1166: PostgreSQL 16 integration tests for `ExternalVerifierBridge`
//! (`pm-service/src/verifier/reconciler.rs`) and `deliver_proof` against real
//! `PgRepositories`, real `claim_node` leases, and a recording trusted API.

use async_trait::async_trait;
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ClaimNodeRequest, CommitVerifiedProofRequest, DomainError, ExternalVerificationJobRecord,
};
use pm_service::auth::AuthContext;
use pm_service::mcp::{submission_payload_digest, McpConfig, McpOutcome, McpService, McpSession};
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, ExternalVerifierRuntime, McpProofDispatchInput,
    TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "pg_external_verifier_bridge/preemption.rs"]
mod preemption;
#[path = "pg_external_verifier_bridge/quota.rs"]
mod quota;
#[path = "pg_external_verifier_bridge/runner.rs"]
mod runner;
#[path = "pg_external_verifier_bridge/settlement.rs"]
mod settlement;

const T0: f64 = 1_700_500_000.0;

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture(max_connections: u32) -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_br_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections,
        acquire_timeout: Duration::from_secs(15),
        statement_timeout: Some(Duration::from_secs(30)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

#[derive(Clone)]
struct RecordingTrustedApi {
    enqueued: Arc<Mutex<Vec<VerifierLeanPayload>>>,
    poll_result: Arc<Mutex<TrustedJobStatus>>,
    reject_enqueue: Arc<AtomicBool>,
    fail_enqueue: Arc<AtomicBool>,
    lost_ack: Arc<AtomicBool>,
    poll_calls: Arc<AtomicUsize>,
    poll_delay: Duration,
}

impl RecordingTrustedApi {
    fn new() -> Self {
        Self {
            enqueued: Arc::new(Mutex::new(Vec::new())),
            poll_result: Arc::new(Mutex::new(TrustedJobStatus::Pending {
                state: "queued".into(),
            })),
            reject_enqueue: Arc::new(AtomicBool::new(false)),
            fail_enqueue: Arc::new(AtomicBool::new(false)),
            lost_ack: Arc::new(AtomicBool::new(false)),
            poll_calls: Arc::new(AtomicUsize::new(0)),
            poll_delay: Duration::ZERO,
        }
    }

    fn enqueue_count(&self) -> usize {
        self.enqueued.lock().unwrap().len()
    }

    fn set_completed(&self, outcome: &str, verified: bool, failure_class: Option<&str>) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::Completed {
            outcome: outcome.into(),
            trusted: true,
            failure_class: failure_class.map(str::to_string),
            verified,
            receipt_json: json!({"worker_id": "w-test-1", "detail": "recorded verdict"}),
        };
    }

    fn set_draft_completed(&self, outcome: &str, failure_class: Option<&str>, detail: &str) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::DraftCompleted {
            outcome: outcome.into(),
            failure_class: failure_class.map(str::to_string),
            detail: Some(detail.into()),
            worker_id: Some("w-draft-1".into()),
            peak_rss_mb: None,
        };
    }
}

#[async_trait]
impl ExternalVerifierApi for RecordingTrustedApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "env-test-1"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if self.reject_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::BadRequest("rejected".into()));
        }
        if self.fail_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        let req_id = payload.request.request_id.clone();
        self.enqueued.lock().unwrap().push(payload.clone());
        if self.lost_ack.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("response lost".into()));
        }
        Ok(req_id)
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "non-lean enqueue not expected".into(),
        ))
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.poll_calls.fetch_add(1, Ordering::SeqCst);
        if self.lost_ack.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("status unavailable".into()));
        }
        if !self.poll_delay.is_zero() {
            tokio::time::sleep(self.poll_delay).await;
        }
        if !self
            .enqueued
            .lock()
            .unwrap()
            .iter()
            .any(|payload| payload.request.request_id == request.request_id)
        {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        Ok(self.poll_result.lock().unwrap().clone())
    }
}

struct BridgeRig {
    pool: PgPoolHandle,
    repo: PgRepositories,
    api: RecordingTrustedApi,
    bridge: Arc<ExternalVerifierBridge<PgRepositories>>,
    cleanup: Cleanup,
}

async fn rig() -> Option<BridgeRig> {
    rig_with_connections(8).await
}

async fn rig_with_connections(max_connections: u32) -> Option<BridgeRig> {
    let (pool, repo, cleanup) = fixture(max_connections).await?;
    let api = RecordingTrustedApi::new();
    let bridge = Arc::new(ExternalVerifierBridge::new(
        repo.clone(),
        Arc::new(api.clone()),
    ));
    Some(BridgeRig {
        pool,
        repo,
        api,
        bridge,
        cleanup,
    })
}

impl BridgeRig {
    async fn finish(self) {
        self.cleanup.finish().await;
    }

    async fn task(&self, task_id: &str) {
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
             VALUES ($1, 'Demo', 'theorem t : True', '[\"Mathlib\"]', '[\"Mathlib\"]', 'lean')",
        )
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn open_node(&self, task_id: &str, node_id: &str) {
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status)
             VALUES ($1, $2, 'theorem t : True', '[\"Mathlib\"]', 'normal', 'OPEN')",
        )
        .bind(node_id)
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn claim(
        &self,
        node_id: &str,
        agent_id: &str,
        member_key: &str,
        now: f64,
        ttl: f64,
    ) -> pm_domain::ClaimedNodeLease {
        self.repo
            .claim_node(
                &ClaimNodeRequest {
                    node_id: node_id.into(),
                    agent_id: agent_id.into(),
                    member_key: member_key.into(),
                    model_id: "test-model".into(),
                    model_family: "test".into(),
                    harness: "cli".into(),
                    harness_version: "1".into(),
                    lease_ttl_seconds: ttl,
                    initial_activity_ttl_seconds: ttl,
                    now,
                    ..Default::default()
                },
                &|_| false,
            )
            .await
            .unwrap()
    }

    async fn lease_activity(&self, node_id: &str) -> (f64, Option<f64>, f64, f64) {
        sqlx::query_as(
            "SELECT n.lease_expires_at, n.initial_activity_deadline_at, s.last_activity_at, s.active_seconds
             FROM nodes n JOIN contribution_sessions s USING (node_id, lease_epoch)
             WHERE n.node_id = $1 AND s.outcome = 'ACTIVE'",
        )
        .bind(node_id)
        .fetch_one(self.pool.pool())
        .await
        .unwrap()
    }

    async fn verify_attempts_used(&self, node_id: &str) -> i32 {
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    async fn settle_job(&self, job_id: &str, result: &str, now: f64) {
        let job = self.repo.get_external_job(job_id).await.unwrap().unwrap();
        let settled = self
            .repo
            .complete_external_job(job_id, &job.verifier_request_json, result, false, now)
            .await
            .unwrap()
            .unwrap();
        assert!(!settled.pending);
        assert_eq!(settled.result_json.as_deref(), Some(result));
    }

    async fn job_count_for_node(&self, node_id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    fn mcp_service(&self) -> McpService<PgRepositories> {
        McpService::new(
            self.repo.clone(),
            McpConfig::default().with_external_verifier(self.bridge.clone()),
        )
    }
}

fn prover_session(member: &str, agent_suffix: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        roles: BTreeSet::from(["prover".to_string()]),
        primary_role: Some("prover".into()),
        agent_id: Some(format!("{member}:{agent_suffix}")),
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn mcp_submit_args(
    node_id: &str,
    agent_id: &str,
    proof_body: &str,
    lease_epoch: Option<i32>,
    submission_id: Option<&str>,
) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("node_id".into(), json!(node_id));
    m.insert("agent_id".into(), json!(agent_id));
    m.insert("proof_body".into(), json!(proof_body));
    m.insert("helpers".into(), json!(""));
    if let Some(ep) = lease_epoch {
        m.insert("lease_epoch".into(), json!(ep));
    }
    if let Some(sid) = submission_id {
        m.insert("submission_id".into(), json!(sid));
    }
    Value::Object(m)
}

async fn mcp_call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    tool: &str,
    args: Value,
    now: f64,
) -> Value {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    });
    match service.dispatch(session, &msg, now).await {
        McpOutcome::Reply(v) => v,
        McpOutcome::NotificationAccepted => panic!("expected JSON-RPC reply"),
    }
}

fn assert_tool_error_text(reply: &Value) -> String {
    assert!(
        reply.get("error").is_none(),
        "expected tool error reply, got {reply}"
    );
    assert_eq!(
        reply["result"]["isError"], true,
        "expected isError=true, got {reply}"
    );
    reply["result"]["content"][0]["text"]
        .as_str()
        .expect("error text")
        .to_string()
}

fn assert_tool_ok_json(reply: &Value) -> Value {
    assert!(
        reply.get("error").is_none(),
        "unexpected RPC error: {reply}"
    );
    assert_eq!(
        reply["result"]["isError"], false,
        "expected isError=false, got {reply}"
    );
    serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON")
}

#[allow(clippy::too_many_arguments)]
fn mcp_dispatch_input(
    node_id: &str,
    proof_body: &str,
    agent_id: &str,
    member_id: &str,
    epoch: Option<i32>,
    sub_id: Option<&str>,
    explicit: bool,
    now: f64,
) -> McpProofDispatchInput {
    let payload = json!({
        "proof_body": proof_body,
        "helpers": "",
        "imports": ["Mathlib"],
        "tokens": [10, 20, 30]
    });
    let digest = submission_payload_digest(&payload);
    McpProofDispatchInput {
        operation: "submit_proof".into(),
        node_id: node_id.into(),
        proof_body: proof_body.into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        agent_id: agent_id.into(),
        member_id: member_id.into(),
        authenticated_member: Some(member_id.into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: epoch,
        submission_id: sub_id.map(str::to_string),
        explicit_submission: explicit,
        request_digest: digest,
        payload_json: payload.to_string(),
        lease_ttl_seconds: 1800.0,
        now,
    }
}

fn commit_req_for_job(job: &ExternalVerificationJobRecord, now: f64) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: job.node_id.clone(),
        agent_id: job.agent_id.clone(),
        member_key: job.member_id.clone(),
        lease_epoch: job.lease_epoch,
        expected_version: job.node_version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 30,
        submission_id: job.explicit_submission.then(|| job.submission_id.clone()),
        request_digest: job.explicit_submission.then(|| job.request_digest.clone()),
        now,
    }
}

// ---------------------------------------------------------------------------
// P0-1: stale epoch / expired lease / old claimant submit_proof receipts cannot
// overwrite Bob's newer lease.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn stale_epoch_bridge_receipt_settles_lease_conflict_without_overwriting_new_lease() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-br-old").await;
    r.open_node("t-br-old", "n1").await;

    let l1 = r.claim("n1", "Ada:1", "Ada", T0, 30.0).await;
    assert_eq!(l1.lease_epoch, 1);
    assert_eq!(l1.lease_expires_at, T0 + 30.0);

    // Dispatch an explicit submit_proof job via MCP through real bridge -> reserve -> enqueue.
    let service = r.mcp_service();
    let ada_session = prover_session("Ada", "1");
    let args1 = mcp_submit_args(
        "n1",
        "Ada:1",
        "by trivial",
        Some(l1.lease_epoch),
        Some("old-sub"),
    );
    let payload1 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada_session, "submit_proof", args1, T0 + 5.0).await,
    );
    assert_eq!(payload1["status"], "QUEUED");
    assert_eq!(payload1["pending"], true);
    assert_eq!(payload1["lease_epoch"], l1.lease_epoch);
    assert_eq!(r.api.enqueue_count(), 1);
    let old_job_id = payload1["job_id"].as_str().unwrap().to_string();
    let stored_old = r.repo.get_external_job(&old_job_id).await.unwrap().unwrap();
    assert!(!stored_old.verifier_request_id.starts_with("pending-"));

    // Model supersession by a planner before a new lease. Expiry alone
    // no longer entitles Bob to take the node while a final is pending.
    supersede(&r, "n1").await;
    let extended_expiry = l1.lease_expires_at.max(stored_old.created_at + 1800.0);
    let reclaim_now = extended_expiry + 5.0;
    let l2 = r.claim("n1", "Bob:2", "Bob", reclaim_now, 60.0).await;
    assert_eq!(l2.lease_epoch, l1.lease_epoch + 1);
    assert_eq!(l2.lease_expires_at, reclaim_now + 60.0);

    let ada_session_before: (String, Option<f64>) = sqlx::query_as(
        "SELECT outcome, ended_at FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    ).bind(l1.lease_epoch).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(ada_session_before.0, "FORCE_RELEASED");

    // External verifier returns verified=true Completed -> bridge reconcile -> commit_and_complete_job.
    r.api.set_completed("passed", true, None);
    let polled = r
        .bridge
        .poll_mcp_job(&old_job_id, reclaim_now + 9.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!polled.pending);
    assert_eq!(polled.status, "DONE");
    let result: Value = serde_json::from_str(polled.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["execution_class"], "LEASE_CONFLICT", "{result}");
    assert_eq!(result["retryable"], false, "{result}");
    assert_eq!(result["verified"], false);

    // Node stays Bob's LEASED lease, epoch e2, verified_body untouched, expiry unchanged.
    let node_row: (String, Option<String>, i32, Option<String>, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, verified_body, lease_expires_at FROM nodes WHERE node_id = 'n1'",
    ).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(
        node_row,
        (
            "LEASED".into(),
            Some("Bob:2".into()),
            l2.lease_epoch,
            None,
            Some(l2.lease_expires_at)
        )
    );

    // No submission_receipts row written for Ada's stale job.
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'n1'")
            .fetch_one(r.pool.pool())
            .await
            .unwrap();
    assert_eq!(receipts, 0);

    // Bob's session is still ACTIVE; Ada's session still FORCE_RELEASED (not closed by commit).
    let bob_session: (String, i64) = sqlx::query_as(
        "SELECT outcome, CAST(reported_total_tokens AS BIGINT) FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    ).bind(l2.lease_epoch).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(bob_session, ("ACTIVE".into(), 0));
    let ada_session_after: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    )
    .bind(l1.lease_epoch)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(ada_session_after, "FORCE_RELEASED");

    // verifications audit records the LEASE_CONFLICT row with ok=0 and counts_toward_job_outcome=0.
    let verifs: Vec<(i32, i32, Option<String>, i32)> = sqlx::query_as(
        "SELECT lease_epoch, ok, execution_class, counts_toward_job_outcome FROM verifications WHERE node_id = 'n1'",
    ).fetch_all(r.pool.pool()).await.unwrap();
    assert_eq!(
        verifs,
        vec![(l1.lease_epoch, 0, Some("LEASE_CONFLICT".to_string()), 0)]
    );

    // `!pending` settled job short-circuits: commit_and_complete_job and complete_external_job
    // both return the immutable original terminal result without touching nodes or re-recording audits.
    let polls_before = r.api.poll_calls.load(Ordering::SeqCst);
    let again = r
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_for_job(&stored_old, T0 + 50.0),
            &stored_old.job_id,
            &stored_old.submission_id,
            Some("other-worker"),
            T0 + 50.0,
        )
        .await
        .unwrap();
    assert_eq!(again.result_json, polled.result_json);
    let again_complete = r
        .repo
        .complete_external_job(
            &stored_old.job_id,
            &stored_old.verifier_request_json,
            "{\"ok\":true}",
            false,
            T0 + 51.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again_complete.result_json, polled.result_json);
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), polls_before);
    assert!(polled_via_bridge_is_still_lease_conflict(&r, &old_job_id, T0 + 52.0).await);
    let verifs_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id = 'n1'")
            .fetch_one(r.pool.pool())
            .await
            .unwrap();
    assert_eq!(verifs_after, 1);

    r.finish().await;
}

async fn polled_via_bridge_is_still_lease_conflict(r: &BridgeRig, job_id: &str, now: f64) -> bool {
    let p = r.bridge.poll_mcp_job(job_id, now).await.unwrap().unwrap();
    let v: Value =
        serde_json::from_str(p.result_json.as_deref().unwrap_or("{}")).unwrap_or(Value::Null);
    !p.pending && v["execution_class"] == "LEASE_CONFLICT"
}

// #1234. The original 1h lease outlasts the 30m dispatch extension.
async fn queued_proof(r: &BridgeRig, node: &str) -> (String, f64) {
    r.task(node).await;
    r.open_node(node, node).await;
    let lease = r.claim(node, "Ada:1", "Ada", T0, 3600.0).await;
    let job = r
        .bridge
        .dispatch_mcp_proof(mcp_dispatch_input(
            node,
            "by trivial",
            "Ada:1",
            "Ada",
            Some(lease.lease_epoch),
            Some("final"),
            true,
            T0 + 1.0,
        ))
        .await
        .unwrap();
    assert!(job.pending);
    r.api.set_completed("passed", true, None);
    (job.job_id, lease.lease_expires_at)
}

async fn supersede(r: &BridgeRig, node: &str) {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{PlannerActor, ResetNodeReplanRequest};
    r.repo
        .replan_node(
            &PlannerActor {
                role: "admin".into(),
                member_id: None,
            },
            &ResetNodeReplanRequest {
                node_id: node.into(),
                now: T0 + 40.,
            },
        )
        .await
        .unwrap();
}

async fn assert_proof_after_expiry(r: &BridgeRig, job_id: &str, deadline: f64) {
    let job = r.repo.get_external_job(job_id).await.unwrap().unwrap();
    assert!(!job.pending);
    assert!(job.updated_at >= deadline);
    let result: Value = serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["verified"], true);
    let row: (String, Option<String>, String, Option<f64>, i64) = sqlx::query_as(
        "SELECT n.status, n.verified_body, s.outcome, s.ended_at,
                (SELECT count(*) FROM submission_receipts WHERE node_id = $1)
         FROM nodes n JOIN contribution_sessions s USING (node_id, lease_epoch)
         WHERE n.node_id = $1",
    )
    .bind(&job.node_id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "VERIFIED".into(),
            Some("by trivial".into()),
            "VERIFIED".into(),
            Some(job.updated_at),
            1
        )
    );
}

#[tokio::test]
async fn proof_lease_expires_while_waiting_for_verifier() {
    let Some(r) = rig().await else { return };
    let (job_id, deadline) = queued_proof(&r, "late-verdict").await;
    let mut slow = r.api.clone();
    slow.poll_delay = Duration::from_millis(120);
    let bridge = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(slow));
    bridge
        .poll_mcp_job(&job_id, deadline - 0.03)
        .await
        .unwrap()
        .unwrap();
    assert_proof_after_expiry(&r, &job_id, deadline).await;
    r.finish().await;
}

#[tokio::test]
async fn proof_settlement_checks_time_and_renewal_after_node_lock() {
    let Some(r) = rig().await else { return };
    for (node, renew) in [("late-lock", false), ("renewed", true)] {
        let (job_id, deadline) = queued_proof(&r, node).await;
        let pending = r.repo.get_external_job(&job_id).await.unwrap().unwrap();
        let mut holder = r.pool.begin_read_write().await.unwrap();
        sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
            .bind(node)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        if renew {
            // A same-epoch renewal is in flight before polling. It becomes
            // visible to the blocked settlement only when the row unlocks.
            sqlx::query("UPDATE nodes SET lease_expires_at = $2 WHERE node_id = $1")
                .bind(node)
                .bind(deadline + 600.0)
                .execute(&mut *holder)
                .await
                .unwrap();
        }
        let release = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM pg_locks
                     WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                )
                .fetch_one(&mut *holder)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            holder.commit().await.unwrap();
        };
        // Start the repository clock directly to isolate the lock wait from
        // the time spent fetching the job or contacting the verifier.
        let now = deadline - 0.03;
        let req = commit_req_for_job(&pending, now);
        let settle = r.repo.commit_verified_proof_and_complete_job(
            &req,
            &job_id,
            &pending.submission_id,
            Some("w-test-1"),
            now,
        );
        let (result, unlock) = tokio::join!(
            settle,
            tokio::time::timeout(Duration::from_secs(5), release)
        );
        unlock.expect("proof settlement did not wait for the node lock");
        let job = result.unwrap();
        if !renew {
            assert_proof_after_expiry(&r, &job_id, deadline).await;
            continue;
        }
        assert!(!job.pending);
        assert!((deadline..deadline + 600.0).contains(&job.updated_at));
        let replay = r
            .repo
            .commit_verified_proof(&commit_req_for_job(&job, deadline + 700.0))
            .await
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.status, "VERIFIED");
        let again = r
            .bridge
            .poll_mcp_job(&job_id, deadline + 700.0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.result_json, job.result_json);
        let row: (String, f64, i64) = sqlx::query_as(
            "SELECT outcome, ended_at, (SELECT count(*) FROM submission_receipts WHERE node_id = $1)
             FROM contribution_sessions WHERE node_id = $1",
        )
        .bind(node)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
        assert_eq!(row, ("VERIFIED".into(), job.updated_at, 1));
    }
    r.finish().await;
}

#[tokio::test]
async fn commit_verified_proof_direct_rejects_expired_wrong_epoch_and_wrong_version() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-direct").await;
    for nid in ["n-exp", "n-ep", "n-ver"] {
        r.open_node("t-direct", nid).await;
    }
    // Lease with TTL 30s, NOT reclaimed.
    let l_exp = r.claim("n-exp", "Ada:1", "Ada", T0, 30.0).await;
    let mut req_exp = commit_req_for_node(
        "n-exp",
        "Ada:1",
        "Ada",
        l_exp.lease_epoch,
        l_exp.version,
        "d-exp",
        T0 + 31.0,
    );
    req_exp.expected_version = l_exp.version;
    assert!(matches!(
        r.repo.commit_verified_proof(&req_exp).await,
        Err(DataError::Conflict(_))
    ));

    r.claim("n-ver", "Ada:1", "Ada", T0, 30.0).await;
    let l_ep = r.claim("n-ep", "Ada:1", "Ada", T0, 60.0).await;
    let mut req_ep = commit_req_for_node(
        "n-ep",
        "Ada:1",
        "Ada",
        l_ep.lease_epoch + 1,
        l_ep.version,
        "d-ep",
        T0 + 5.0,
    );
    assert!(matches!(
        r.repo.commit_verified_proof(&req_ep).await,
        Err(DataError::Conflict(_))
    ));
    req_ep.lease_epoch = l_ep.lease_epoch;
    req_ep.expected_version = l_ep.version + 1;
    assert!(matches!(
        r.repo.commit_verified_proof(&req_ep).await,
        Err(DataError::Conflict(_))
    ));
    // Old claimant agent_id mismatch on current epoch/version.
    let mut req_agent = commit_req_for_node(
        "n-ep",
        "Ada:OLD",
        "Ada",
        l_ep.lease_epoch,
        l_ep.version,
        "d-ag",
        T0 + 5.0,
    );
    assert!(matches!(
        r.repo.commit_verified_proof(&req_agent).await,
        Err(DataError::Conflict(_))
    ));
    req_agent.agent_id = "Ada:1".into();

    // Verify none of the three failed commits wrote receipts, verifications, or changed node status.
    let leased_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE task_id = 't-direct' AND status = 'LEASED' AND verified_body IS NULL",
    ).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(leased_cnt, 3);
    let rec_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(rec_cnt, 0);
    let ver_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(ver_cnt, 0);

    // `commit_verified_proof_and_complete_job` on a stale lease settles LEASE_CONFLICT (Conflict branch),
    // whereas a non-Conflict DB error rolls back and keeps job pending (covered in pm-data rollback test).
    r.finish().await;
}

fn commit_req_for_node(
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    expected_version: i32,
    sub_id: &str,
    now: f64,
) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member_key.into(),
        lease_epoch,
        expected_version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 30,
        submission_id: Some(sub_id.into()),
        request_digest: Some(format!("{:064x}", sub_id.len())),
        now,
    }
}

// ---------------------------------------------------------------------------
// P0-2: explicit & implicit submission_id retry idempotency / conflicts / budget.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mcp_explicit_submission_replay_conflict_authz_and_pairing() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-exp").await;
    r.open_node("t-exp", "n-exp").await;
    let lease = r.claim("n-exp", "Ada:1", "Ada", T0, 1200.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 4 WHERE node_id = 'n-exp'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let base_args = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );

    // First submission: 1 job, 1 enqueue, no draft quota consumed.
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 5.0).await,
    );
    assert_eq!(first["pending"], true);
    assert_eq!(first["import_hint"]["broad_mathlib_root"], true);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    // Concurrent + sequential replays with same (lease_epoch, submission_id, payload) dedupe to 1 job & 1 enqueue.
    let (j1, j2, j3, j4) = tokio::join!(
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
    );
    for rep in [j1, j2, j3, j4] {
        let p = assert_tool_ok_json(&rep);
        assert_eq!(
            p["job_id"], first["job_id"],
            "replay returns the original job_id: {p}"
        );
        assert_eq!(p["pending"], true);
        assert_eq!(
            p["result"]["ok"],
            Value::Null,
            "pending replay has null result"
        );
    }
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(
        r.api.enqueue_count(),
        1,
        "replay never re-enqueues externally"
    );
    assert_eq!(
        r.verify_attempts_used("n-exp").await,
        0,
        "final submission replays must not charge the draft budget"
    );

    // Same submission_id with a different proof_body (different digest) -> Conflict tool error, counts unchanged.
    let diff = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by simp",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );
    let diff_msg = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", diff, T0 + 7.0).await,
    );
    assert!(
        diff_msg.contains("submission_id already used with different payload"),
        "{diff_msg}"
    );
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    // Non-authorized caller replaying someone else's submission key -> Forbidden BEFORE digest comparison.
    // Case A: Bob supplies agent_id="Bob:2" -> six-tuple misses; instead use bridge direct input with Bob's
    // authenticated_member but Ada's agent_id/member_id to prove caller_can_read_job runs before digest check.
    let mut bob_input = mcp_dispatch_input(
        "n-exp",
        "by DIFFERENT-body",
        "Ada:1",
        "Ada",
        Some(lease.lease_epoch),
        Some("exp-1"),
        true,
        T0 + 8.0,
    );
    bob_input.authenticated_member = Some("Bob".into());
    bob_input.member_id = "Bob".into();
    // member_id differs -> key misses; to hit find_external_job_by_key and fail caller_can_read_job, use
    // an instance session mismatch on the same member_id, and an unbound caller without role/member match.
    let mut bob_same_key = mcp_dispatch_input(
        "n-exp",
        "by DIFFERENT-body",
        "Ada:1",
        "Ada",
        Some(lease.lease_epoch),
        Some("exp-1"),
        true,
        T0 + 8.0,
    );
    bob_same_key.instance_session = Some("inst-other".into());
    assert!(matches!(
        r.bridge.dispatch_mcp_proof(bob_same_key.clone()).await,
        Err(DomainError::Forbidden(_))
    ));
    // Also same member_id with primary_role=None (not prover/planner/admin) fails caller_can_read_job before digest.
    let mut unbound_caller = bob_same_key.clone();
    unbound_caller.instance_session = None;
    unbound_caller.primary_role = None;
    unbound_caller.authenticated_member = Some("Ada".into());
    assert!(matches!(
        r.bridge.dispatch_mcp_proof(unbound_caller).await,
        Err(DomainError::Forbidden(_))
    ));
    // MCP-level cross-member denial: Bob calls submit_proof with agent_id Ada:1 -> -32003 Forbidden, zero jobs.
    let bob = prover_session("Bob", "2");
    let bob_args = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );
    let bob_reply = mcp_call_tool(&service, &bob, "submit_proof", bob_args, T0 + 8.0).await;
    assert_eq!(bob_reply["error"]["code"], -32003, "{bob_reply}");
    assert_eq!(r.job_count_for_node("n-exp").await, 1);

    // Paired validation: only lease_epoch OR only submission_id -> BadRequest (isError=true), 0 new jobs / enqueues.
    let only_epoch = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        None,
    );
    let msg1 = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", only_epoch, T0 + 9.0).await,
    );
    assert!(
        msg1.contains("lease_epoch") && msg1.contains("submission_id"),
        "{msg1}"
    );
    let only_sub = mcp_submit_args("n-exp", "Ada:1", "by trivial", None, Some("only-sub"));
    let msg2 = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", only_sub, T0 + 9.0).await,
    );
    assert!(
        msg2.contains("lease_epoch") && msg2.contains("submission_id"),
        "{msg2}"
    );
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    let _ = bob_input;
    r.finish().await;
}

// #1229: the stored input includes effective imports, even if the caller omitted
// them. Recomputing a digest from that input would invert both replay decisions.
#[tokio::test]
async fn settled_drafts_and_proofs_keep_the_digest_before_imports_are_filled() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-imports").await;
    r.open_node("t-imports", "n-imports").await;
    let lease = r.claim("n-imports", "Ada:1", "Ada", T0, 600.0).await;
    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let submit = |args, now| mcp_call_tool(&service, &ada, "submit_proof", args, now);
    let mut history = Vec::new();
    for (draft, now) in [(true, T0 + 1.0), (false, T0 + 3.0)] {
        let mut args = mcp_submit_args(
            "n-imports",
            "Ada:1",
            "by trivial",
            Some(lease.lease_epoch),
            Some("same-key"),
        );
        args["helpers"] = json!("-- synthetic λ\n".repeat(2048));
        if draft {
            args["mode"] = json!("draft");
            r.api.set_draft_completed("passed", None, "");
        } else {
            r.api.set_completed("passed", true, None);
        }
        let queued = assert_tool_ok_json(&submit(args.clone(), now).await);
        let done = assert_tool_ok_json(&submit(args.clone(), now + 1.0).await);
        assert_eq!(done["job_id"], queued["job_id"]);
        assert_eq!(done["status"], "DONE");
        assert_eq!(done["pending"], false);
        assert_eq!(done["result"]["ok"], true);
        history.push((args, done));
    }

    // The successful proof has released the lease. Neither retry may dispatch,
    // poll again, or silently replace the original request identity.
    let polls = r.api.poll_calls.load(Ordering::SeqCst);
    let attempts = r.verify_attempts_used("n-imports").await;
    for (mut args, done) in history {
        let job_id = done["job_id"].as_str().unwrap();
        let job = r.repo.get_external_job(job_id).await.unwrap().unwrap();
        let mut stored: Value = serde_json::from_str(&job.payload_json).unwrap();
        assert_eq!(stored["helpers"], args["helpers"]);
        assert_eq!(stored["imports"], json!(["Mathlib"]));
        assert_ne!(submission_payload_digest(&stored), job.request_digest);
        let imports = stored.as_object_mut().unwrap().remove("imports").unwrap();
        assert_eq!(submission_payload_digest(&stored), job.request_digest);
        let replay = assert_tool_ok_json(&submit(args.clone(), T0 + 900.0).await);
        assert_eq!(replay, done);
        args["imports"] = imports;
        let error = assert_tool_error_text(&submit(args, T0 + 901.0).await);
        assert!(error.contains("submission_id already used with different payload"));
        assert_eq!(r.repo.get_external_job(job_id).await.unwrap().unwrap(), job);
    }
    assert_eq!(r.api.enqueue_count(), 2);
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), polls);
    assert_eq!(r.job_count_for_node("n-imports").await, 2);
    assert_eq!(r.verify_attempts_used("n-imports").await, attempts);
    r.finish().await;
}

#[tokio::test]
async fn mcp_implicit_submission_dedup_retryable_resubmission_budget_and_abort() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-imp").await;
    r.open_node("t-imp", "n-imp").await;
    let _lease = r.claim("n-imp", "Ada:1", "Ada", T0, 3600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 3 WHERE node_id = 'n-imp'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let imp_args = mcp_submit_args("n-imp", "Ada:1", "by trivial", None, None);

    // 5 concurrent implicit submissions of the same payload -> 1 job, 1 enqueue, no draft quota consumed.
    let (a, b, c, d, e) = tokio::join!(
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
    );
    let first = assert_tool_ok_json(&a);
    for rep in [b, c, d, e] {
        assert_eq!(assert_tool_ok_json(&rep)["job_id"], first["job_id"]);
    }
    assert!(first["submission_id"]
        .as_str()
        .unwrap()
        .starts_with("auto_"));
    assert_eq!(r.job_count_for_node("n-imp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-imp").await, 0);
    let (explicit_flag, stored_sub): (bool, String) = sqlx::query_as(
        "SELECT explicit_submission, submission_id FROM external_verification_jobs WHERE job_id = $1",
    ).bind(first["job_id"].as_str().unwrap()).fetch_one(r.pool.pool()).await.unwrap();
    assert!(!explicit_flag);
    assert_eq!(
        stored_sub.as_str(),
        first["submission_id"].as_str().unwrap()
    );
    // Implicit job result strips inner submission_id (none while pending) and keeps top-level submission_id.
    assert!(
        first.get("result").is_none()
            || first["result"].is_null()
            || first["result"].get("submission_id").is_none()
    );

    // Settle job as non-retryable PROOF_REJECTED via repo.complete_external_job -> implicit retry reuses same job.
    let rejected_json = json!({
        "ok": false, "verified": false, "execution_class": "PROOF_REJECTED",
        "retryable": false, "submission_id": stored_sub
    })
    .to_string();
    r.settle_job(first["job_id"].as_str().unwrap(), &rejected_json, T0 + 10.0)
        .await;
    let after_rejected = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 11.0).await,
    );
    assert_eq!(
        after_rejected["job_id"], first["job_id"],
        "non-retryable PROOF_REJECTED reuses original job"
    );
    assert_eq!(after_rejected["status"], "DONE");
    assert_eq!(after_rejected["pending"], false);
    assert_eq!(after_rejected["result"]["error_code"], "COMPILE_ERROR");
    assert_eq!(after_rejected["result"]["retryable"], false);
    // Inner submission_id stripped for implicit submissions even though stored result_json contains it!
    assert!(
        after_rejected["result"].get("submission_id").is_none(),
        "inner submission_id stripped for implicit job: {after_rejected}"
    );
    assert_eq!(after_rejected["submission_id"], first["submission_id"]);
    assert_eq!(r.job_count_for_node("n-imp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-imp").await, 0);

    // Now make a NEW job on a fresh node to exercise retryable ENV_FAULT -> fresh auto_ ID and new job.
    r.task("t-imp2").await;
    r.open_node("t-imp2", "n-imp2").await;
    let l2 = r.claim("n-imp2", "Ada:1", "Ada", T0, 3600.0).await;
    let _ = l2;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 3 WHERE node_id = 'n-imp2'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let mut args2 = mcp_submit_args("n-imp2", "Ada:1", "by trivial", None, None);
    args2["mode"] = json!("draft");
    let imp1 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args2.clone(), T0 + 20.0).await,
    );
    assert_eq!(r.verify_attempts_used("n-imp2").await, 1);

    // Settle with retryable ENV_FAULT (failure_class="timeout" -> TRANSPORT or other -> ENV_FAULT retryable=true).
    let env_fault = json!({
        "ok": false, "verified": false, "execution_class": "ENV_FAULT",
        "retryable": true, "submission_id": imp1["submission_id"]
    })
    .to_string();
    r.settle_job(imp1["job_id"].as_str().unwrap(), &env_fault, T0 + 21.0)
        .await;
    let imp2 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args2.clone(), T0 + 22.0).await,
    );
    assert_ne!(
        imp2["job_id"], imp1["job_id"],
        "retryable failure allocates a new job"
    );
    assert_ne!(imp2["submission_id"], imp1["submission_id"]);
    assert!(imp2["submission_id"].as_str().unwrap().starts_with("auto_"));
    assert_eq!(r.job_count_for_node("n-imp2").await, 2);
    assert_eq!(r.api.enqueue_count(), 3); // 1 (n-imp) + 2 (n-imp2)
    assert_eq!(r.verify_attempts_used("n-imp2").await, 2);

    // Exhaust remaining budget (max_verify_attempts=3 -> 1 used left): new DIFFERENT payload implicit submission uses it,
    // then another fresh payload hits max_verify_attempts budget exhausted -> Conflict.
    let mut args3 = mcp_submit_args("n-imp2", "Ada:1", "by decide", None, None);
    args3["mode"] = json!("draft");
    let _ =
        assert_tool_ok_json(&mcp_call_tool(&service, &ada, "submit_proof", args3, T0 + 23.0).await);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);
    let mut args4 = mcp_submit_args("n-imp2", "Ada:1", "by aesop", None, None);
    args4["mode"] = json!("draft");
    let budget_msg = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", args4, T0 + 24.0).await,
    );
    assert!(budget_msg.contains("max_verify_attempts"), "{budget_msg}");
    assert_eq!(r.job_count_for_node("n-imp2").await, 3);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);

    // A final proof remains eligible after all draft checks have been spent.
    let final_args = mcp_submit_args("n-imp2", "Ada:1", "by decide", None, None);
    let submitted = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", final_args, T0 + 25.0).await,
    );
    assert_eq!(submitted["operation"], "submit_proof");
    assert_eq!(r.job_count_for_node("n-imp2").await, 4);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);

    // enqueue_trusted_lean failure triggers abort_reserved_external_job -> pending job deleted, verify_attempts_used rolled back.
    r.task("t-abort").await;
    r.open_node("t-abort", "n-abort").await;
    r.claim("n-abort", "Ada:1", "Ada", T0, 1200.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-abort'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let before_enqueue = r.api.enqueue_count();
    r.api.fail_enqueue.store(true, Ordering::SeqCst);
    let mut fail_args = mcp_submit_args("n-abort", "Ada:1", "by trivial", None, None);
    fail_args["mode"] = json!("draft");
    let before = r.lease_activity("n-abort").await;
    assert_eq!(before, (T0 + 1200., Some(T0 + 1200.), T0, 0.));
    let probes = r.api.poll_calls.load(Ordering::SeqCst);
    for elapsed in [30., 300., 1199.] {
        let reply = mcp_call_tool(
            &service,
            &ada,
            "submit_proof",
            fail_args.clone(),
            T0 + elapsed,
        )
        .await;
        assert_tool_error_text(&reply);
        assert_eq!(r.lease_activity("n-abort").await, before);
        assert_eq!(r.verify_attempts_used("n-abort").await, 0);
    }
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), probes + 3);
    r.api.fail_enqueue.store(false, Ordering::SeqCst);
    assert_eq!(
        r.api.enqueue_count(),
        before_enqueue,
        "failed enqueue not recorded"
    );
    assert_eq!(
        r.job_count_for_node("n-abort").await,
        0,
        "aborted reservation deletes the pending job row"
    );
    assert_eq!(
        r.verify_attempts_used("n-abort").await,
        0,
        "abort_reserved_external_job rolls back verify_attempts_used"
    );

    let reply = mcp_call_tool(&service, &ada, "submit_proof", fail_args, T0 + 1199.).await;
    let accepted = assert_tool_ok_json(&reply);
    let created = r
        .repo
        .get_external_job(accepted["job_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap()
        .created_at;
    assert!((T0 + 1199.0..T0 + 1200.0).contains(&created));
    assert_eq!(
        r.lease_activity("n-abort").await,
        (created + 1800., None, created, created - T0)
    );
    assert_eq!(r.verify_attempts_used("n-abort").await, 1);

    r.finish().await;
}

#[tokio::test]
async fn lost_ack_credits_only_the_original_live_lease_at_submission_time() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.api.lost_ack.store(true, Ordering::SeqCst);
    for (node, ttl) in [("live", 120.), ("expired", 40.), ("replaced", 40.)] {
        r.open_node("t", node).await;
        r.claim(node, "Ada:1", "Ada", T0, ttl).await;
        let before = r.lease_activity(node).await;
        let input = mcp_dispatch_input(
            node,
            "by trivial",
            "Ada:1",
            "Ada",
            None,
            None,
            false,
            T0 + 10.,
        );
        let error = r.bridge.dispatch_mcp_proof(input).await.unwrap_err();
        assert!(matches!(error, DomainError::ServiceUnavailable(_)));
        assert_eq!(r.lease_activity(node).await, before);
    }
    supersede(&r, "replaced").await;
    r.claim("replaced", "Bob:1", "Bob", T0 + 50., 300.).await;
    let replacement = r.lease_activity("replaced").await;
    r.api.lost_ack.store(false, Ordering::SeqCst);
    let jobs = r.repo.list_pending_external_jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 3);
    let created = jobs
        .iter()
        .find(|job| job.node_id == "live")
        .unwrap()
        .created_at;
    assert!((T0 + 10.0..T0 + 40.0).contains(&created));
    for job in jobs {
        assert!(job.verifier_request_id.starts_with("pending-"));
        for elapsed in [60., 90.] {
            r.bridge
                .poll_mcp_job(&job.job_id, T0 + elapsed)
                .await
                .unwrap()
                .unwrap();
        }
        let attached = r.repo.get_external_job(&job.job_id).await.unwrap().unwrap();
        assert!(attached.verifier_request_id.starts_with("pmjob-"));
    }
    assert_eq!(
        r.lease_activity("live").await,
        (created + 1800., None, created, created - T0)
    );
    assert_eq!(
        r.lease_activity("expired").await,
        (T0 + 40., Some(T0 + 40.), T0, 0.)
    );
    assert_eq!(r.lease_activity("replaced").await, replacement);
    r.finish().await;
}

#[tokio::test]
async fn implicit_draft_retries_share_one_job_and_charge_after_each_environment_fault() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-retry").await;
    r.open_node("t-retry", "n-retry").await;
    let lease = r.claim("n-retry", "Ada:1", "Ada", T0, 600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-retry'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let mut args = mcp_submit_args("n-retry", "Ada:1", "by decide", None, None);
    args["mode"] = json!("draft");
    // The same clock value for all attempts rules out timestamp-based ordering.
    let submit = || mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 1.0);
    let mut current = assert_tool_ok_json(&submit().await);
    for round in 1..=2 {
        r.api
            .set_draft_completed("infra_fault", Some("environment"), "offline");
        let settled = r
            .bridge
            .poll_mcp_job(current["job_id"].as_str().unwrap(), T0 + 1.0)
            .await
            .unwrap()
            .unwrap();
        assert!(!settled.pending);
        assert_eq!(r.verify_attempts_used("n-retry").await, 0);
        *r.api.poll_result.lock().unwrap() = TrustedJobStatus::Pending {
            state: "queued".into(),
        };
        let (a, b, c) = tokio::join!(submit(), submit(), submit());
        let retry = assert_tool_ok_json(&a);
        assert_ne!(retry["job_id"], current["job_id"]);
        assert_ne!(retry["submission_id"], current["submission_id"]);
        for reply in [b, c, submit().await] {
            let replay = assert_tool_ok_json(&reply);
            assert_eq!(replay["job_id"], retry["job_id"]);
            assert_eq!(replay["submission_id"], retry["submission_id"]);
            assert_eq!(replay["pending"], true);
        }
        assert_eq!(r.api.enqueue_count(), round + 1);
        assert_eq!(r.job_count_for_node("n-retry").await, (round + 1) as i64);
        assert_eq!(r.verify_attempts_used("n-retry").await, 1);
        current = retry;
        if round == 1 {
            // Emulate an in-flight random retry ID issued by a pre-upgrade Host.
            sqlx::query(
                "UPDATE external_verification_jobs SET submission_id = 'auto_000000000000000000000001'
                 WHERE job_id = $1",
            )
            .bind(current["job_id"].as_str().unwrap())
            .execute(r.pool.pool())
            .await
            .unwrap();
            let legacy = assert_tool_ok_json(&submit().await);
            assert_eq!(legacy["job_id"], current["job_id"]);
            assert_eq!(r.api.enqueue_count(), 2);
            current = legacy;
        }
    }

    // The same payload with a distinct explicit key remains a separate request.
    let mut explicit = args.clone();
    explicit["lease_epoch"] = json!(lease.lease_epoch);
    explicit["submission_id"] = json!("caller-selected");
    let independent = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", explicit, T0 + 2.0).await,
    );
    assert_ne!(independent["job_id"], current["job_id"]);
    assert_eq!(r.verify_attempts_used("n-retry").await, 2);
    r.api.set_draft_completed("failed", None, "type mismatch");
    for _ in 0..2 {
        let rejected = assert_tool_ok_json(&submit().await);
        assert_eq!(rejected["job_id"], current["job_id"]);
        assert_eq!(rejected["pending"], false);
        assert_eq!(rejected["result"]["retryable"], false);
    }
    assert_eq!(r.api.enqueue_count(), 4);
    assert_eq!(r.job_count_for_node("n-retry").await, 4);
    assert_eq!(r.verify_attempts_used("n-retry").await, 2);
    r.finish().await;
}

#[tokio::test]
async fn verify_draft_infra_fault_refunds_budget_end_to_end_with_replay_and_epoch_fence() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-763").await;
    r.open_node("t-763", "n-763").await;
    let l1 = r.claim("n-763", "Ada:1", "Ada", T0, 600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'n-763'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");

    // 1. Dispatch verify_draft (via submit_proof mode=draft) -> consumes the sole attempt (1/1).
    let mut draft_args = mcp_submit_args("n-763", "Ada:1", "by decide", None, None);
    draft_args["mode"] = json!("draft");
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", draft_args.clone(), T0 + 1.0).await,
    );
    let first_job_id = first["job_id"].as_str().unwrap().to_string();
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    // 2. Reconcile non-compiler-checked infra_fault -> refunds verify_attempts_used back to 0.
    r.api.set_draft_completed(
        "infra_fault",
        Some("environment"),
        "lean::exception: failed to create thread",
    );
    let settled1 = r
        .bridge
        .poll_mcp_job(&first_job_id, T0 + 5.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled1.pending);
    let res1: Value = serde_json::from_str(settled1.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(res1["compiler_checked"], false);
    assert_eq!(res1["retryable"], true);
    assert_eq!(res1["execution_class"], "ENV_FAULT");
    assert_eq!(
        r.verify_attempts_used("n-763").await,
        0,
        "infra_fault must refund verify_attempts_used so max_verify_attempts=1 can retry"
    );

    // 3. Prover retries the exact same draft under max_verify_attempts=1 -> succeeds and uses 1/1.
    let second = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", draft_args.clone(), T0 + 6.0).await,
    );
    let second_job_id = second["job_id"].as_str().unwrap().to_string();
    assert_ne!(second_job_id, first_job_id);
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    // 4. Replaying the already-settled first infra_fault job (both via bridge and directly via repo)
    //    must NOT double-refund the second draft's attempt.
    let _ = r
        .bridge
        .poll_mcp_job(&first_job_id, T0 + 7.0)
        .await
        .unwrap()
        .unwrap();
    let stored_first = r
        .repo
        .get_external_job(&first_job_id)
        .await
        .unwrap()
        .unwrap();
    let _ = r
        .repo
        .complete_external_job(
            &stored_first.job_id,
            &stored_first.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"retryable":true}"#,
            true,
            T0 + 8.0,
        )
        .await
        .unwrap();
    assert_eq!(
        r.verify_attempts_used("n-763").await,
        1,
        "idempotent replay of settled infra_fault must not double-refund"
    );

    // 5. Compiler-checked PROOF_REJECTED on second draft consumes the attempt (no refund),
    //    so a third draft is blocked by max_verify_attempts=1.
    r.api
        .set_draft_completed("failed", None, "type mismatch in tactic");
    let settled2 = r
        .bridge
        .poll_mcp_job(&second_job_id, T0 + 9.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled2.pending);
    let res2: Value = serde_json::from_str(settled2.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(res2["compiler_checked"], true);
    assert_eq!(res2["execution_class"], "PROOF_REJECTED");
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    let mut third_args = mcp_submit_args("n-763", "Ada:1", "by simp", None, None);
    third_args["mode"] = json!("draft");
    let budget_err = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", third_args, T0 + 10.0).await,
    );
    assert!(budget_err.contains("max_verify_attempts"), "{budget_err}");

    // 6. Stale lease_epoch infra_fault receipt must NOT decrement a new claimant's verify_attempts_used.
    r.open_node("t-763", "n-763-epoch").await;
    let old_lease = r.claim("n-763-epoch", "Ada:1", "Ada", T0, 60.0).await;
    let mut old_draft = mcp_submit_args("n-763-epoch", "Ada:1", "by decide", None, None);
    old_draft["mode"] = json!("draft");
    let old_job = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", old_draft, T0 + 1.0).await,
    );
    let old_job_id = old_job["job_id"].as_str().unwrap().to_string();
    assert_eq!(r.verify_attempts_used("n-763-epoch").await, 1);

    // Expire Ada's lease, Bob claims a new lease_epoch and spends 1 draft attempt.
    let new_lease = r
        .claim("n-763-epoch", "Bob:1", "Bob", T0 + 20_000.0, 600.0)
        .await;
    assert_eq!(new_lease.lease_epoch, old_lease.lease_epoch + 1);
    assert_eq!(l1.lease_epoch, 1);
    let bob = prover_session("Bob", "1");
    let mut bob_draft = mcp_submit_args("n-763-epoch", "Bob:1", "by rfl", None, None);
    bob_draft["mode"] = json!("draft");
    let _bob_job = assert_tool_ok_json(
        &mcp_call_tool(&service, &bob, "submit_proof", bob_draft, T0 + 20_001.0).await,
    );
    assert_eq!(r.verify_attempts_used("n-763-epoch").await, 1);

    // Now Ada's stale epoch-1 draft settles with infra_fault -> Bob's epoch-2 count stays 1!
    r.api.set_draft_completed(
        "infra_fault",
        Some("environment"),
        "stale epoch worker fault",
    );
    let stale_settled = r
        .bridge
        .poll_mcp_job(&old_job_id, T0 + 20_002.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!stale_settled.pending);
    assert_eq!(
        r.verify_attempts_used("n-763-epoch").await,
        1,
        "stale infra_fault from old lease_epoch must not decrement new lease's verify_attempts_used"
    );

    r.finish().await;
}

#[tokio::test]
async fn import_hints_mcp_and_http_bind_opt_in_to_the_draft_request() {
    let Some(r) = rig().await else { return };
    r.task("t-import").await;
    r.open_node("t-import", "n-import").await;
    let lease = r.claim("n-import", "Ada:1", "Ada", T0, 600.0).await;
    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let mut args = mcp_submit_args(
        "n-import",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("draft1"),
    );
    args["mode"] = json!("draft");
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 1.0).await,
    );
    assert_eq!(first["import_hint"]["broad_mathlib_root"], true);
    assert_eq!(first["import_hint"]["suggested_imports"], json!([]));
    args["auto_narrow_init"] = json!(true);
    let conflict = mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 2.0).await;
    assert!(assert_tool_error_text(&conflict).contains("submission_id"));
    args["submission_id"] = json!("draft2");
    let next = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 3.0).await,
    );
    assert_eq!(next["import_hint"]["broad_mathlib_root"], false);
    args.as_object_mut().unwrap().remove("mode");
    args["operation"] = json!("verify_draft");
    let replay = service
        .enqueue_verification_job_http(&ada, &args, T0 + 4.0)
        .await
        .unwrap();
    assert_eq!(replay["job_id"], next["job_id"]);
    assert_eq!(replay["import_hint"], next["import_hint"]);
    assert_eq!(r.verify_attempts_used("n-import").await, 2);
    {
        let sent = r.api.enqueued.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].source,
            format!("import Mathlib\n{}", sent[1].source)
        );
        assert_eq!(sent[0].allowed_imports, sent[1].allowed_imports);
        assert_ne!(
            sent[0].request.content_sha256,
            sent[1].request.content_sha256
        );
    }
    r.finish().await;
}
