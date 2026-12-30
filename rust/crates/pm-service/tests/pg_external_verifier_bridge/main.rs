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

mod preemption;
mod quota;
mod runner;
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

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("proof_leases.rs");
include!("submission_replay.rs");
include!("draft_verification.rs");
