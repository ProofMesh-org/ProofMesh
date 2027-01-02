//! PG16 behavioral coverage for Wave 1B confirmed lease quotes across all 4
//! lease-granting paths (`claim_node`/`claim_next_node`, `execute_preemption`,
//! sync `decompose_node`, async reconciler + `get_verification_job`) and the
//! anti-regression invariant that `renew_lease` and `save_checkpoint` never
//! call `/v1/quotes`.

use async_trait::async_trait;
use pm_data::{NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{DomainError, PublicVerificationJobRecord};
use pm_service::auth::AuthContext;
use pm_service::live::{tiers::TierConfig, LiveService};
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession, RepositoryPlannerTools};
use pm_service::points::{PointsRuntime, PointsServiceClient, ScoringMode};
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, ExternalVerifierRuntime,
    McpDecompositionDispatchInput, McpDecompositionOutcome, McpProofDispatchInput,
    TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const T0: f64 = 1_800_000_000.0;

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

async fn fixture(prefix: &str) -> Option<(PgPoolHandle, Cleanup)> {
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
    let schema = format!("pm_{prefix}_{}", hex::encode(nonce));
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
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,status)
         VALUES ($1,'Demo','theorem root : True','[]','[\"Mathlib\"]','lean','ACTIVE')",
    )
    .bind(task_id)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_open_node(pool: &PgPoolHandle, task_id: &str, node_id: &str, statement: &str) {
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports,difficulty,status)
         VALUES ($1,$2,$3,'[]','normal','OPEN')",
    )
    .bind(task_id)
    .bind(node_id)
    .bind(statement)
    .execute(pool.pool())
    .await
    .unwrap();
}

struct MockPointsServer {
    url: String,
    quote_requests: Arc<Mutex<Vec<Value>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockPointsServer {
    async fn start() -> Self {
        Self::start_with_delay(Duration::ZERO).await
    }

    async fn start_with_delay(quote_delay: Duration) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let quote_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = quote_requests.clone();
        let task = tokio::spawn(async move {
            let mut seq = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = Vec::new();
                while let Ok(b) = stream.read_u8().await {
                    buf.push(b);
                    if buf.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                if buf.is_empty() {
                    continue;
                }
                let headers = String::from_utf8_lossy(&buf);
                let first_line = headers.lines().next().unwrap_or("");
                let len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                if len > 0 && stream.read_exact(&mut body).await.is_err() {
                    continue;
                }
                let resp_body = if first_line.starts_with("POST /v1/quotes ") {
                    if !quote_delay.is_zero() {
                        tokio::time::sleep(quote_delay).await;
                    }
                    seq += 1;
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    recorded.lock().unwrap().push(req.clone());
                    let user_id = req["user_id"].as_str().unwrap_or("");
                    let quotes: Vec<Value> = req["targets"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| {
                            json!({
                                "target_key": t["target_key"],
                                "quoted_score": 14.5,
                                "reward_tier": "HIGH_BOUNTY",
                                "reward_badge": "High bounty",
                                "quote_id": format!("qt_{seq}_{user_id}"),
                                "locked_at": "2027-01-02T00:00:00Z",
                                "expires_at": "2027-01-02T03:00:00Z",
                                "cache_hit": false
                            })
                        })
                        .collect();
                    json!({ "user_id": user_id, "quotes": quotes }).to_string()
                } else {
                    json!({ "user_id": "unknown", "extra_leases": 0 }).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        Self {
            url: format!("http://{addr}"),
            quote_requests,
            _task: task,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.quote_requests.lock().unwrap().clone()
    }

    fn points_runtime(&self, repo: PgRepositories) -> Arc<PointsRuntime> {
        let client = PointsServiceClient::new(&self.url, "test-token".into()).unwrap();
        Arc::new(PointsRuntime::new(
            Arc::new(repo),
            ScoringMode::Microservice,
            Some(client),
        ))
    }
}

fn prover_session(member: &str, points: Arc<PointsRuntime>) -> McpSession {
    let mut session = McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    session.points = Some(points);
    session
}

fn admin_session(member: &str, points: Arc<PointsRuntime>) -> McpSession {
    let mut session = McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".into()]),
        ..Default::default()
    });
    session.points = Some(points);
    session
}

async fn call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    arguments: Value,
    now: f64,
) -> Value {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let McpOutcome::Reply(reply) = service.dispatch(session, &msg, now).await else {
        panic!("expected MCP reply");
    };
    reply
}

fn ok_payload(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

struct SyncCommitRuntime {
    repo: PgRepositories,
}

#[async_trait]
impl ExternalVerifierRuntime for SyncCommitRuntime {
    async fn dispatch_mcp_proof(
        &self,
        _input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        unreachable!()
    }

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let outcome = self
            .repo
            .commit_decomposition(&input.commit_req)
            .await
            .map_err(pm_data::DataError::into_domain)?;
        let did_commit = !outcome.replayed;
        Ok(McpDecompositionOutcome::Committed {
            outcome: Box::new(outcome),
            did_commit,
        })
    }

    async fn poll_mcp_job(
        &self,
        _job_id: &str,
        _now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        Ok(None)
    }
}

enum PollGate {
    None,
    PauseFirst {
        armed: std::sync::atomic::AtomicBool,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
    Barrier(Arc<tokio::sync::Barrier>),
}

struct MockAsyncVerifierApi {
    enqueued: Arc<Mutex<Vec<VerifierLeanPayload>>>,
    poll_result: Arc<Mutex<TrustedJobStatus>>,
    poll_gate: Arc<Mutex<Arc<PollGate>>>,
}

impl MockAsyncVerifierApi {
    fn new() -> Self {
        Self {
            enqueued: Arc::new(Mutex::new(Vec::new())),
            poll_result: Arc::new(Mutex::new(TrustedJobStatus::Pending {
                state: "queued".into(),
            })),
            poll_gate: Arc::new(Mutex::new(Arc::new(PollGate::None))),
        }
    }

    fn set_pending(&self) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::Pending {
            state: "queued".into(),
        };
    }

    fn set_passed(&self) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"worker_id": "w-1", "detail": "ok"}),
        };
    }

    fn set_gate(&self, gate: PollGate) {
        *self.poll_gate.lock().unwrap() = Arc::new(gate);
    }
}

#[async_trait]
impl ExternalVerifierApi for MockAsyncVerifierApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "env-test-1"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        let req_id = payload.request.request_id.clone();
        self.enqueued.lock().unwrap().push(payload.clone());
        Ok(req_id)
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(DomainError::ServiceUnavailable("unused".into()))
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if !self
            .enqueued
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.request.request_id == request.request_id)
        {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        let gate = self.poll_gate.lock().unwrap().clone();
        match gate.as_ref() {
            PollGate::None => {}
            PollGate::PauseFirst {
                armed,
                entered,
                release,
            } => {
                if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            PollGate::Barrier(barrier) => {
                barrier.wait().await;
            }
        }
        Ok(self.poll_result.lock().unwrap().clone())
    }
}

#[tokio::test]
async fn claim_node_and_claim_next_lock_confirmed_quotes_while_renew_and_checkpoint_never_call_quotes(
) {
    let Some((pool, cleanup)) = fixture("points_claim_renew").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "n1", "theorem n1 : True").await;
    insert_open_node(&pool, "t", "n2", "theorem n2 : True").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(planner),
    );
    let ada = prover_session("Ada", points.clone());

    // 1. Targeted claim_node locks a confirmed quote.
    let claim1 = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "n1", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(claim1["status"], "LEASED");
    assert_eq!(claim1["reward_quote"]["quoted_score"], 14.5);
    assert!(claim1["reward_quote"]["quote_id"]
        .as_str()
        .unwrap()
        .contains("Ada"));
    assert!(claim1["reward_highlights"].is_array());
    assert!(claim1["reward_quote_as_of"].is_number());
    assert_eq!(server.requests().len(), 1);
    assert_eq!(server.requests()[0]["user_id"], "Ada");
    assert_eq!(server.requests()[0]["targets"][0]["lease_confirmed"], true);
    assert_eq!(server.requests()[0]["targets"][0]["node_id"], "n1");

    // 2. claim_next_node (omitting node_id) locks a confirmed quote for n2.
    let claim2 = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"agent_id": "Ada:2", "model_id": "gpt-6-astra"}),
            T0 + 1.0,
        )
        .await,
    );
    assert_eq!(claim2["status"], "LEASED");
    assert_eq!(claim2["node_id"], "n2");
    assert_eq!(claim2["reward_quote"]["quoted_score"], 14.5);
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], "n2");

    // 3. Anti-regression: manage_lease(action="renew") MUST NOT call /v1/quotes.
    let renewed = ok_payload(
        &call_tool(
            &service,
            &ada,
            "manage_lease",
            json!({
                "action": "renew",
                "node_id": "n1",
                "agent_id": "Ada:1",
                "lease_epoch": claim1["lease_epoch"]
            }),
            T0 + 5.0,
        )
        .await,
    );
    assert_eq!(renewed["status"], "LEASED");
    assert!(renewed.get("reward_quote").is_none());
    assert_eq!(
        server.requests().len(),
        2,
        "renew_lease must NEVER call /v1/quotes"
    );

    // 4. Anti-regression: save_checkpoint MUST NOT call /v1/quotes.
    let checkpoint = ok_payload(
        &call_tool(
            &service,
            &ada,
            "save_checkpoint",
            json!({
                "node_id": "n1",
                "agent_id": "Ada:1",
                "lease_epoch": claim1["lease_epoch"],
                "submission_id": "chk-1",
                "draft_checkpoint": "working on n1"
            }),
            T0 + 6.0,
        )
        .await,
    );
    assert!(checkpoint.get("reward_quote").is_none());
    assert_eq!(
        server.requests().len(),
        2,
        "save_checkpoint must NEVER call /v1/quotes"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn execute_preemption_populates_task_id_and_locks_confirmed_quote() {
    let Some((pool, cleanup)) = fixture("points_preempt").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "leaf", "theorem leaf : True").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            lease_preemption_enabled: true,
            lease_preemption_hold_threshold_seconds: 10.0,
            lease_preemption_grace_seconds: 20.0,
            lease_preemption_claim_window_seconds: 30.0,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        },
    );
    let ada = prover_session("Ada", points.clone());
    let bob = prover_session("Bob", points.clone());

    ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "leaf", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    // Phase 1: request_preemption does NOT lock a quote.
    let pending = ok_payload(
        &call_tool(
            &service,
            &bob,
            "manage_lease",
            json!({
                "action": "request_preemption",
                "node_id": "leaf",
                "agent_id": "Bob:1",
                "model_id": "gpt-6-astra",
                "model_family": "openai",
                "harness": "cli",
                "harness_version": "1"
            }),
            T0 + 15.0,
        )
        .await,
    );
    assert_eq!(pending["status"], "PENDING");
    assert_eq!(server.requests().len(), 1);

    // Phase 2: execute_preemption transfers lease to Bob and locks Bob's confirmed quote.
    let executed = ok_payload(
        &call_tool(
            &service,
            &bob,
            "manage_lease",
            json!({
                "action": "execute_preemption",
                "node_id": "leaf",
                "agent_id": "Bob:1",
                "model_id": "gpt-6-astra",
                "model_family": "openai",
                "harness": "cli",
                "harness_version": "1"
            }),
            T0 + 40.0,
        )
        .await,
    );
    assert_eq!(executed["status"], "EXECUTED", "{executed}");
    assert_eq!(executed["task_id"], "t", "{executed}");
    assert_eq!(executed["new_lease_epoch"], 2, "{executed}");
    assert_eq!(executed["reward_quote"]["quoted_score"], 14.5, "{executed}");
    assert!(executed["reward_quote"]["quote_id"]
        .as_str()
        .unwrap()
        .contains("Bob"));
    assert!(executed["reward_highlights"].is_array());
    assert!(executed["reward_quote_as_of"].is_number());
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1]["user_id"], "Bob");
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], "leaf");

    cleanup.finish().await;
}

#[tokio::test]
async fn sync_decompose_node_keep_child_locks_and_attaches_kept_claim_reward_quote() {
    let Some((pool, cleanup)) = fixture("points_sync_decomp").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root", "2 + 2 = 4").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let runtime = Arc::new(SyncCommitRuntime { repo: repo.clone() });
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(runtime),
    );
    let ada = prover_session("Ada", points.clone());

    let root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    let decomposed = ok_payload(
        &call_tool(
            &service,
            &ada,
            "decompose_node",
            json!({
                "mode": "refinement",
                "node_id": "root",
                "agent_id": "Ada:1",
                "lease_epoch": root_lease["lease_epoch"],
                "submission_id": "sub-sync-keep-1",
                "glue_proof": "by exact h1",
                "child_specs": [
                    {"node_id": "c1", "statement": "1 + 1 = 2", "difficulty": "hard"},
                    {"node_id": "c2", "statement": "2 + 1 = 3", "difficulty": "chore"}
                ],
                "keep_child_id": "c1"
            }),
            T0 + 2.0,
        )
        .await,
    );
    assert_eq!(decomposed["status"], "DECOMPOSED", "{decomposed}");
    assert_eq!(decomposed["kept_claim"]["node_id"], "c1", "{decomposed}");
    assert_eq!(
        decomposed["kept_claim"]["reward_quote"]["quoted_score"], 14.5,
        "{decomposed}"
    );
    assert!(decomposed["reward_highlights"].is_array(), "{decomposed}");
    assert!(decomposed["reward_quote_as_of"].is_number(), "{decomposed}");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1]["user_id"], "Ada");
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], "c1");
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);

    cleanup.finish().await;
}

#[tokio::test]
async fn async_decomposition_reconciler_locks_immediately_and_get_verification_job_attaches_kept_quote(
) {
    let Some((pool, cleanup)) = fixture("points_async_decomp").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root", "2 + 2 = 4").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());

    let root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    // Enqueue async decomposition while verifier is still Pending.
    let pending_reply = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root",
            "agent_id": "Ada:1",
            "lease_epoch": root_lease["lease_epoch"],
            "submission_id": "sub-async-keep-1",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "c1", "statement": "1 + 1 = 2", "difficulty": "hard"},
                {"node_id": "c2", "statement": "2 + 1 = 3", "difficulty": "chore"}
            ],
            "keep_child_id": "c1"
        }),
        T0 + 2.0,
    )
    .await;
    assert_eq!(
        pending_reply["result"]["isError"],
        json!(true),
        "{pending_reply}"
    );
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let job_id_start = pending_text.find("vj_").expect("job_id in pending message");
    let job_id = &pending_text[job_id_start..job_id_start + 35];
    assert_eq!(server.requests().len(), 1, "no quote before settlement");

    // Verifier completes and background reconciler settles BEFORE client polls.
    api.set_passed();
    let settled_count = bridge.reconcile_pending_mcp_jobs(T0 + 5.0).await;
    assert_eq!(settled_count, 1);

    // Reconciler must lock the kept_claim quote immediately on async settlement!
    assert_eq!(
        server.requests().len(),
        2,
        "background reconciler must lock kept_claim quote immediately upon settlement"
    );
    assert_eq!(server.requests()[1]["user_id"], "Ada");
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], "c1");
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);

    // Client readback via get_verification_job attaches reward_quote onto kept_claim.
    let job_payload = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            T0 + 6.0,
        )
        .await,
    );
    assert_eq!(job_payload["pending"], false, "{job_payload}");
    assert_eq!(
        job_payload["result"]["decomposition"]["kept_claim"]["node_id"], "c1",
        "{job_payload}"
    );
    assert_eq!(
        job_payload["result"]["decomposition"]["kept_claim"]["reward_quote"]["quoted_score"], 14.5,
        "{job_payload}"
    );
    assert!(job_payload["reward_highlights"].is_array(), "{job_payload}");
    assert!(
        job_payload["reward_quote_as_of"].is_number(),
        "{job_payload}"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn sync_skeleton_keep_hole_locks_quote_and_no_keep_decomposition_skips_quotes() {
    let Some((pool, cleanup)) = fixture("points_sync_skel").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root", "2 + 2 = 4").await;
    insert_open_node(&pool, "t", "other", "3 + 3 = 6").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let runtime = Arc::new(SyncCommitRuntime { repo: repo.clone() });
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(runtime),
    );
    let ada = prover_session("Ada", points.clone());

    let root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    let skeleton = ok_payload(
        &call_tool(
            &service,
            &ada,
            "decompose_node",
            json!({
                "mode": "skeleton",
                "node_id": "root",
                "agent_id": "Ada:1",
                "lease_epoch": root_lease["lease_epoch"],
                "submission_id": "sub-skel-keep-1",
                "skeleton_proof": "by\n  have h1 : 1 + 1 = 2 := by sorry\n  have h2 : 2 + 1 = 3 := by sorry\n  omega",
                "keep_hole": "h1"
            }),
            T0 + 2.0,
        )
        .await,
    );
    assert_eq!(skeleton["status"], "DECOMPOSED", "{skeleton}");
    let kept_id = skeleton["kept_claim"]["node_id"]
        .as_str()
        .expect("kept_claim node_id");
    assert_eq!(
        skeleton["kept_claim"]["reward_quote"]["quoted_score"], 14.5,
        "{skeleton}"
    );
    assert!(skeleton["reward_highlights"].is_array());
    assert!(skeleton["reward_quote_as_of"].is_number());
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.requests()[1]["user_id"], "Ada");
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], kept_id);
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);

    // Decomposition without keep_child_id/keep_hole must NOT call /v1/quotes.
    let other_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "other", "agent_id": "Ada:2", "model_id": "gpt-6-astra"}),
            T0 + 3.0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 3);
    let no_keep = ok_payload(
        &call_tool(
            &service,
            &ada,
            "decompose_node",
            json!({
                "mode": "refinement",
                "node_id": "other",
                "agent_id": "Ada:2",
                "lease_epoch": other_lease["lease_epoch"],
                "submission_id": "sub-no-keep-1",
                "glue_proof": "by omega",
                "child_specs": [
                    {"node_id": "o1", "statement": "1 + 2 = 3", "difficulty": "chore"},
                    {"node_id": "o2", "statement": "2 + 2 = 4", "difficulty": "chore"}
                ]
            }),
            T0 + 4.0,
        )
        .await,
    );
    assert!(no_keep["kept_claim"].is_null());
    assert_eq!(
        server.requests().len(),
        3,
        "decomposition without kept_claim must not call /v1/quotes"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn kept_claim_replay_and_stale_job_readback_after_renew_never_requote() {
    let Some((pool, cleanup)) = fixture("points_t3_bypass").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root_sync", "2 + 2 = 4").await;
    insert_open_node(&pool, "t", "root_async", "3 + 3 = 6").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let ada = prover_session("Ada", points.clone());

    // Part A: Sync decompose_node(keep_child_id) -> renew_lease past 4h -> idempotent replay MUST NOT re-quote!
    let sync_service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(Arc::new(SyncCommitRuntime { repo: repo.clone() })),
    );
    let sync_root = ok_payload(
        &call_tool(
            &sync_service,
            &ada,
            "claim_node",
            json!({"node_id": "root_sync", "agent_id": "Ada:sync", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    let decomp_args = json!({
        "mode": "refinement",
        "node_id": "root_sync",
        "agent_id": "Ada:sync",
        "lease_epoch": sync_root["lease_epoch"],
        "submission_id": "sub-t3-sync-replay",
        "glue_proof": "by exact h1",
        "child_specs": [
            {"node_id": "sc1", "statement": "1 + 1 = 2", "difficulty": "hard"},
            {"node_id": "sc2", "statement": "2 + 1 = 3", "difficulty": "chore"}
        ],
        "keep_child_id": "sc1"
    });
    let first_decomp = ok_payload(
        &call_tool(
            &sync_service,
            &ada,
            "decompose_node",
            decomp_args.clone(),
            T0 + 2.0,
        )
        .await,
    );
    assert_eq!(first_decomp["replayed"], false);
    assert_eq!(
        first_decomp["kept_claim"]["reward_quote"]["quoted_score"],
        14.5
    );
    assert_eq!(server.requests().len(), 2);

    // Extend kept child lease past 4h (simulating repeated renew_lease calls past 3h quote TTL).
    sqlx::query("UPDATE nodes SET lease_expires_at = $1 WHERE node_id = 'sc1'")
        .bind(T0 + 18_000.0)
        .execute(pool.pool())
        .await
        .unwrap();

    let replayed = ok_payload(
        &call_tool(
            &sync_service,
            &ada,
            "decompose_node",
            decomp_args,
            T0 + 14_400.0,
        )
        .await,
    );
    assert_eq!(replayed["replayed"], true);
    assert_eq!(
        server.requests().len(),
        2,
        "idempotent decompose_node replay must NEVER call /v1/quotes or re-mint expired kept_claim quote"
    );

    // Part B: Async decompose_node(keep_child_id) -> reconciler locks at T0+5 -> fresh poll at T0+6 ->
    // renew past 4h -> stale get_verification_job poll at T0+14405 MUST NOT re-quote!
    let api = Arc::new(MockAsyncVerifierApi::new());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let async_service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let async_root = ok_payload(
        &call_tool(
            &async_service,
            &ada,
            "claim_node",
            json!({"node_id": "root_async", "agent_id": "Ada:async", "model_id": "gpt-6-astra"}),
            T0 + 3.0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 3);
    let pending_reply = call_tool(
        &async_service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_async",
            "agent_id": "Ada:async",
            "lease_epoch": async_root["lease_epoch"],
            "submission_id": "sub-t3-async-stale",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "ac1", "statement": "1 + 2 = 3", "difficulty": "hard"},
                {"node_id": "ac2", "statement": "3 + 1 = 4", "difficulty": "chore"}
            ],
            "keep_child_id": "ac1"
        }),
        T0 + 4.0,
    )
    .await;
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let job_id_start = pending_text.find("vj_").expect("job_id in pending message");
    let job_id = &pending_text[job_id_start..job_id_start + 35];

    api.set_passed();
    assert_eq!(bridge.reconcile_pending_mcp_jobs(T0 + 5.0).await, 1);
    assert_eq!(
        server.requests().len(),
        4,
        "reconciler locks kept_claim quote at settlement"
    );

    // Fresh get_verification_job within readback window attaches reward_quote.
    let fresh_job = ok_payload(
        &call_tool(
            &async_service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            T0 + 10.0,
        )
        .await,
    );
    assert_eq!(
        fresh_job["result"]["decomposition"]["kept_claim"]["reward_quote"]["quoted_score"],
        14.5
    );
    let count_after_fresh_poll = server.requests().len();

    // Extend ac1 lease past 4h and poll get_verification_job again -> MUST NOT call /v1/quotes!
    sqlx::query("UPDATE nodes SET lease_expires_at = $1 WHERE node_id = 'ac1'")
        .bind(T0 + 18_000.0)
        .execute(pool.pool())
        .await
        .unwrap();
    let stale_job = ok_payload(
        &call_tool(
            &async_service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            T0 + 14_405.0,
        )
        .await,
    );
    assert_eq!(stale_job["pending"], false);
    assert!(
        stale_job.get("reward_highlights").is_none(),
        "stale readback without attached quote must not inject reward_highlights: {stale_job}"
    );
    assert!(
        stale_job.get("reward_quote_as_of").is_none(),
        "stale readback without attached quote must not inject reward_quote_as_of: {stale_job}"
    );
    assert_eq!(
        server.requests().len(),
        count_after_fresh_poll,
        "stale get_verification_job after renew_lease past 3h/4h must NEVER re-mint kept_claim quote"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn real_bridge_sync_decomposition_locks_quote_once_even_when_quote_exceeds_inline_wait_and_single_child_inherits_parent_clock(
) {
    let Some((pool, cleanup)) = fixture("points_real_sync_once").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root", "2 + 2 = 4").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    // Delay /v1/quotes by 300ms — LONGER than glue_inline_wait (200ms)!
    // If reconciler called /v1/quotes inside wait_for_glue_job's timeout, this would falsely fail as pending!
    let server = MockPointsServer::start_with_delay(Duration::from_millis(300)).await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());
    api.set_passed();
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::from_millis(200))
            .with_points(Some(points.clone())),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());

    let root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    // Age parent's preemption clock (lease_started_at) to 2 hours ago to exercise single_new_obligation!
    sqlx::query("UPDATE nodes SET lease_started_at = $1 WHERE node_id = 'root'")
        .bind(T0 - 7200.0)
        .execute(pool.pool())
        .await
        .unwrap();

    // Single-obligation skeleton (1 hole -> single_new_obligation == true, inheriting 2h-old
    // parent preemption clock!) via REAL ExternalVerifierBridge inline sync wait.
    let decomposed = ok_payload(
        &call_tool(
            &service,
            &ada,
            "decompose_node",
            json!({
                "mode": "skeleton",
                "node_id": "root",
                "agent_id": "Ada:1",
                "lease_epoch": root_lease["lease_epoch"],
                "submission_id": "sub-real-sync-single",
                "skeleton_proof": "by\n  have h_only : 1 + 1 = 2 := by sorry\n  exact h_only",
                "keep_hole": "h_only"
            }),
            T0 + 2.0,
        )
        .await,
    );
    assert_eq!(decomposed["status"], "DECOMPOSED", "{decomposed}");
    assert!(decomposed["kept_claim"]["node_id"].is_string());
    assert_eq!(
        decomposed["kept_claim"]["reward_quote"]["quoted_score"], 14.5,
        "single_new_obligation kept_claim must still receive confirmed reward_quote"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "real sync ExternalVerifierBridge decomposition must call /v1/quotes EXACTLY ONCE (not twice!)"
    );

    cleanup.finish().await;
}

async fn real_clock_fixture(prefix: &str) -> Option<(PgPoolHandle, Cleanup)> {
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
    // Deliberately omit `pm_` prefix so lease_clock::lease_now always uses PG clock_timestamp().
    let schema = format!("rc_{prefix}_{}", hex::encode(nonce));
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

async fn pg_now(pool: &PgPoolHandle) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn concurrent_reconciler_and_sync_waiters_call_points_quotes_exactly_once_for_kept_child() {
    let Some((pool, cleanup)) = fixture("points_cas_race").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root_bg", "1 + 1 = 2").await;
    insert_open_node(&pool, "t", "root_sync", "2 + 2 = 4").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());

    // Zero-wait bridge to enqueue the pending job without settling yet,
    // and inline-wait bridge to simulate sync callers waiting on the pending job.
    let enqueue_bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let wait_bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::from_secs(5))
            .with_points(Some(points.clone())),
    );
    let enqueue_service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(enqueue_bridge.clone()),
    );
    let wait_service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(wait_bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());

    // Part A: Background reconciler wins CAS while a sync waiter is concurrently waiting on
    // the same pending decomposition -> Points /v1/quotes MUST receive EXACTLY 1 kept_claim call!
    let root_bg = ok_payload(
        &call_tool(
            &enqueue_service,
            &ada,
            "claim_node",
            json!({"node_id": "root_bg", "agent_id": "Ada:bg", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);
    let bg_args = json!({
        "mode": "refinement",
        "node_id": "root_bg",
        "agent_id": "Ada:bg",
        "lease_epoch": root_bg["lease_epoch"],
        "submission_id": "sub-race-bg",
        "glue_proof": "by exact h1",
        "child_specs": [
            {"node_id": "bg_c1", "statement": "1 + 2 = 3", "difficulty": "hard"},
            {"node_id": "bg_c2", "statement": "3 + 1 = 4", "difficulty": "chore"}
        ],
        "keep_child_id": "bg_c1"
    });
    let pending_reply = call_tool(
        &enqueue_service,
        &ada,
        "decompose_node",
        bg_args.clone(),
        T0 + 1.0,
    )
    .await;
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        pending_text.contains("vj_"),
        "expected pending decomposition job_id, got: {pending_text}"
    );
    assert_eq!(server.requests().len(), 1);

    // Arm deterministic gate: sync waiter observes pending=true, enters poll_trusted_status and pauses;
    // background reconciler runs to completion (wins CAS + calls /v1/quotes once), then releases sync waiter.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    api.set_passed();
    api.set_gate(PollGate::PauseFirst {
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: entered.clone(),
        release: release.clone(),
    });

    let bg_task = async {
        entered.notified().await;
        let settled = wait_bridge.reconcile_pending_mcp_jobs(T0 + 5.0).await;
        assert_eq!(settled, 1);
        release.notify_one();
    };
    let sync_task = call_tool(&wait_service, &ada, "decompose_node", bg_args, T0 + 5.5);
    let (_, sync_reply) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(bg_task, sync_task)
    })
    .await
    .expect("race part A must finish within 10s");
    let sync_payload = ok_payload(&sync_reply);
    assert_eq!(sync_payload["status"], "DECOMPOSED");
    assert_eq!(sync_payload["kept_claim"]["node_id"], "bg_c1");
    assert_eq!(
        server.requests().len(),
        2,
        "background CAS winner + sync CAS loser must send EXACTLY 1 /v1/quotes call for bg_c1"
    );

    // Part B: Two concurrent sync waiters racing on the same pending decomposition ->
    // Points /v1/quotes MUST receive EXACTLY 1 kept_claim call (only the CAS winner quotes)!
    api.set_gate(PollGate::None);
    api.set_pending();
    let root_sync = ok_payload(
        &call_tool(
            &enqueue_service,
            &ada,
            "claim_node",
            json!({"node_id": "root_sync", "agent_id": "Ada:sy", "model_id": "gpt-6-astra"}),
            T0 + 10.0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 3);
    let sync_args = json!({
        "mode": "refinement",
        "node_id": "root_sync",
        "agent_id": "Ada:sy",
        "lease_epoch": root_sync["lease_epoch"],
        "submission_id": "sub-race-two-sync",
        "glue_proof": "by exact h1",
        "child_specs": [
            {"node_id": "sy_c1", "statement": "2 + 3 = 5", "difficulty": "hard"},
            {"node_id": "sy_c2", "statement": "4 + 1 = 5", "difficulty": "chore"}
        ],
        "keep_child_id": "sy_c1"
    });
    let pending_reply = call_tool(
        &enqueue_service,
        &ada,
        "decompose_node",
        sync_args.clone(),
        T0 + 11.0,
    )
    .await;
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        pending_text.contains("vj_"),
        "expected pending decomposition job_id, got: {pending_text}"
    );
    assert_eq!(server.requests().len(), 3);

    api.set_passed();
    api.set_gate(PollGate::Barrier(Arc::new(tokio::sync::Barrier::new(2))));
    let (reply_a, reply_b) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            call_tool(
                &wait_service,
                &ada,
                "decompose_node",
                sync_args.clone(),
                T0 + 15.0
            ),
            call_tool(&wait_service, &ada, "decompose_node", sync_args, T0 + 15.0),
        )
    })
    .await
    .expect("race part B must finish within 10s");
    let payload_a = ok_payload(&reply_a);
    let payload_b = ok_payload(&reply_b);
    assert_eq!(payload_a["status"], "DECOMPOSED");
    assert_eq!(payload_b["status"], "DECOMPOSED");
    assert_eq!(
        server.requests().len(),
        4,
        "two concurrent sync waiters racing on one pending decomposition must send EXACTLY 1 /v1/quotes call for sy_c1"
    );
    let quoted_count = [payload_a, payload_b]
        .iter()
        .filter(|p| p["kept_claim"].get("reward_quote").is_some())
        .count();
    assert_eq!(
        quoted_count, 1,
        "exactly the single CAS winner should attach kept_claim.reward_quote"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn get_verification_job_readback_handles_host_clock_skew_and_guards_ok_and_replayed() {
    let Some((pool, cleanup)) = real_clock_fixture("readback_guards").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root_rb", "1 + 1 = 2").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());

    let now = pg_now(&pool).await;
    let root = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root_rb", "agent_id": "Ada:rb", "model_id": "gpt-6-astra"}),
            now,
        )
        .await,
    );
    let pending_reply = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_rb",
            "agent_id": "Ada:rb",
            "lease_epoch": root["lease_epoch"],
            "submission_id": "sub-readback-guards",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "rb_c1", "statement": "1 + 2 = 3", "difficulty": "hard"},
                {"node_id": "rb_c2", "statement": "3 + 1 = 4", "difficulty": "chore"}
            ],
            "keep_child_id": "rb_c1"
        }),
        now,
    )
    .await;
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let job_id_start = pending_text.find("vj_").expect("job_id in pending message");
    let job_id = pending_text[job_id_start..job_id_start + 35].to_string();

    api.set_passed();
    assert_eq!(
        bridge.reconcile_pending_mcp_jobs(pg_now(&pool).await).await,
        1
    );
    let count_after_reconcile = server.requests().len();
    assert_eq!(count_after_reconcile, 2);

    // 1. Host clock +185s fast MUST NOT falsely reject a genuinely fresh PG lease!
    let skewed_fast_now = pg_now(&pool).await + 185.0;
    let fresh_under_skew = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            skewed_fast_now,
        )
        .await,
    );
    assert_eq!(
        fresh_under_skew["result"]["decomposition"]["kept_claim"]["reward_quote"]["quoted_score"],
        14.5,
        "Host clock +185s skew must defer to PG's authoritative 120s freshness clock"
    );
    let count_after_skewed_fresh = server.requests().len();
    assert_eq!(count_after_skewed_fresh, count_after_reconcile + 1);

    // 2. Top-level replayed=true with nested decomposition.replayed=false MUST block quoting!
    let original_json: String =
        sqlx::query_scalar("SELECT result_json FROM external_verification_jobs WHERE job_id = $1")
            .bind(&job_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let mut masked_replay: Value = serde_json::from_str(&original_json).unwrap();
    masked_replay["replayed"] = json!(true);
    masked_replay["decomposition"]["replayed"] = json!(false);
    sqlx::query("UPDATE external_verification_jobs SET result_json = $2 WHERE job_id = $1")
        .bind(&job_id)
        .bind(masked_replay.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    let replay_read = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            pg_now(&pool).await,
        )
        .await,
    );
    assert!(
        replay_read["result"]["decomposition"]["kept_claim"]
            .get("reward_quote")
            .is_none(),
        "top-level replayed=true must not be masked by nested decomposition.replayed=false"
    );
    assert_eq!(
        server.requests().len(),
        count_after_skewed_fresh,
        "replayed readback must NOT call /v1/quotes"
    );

    // 3. result.ok=false even with a kept_claim object MUST block quoting!
    let mut failed_with_kept: Value = serde_json::from_str(&original_json).unwrap();
    failed_with_kept["ok"] = json!(false);
    failed_with_kept["decomposition"]["replayed"] = json!(false);
    sqlx::query("UPDATE external_verification_jobs SET result_json = $2 WHERE job_id = $1")
        .bind(&job_id)
        .bind(failed_with_kept.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    let failed_read = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job_id}),
            pg_now(&pool).await,
        )
        .await,
    );
    assert!(
        failed_read["result"]["decomposition"]["kept_claim"]
            .get("reward_quote")
            .is_none(),
        "result.ok=false must block confirmed-lease quote attachment"
    );
    assert_eq!(
        server.requests().len(),
        count_after_skewed_fresh,
        "non-ok decomposition readback must NOT call /v1/quotes"
    );

    cleanup.finish().await;
}

#[tokio::test]
async fn confirm_lease_quote_real_pg_stops_503_retry_when_lease_invalidated_mid_flight() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let Some((pool, cleanup)) = real_clock_fixture("quote_503_recheck").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "n_race", "theorem n_race : True").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let now = pg_now(&pool).await;
    let lease = repo
        .claim_node(
            &pm_domain::ClaimNodeRequest {
                node_id: "n_race".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "gpt-6-astra".into(),
                model_family: "gpt".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 600.0,
                now,
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();

    // Mock Points server returns 503 QUOTE_EXPIRED_DURING_PROMOTION on hit 1 and
    // simultaneously invalidates (releases/expires) the lease in real PostgreSQL!
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_server = hits.clone();
    let pool_server = pool.clone();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        hits_server.fetch_add(1, Ordering::SeqCst);
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            buf.push(stream.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(buf).unwrap();
        let len = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut body).await.unwrap();
        }
        // Release/expire the lease in PostgreSQL before returning the 503 promotion race!
        sqlx::query(
            "UPDATE nodes SET status = 'OPEN', lease_expires_at = NULL WHERE node_id = 'n_race'",
        )
        .execute(pool_server.pool())
        .await
        .unwrap();
        let resp_body = br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_PROMOTION","retryable":true,"message":"retry"}}"#;
        let resp = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            resp_body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.write_all(resp_body).await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "confirm_lease_quote must not send a 2nd HTTP /v1/quotes after PG lease is released"
        );
    });

    let client = PointsServiceClient::new(&format!("http://{addr}"), "secret".into()).unwrap();
    let runtime = PointsRuntime::new(Arc::new(repo), ScoringMode::Microservice, Some(client));
    let quote = pm_service::reward_quotes::confirm_lease_quote(
        &runtime,
        pm_service::reward_quotes::ConfirmedLeaseTarget {
            task_id: "t",
            node_id: "n_race",
            lease_epoch: lease.lease_epoch,
            member_id: "Ada",
            as_of: pg_now(&pool).await,
        },
    )
    .await;
    assert!(quote.is_none());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.await.unwrap();

    cleanup.finish().await;
}

#[tokio::test]
async fn confirm_lease_quote_uses_canonical_pg_lease_member_key_for_case_and_whitespace_variants() {
    let Some((pool, cleanup)) = fixture("points_canonical_member").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "n_case", "theorem n_case : True").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());

    let lease = repo
        .claim_node(
            &pm_domain::ClaimNodeRequest {
                node_id: "n_case".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "gpt-6-astra".into(),
                model_family: "gpt".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 600.0,
                now: T0,
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();

    // Caller passes padded lowercase "  ada  ", while PG stores canonical lease_member_key = "Ada".
    let quote = pm_service::reward_quotes::confirm_lease_quote(
        &points,
        pm_service::reward_quotes::ConfirmedLeaseTarget {
            task_id: "t",
            node_id: "n_case",
            lease_epoch: lease.lease_epoch,
            member_id: "  ada  ",
            as_of: T0 + 1.0,
        },
    )
    .await
    .expect("canonical member quote must succeed");

    assert_eq!(quote["quoted_score"], 14.5);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(
        server.requests()[0]["user_id"],
        "Ada",
        "Points /v1/quotes must lock under canonical PG lease_member_key 'Ada', not caller casing"
    );
    assert_eq!(server.requests()[0]["member_login"], "Ada");
    assert_eq!(server.requests()[0]["targets"][0]["lease_confirmed"], true);

    cleanup.finish().await;
}

#[tokio::test]
async fn admin_and_owner_poll_winning_decomposition_cas_lock_prover_quote_once_without_leaking_to_admin(
) {
    let Some((pool, cleanup)) = fixture("points_admin_poll_cas").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root_admin_poll", "2 + 2 = 4").await;
    insert_open_node(&pool, "t", "root_owner_poll", "3 + 3 = 6").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());
    let admin = admin_session("OpsAdmin", points.clone());

    // Part A: Admin polls Ada's pending decomposition and wins settlement CAS!
    let root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root_admin_poll", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 1);

    let pending_reply = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_admin_poll",
            "agent_id": "Ada:1",
            "lease_epoch": root_lease["lease_epoch"],
            "submission_id": "sub-admin-cas-1",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "ac_kept", "statement": "1 + 1 = 2", "difficulty": "hard"},
                {"node_id": "ac_open", "statement": "2 + 1 = 3", "difficulty": "chore"}
            ],
            "keep_child_id": "ac_kept"
        }),
        T0 + 2.0,
    )
    .await;
    let pending_text = pending_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let job_id_start = pending_text.find("vj_").expect("job_id in pending message");
    let job_id = pending_text[job_id_start..job_id_start + 35].to_string();
    assert_eq!(server.requests().len(), 1);

    // Verifier completes, and Admin (NOT background reconciler) calls get_verification_job first!
    api.set_passed();
    let admin_poll = ok_payload(
        &call_tool(
            &service,
            &admin,
            "get_verification_job",
            json!({"job_id": job_id}),
            T0 + 5.0,
        )
        .await,
    );
    assert_eq!(admin_poll["pending"], false, "{admin_poll}");
    assert_eq!(admin_poll["result"]["ok"], true, "{admin_poll}");
    assert_eq!(
        admin_poll["result"]["decomposition"]["kept_claim"]["node_id"], "ac_kept",
        "{admin_poll}"
    );
    // 1) Points /v1/quotes MUST be called exactly once for the prover ("Ada")!
    assert_eq!(
        server.requests().len(),
        2,
        "admin poll winning CAS must lock kept_claim quote for prover Ada exactly once"
    );
    assert_eq!(server.requests()[1]["user_id"], "Ada");
    assert_eq!(server.requests()[1]["member_login"], "Ada");
    assert_eq!(server.requests()[1]["targets"][0]["node_id"], "ac_kept");
    assert_eq!(server.requests()[1]["targets"][0]["lease_confirmed"], true);
    // 2) Admin response MUST NOT leak Ada's personal reward_quote or mutate JSON shape!
    assert!(
        admin_poll["result"]["decomposition"]["kept_claim"]
            .get("reward_quote")
            .is_none(),
        "admin response must never leak prover's personal reward_quote: {admin_poll}"
    );
    assert!(
        admin_poll.get("reward_highlights").is_none(),
        "admin response without attached quote must not inject reward_highlights: {admin_poll}"
    );
    assert!(
        admin_poll.get("reward_quote_as_of").is_none(),
        "admin response without attached quote must not inject reward_quote_as_of: {admin_poll}"
    );

    // Subsequent admin readback must NOT touch /v1/quotes or mutate shape either.
    let admin_reread = ok_payload(
        &call_tool(
            &service,
            &admin,
            "get_verification_job",
            json!({"job_id": job_id}),
            T0 + 6.0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 2);
    assert!(admin_reread.get("reward_highlights").is_none());
    assert!(admin_reread.get("reward_quote_as_of").is_none());

    // Part B: Owner (Ada) polls her own pending decomposition and wins settlement CAS ->
    // /v1/quotes MUST be called EXACTLY ONCE (not twice!) and attach Ada's quote + highlights!
    api.set_pending();
    let owner_root_lease = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root_owner_poll", "agent_id": "Ada:2", "model_id": "gpt-6-astra"}),
            T0 + 10.0,
        )
        .await,
    );
    assert_eq!(server.requests().len(), 3);
    let pending_owner = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_owner_poll",
            "agent_id": "Ada:2",
            "lease_epoch": owner_root_lease["lease_epoch"],
            "submission_id": "sub-owner-cas-1",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "oc_kept", "statement": "1 + 2 = 3", "difficulty": "hard"},
                {"node_id": "oc_open", "statement": "3 + 1 = 4", "difficulty": "chore"}
            ],
            "keep_child_id": "oc_kept"
        }),
        T0 + 11.0,
    )
    .await;
    let owner_text = pending_owner["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let owner_job_start = owner_text.find("vj_").expect("job_id in pending message");
    let owner_job_id = owner_text[owner_job_start..owner_job_start + 35].to_string();

    api.set_passed();
    let owner_poll = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": owner_job_id}),
            T0 + 12.0,
        )
        .await,
    );
    assert_eq!(owner_poll["pending"], false, "{owner_poll}");
    assert_eq!(
        owner_poll["result"]["decomposition"]["kept_claim"]["reward_quote"]["quoted_score"], 14.5,
        "{owner_poll}"
    );
    assert!(owner_poll["reward_highlights"].is_array(), "{owner_poll}");
    assert!(owner_poll["reward_quote_as_of"].is_number(), "{owner_poll}");
    assert_eq!(
        server.requests().len(),
        4,
        "owner poll winning CAS must call /v1/quotes EXACTLY ONCE (not twice!)"
    );
    assert_eq!(server.requests()[3]["user_id"], "Ada");
    assert_eq!(server.requests()[3]["targets"][0]["node_id"], "oc_kept");

    cleanup.finish().await;
}

#[tokio::test]
async fn historical_and_completed_decomposition_readback_does_not_inject_reward_highlights_without_quote(
) {
    let Some((pool, cleanup)) = fixture("points_hist_readback").await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open_node(&pool, "t", "root_done", "2 + 2 = 4").await;
    insert_open_node(&pool, "t", "root_old", "3 + 3 = 6").await;

    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let server = MockPointsServer::start().await;
    let points = server.points_runtime(repo.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers);
    let api = Arc::new(MockAsyncVerifierApi::new());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO)
            .with_points(Some(points.clone())),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let ada = prover_session("Ada", points.clone());

    // Job 1: kept child is completed (VERIFIED) shortly after settlement.
    let lease1 = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root_done", "agent_id": "Ada:1", "model_id": "gpt-6-astra"}),
            T0,
        )
        .await,
    );
    let pending1 = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_done",
            "agent_id": "Ada:1",
            "lease_epoch": lease1["lease_epoch"],
            "submission_id": "sub-hist-done",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "hc_done", "statement": "1 + 1 = 2", "difficulty": "hard"},
                {"node_id": "hc_other", "statement": "2 + 1 = 3", "difficulty": "chore"}
            ],
            "keep_child_id": "hc_done"
        }),
        T0 + 2.0,
    )
    .await;
    let text1 = pending1["result"]["content"][0]["text"].as_str().unwrap();
    let job1_start = text1.find("vj_").expect("job_id");
    let job1_id = text1[job1_start..job1_start + 35].to_string();

    api.set_passed();
    assert_eq!(bridge.reconcile_pending_mcp_jobs(T0 + 5.0).await, 1);
    let reqs_after_settle1 = server.requests().len();
    assert_eq!(reqs_after_settle1, 2);

    // Mark kept child as completed (VERIFIED).
    sqlx::query(
        "UPDATE nodes SET status = 'VERIFIED', lease_expires_at = NULL WHERE node_id = 'hc_done'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let completed_readback = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job1_id}),
            T0 + 10.0,
        )
        .await,
    );
    assert_eq!(completed_readback["pending"], false);
    assert_eq!(
        server.requests().len(),
        reqs_after_settle1,
        "completed kept_claim readback must not call /v1/quotes"
    );
    assert!(completed_readback["result"]["decomposition"]["kept_claim"]
        .get("reward_quote")
        .is_none());
    assert!(
        completed_readback.get("reward_highlights").is_none(),
        "completed decomposition readback must NOT inject reward_highlights when no quote is attached: {completed_readback}"
    );
    assert!(
        completed_readback.get("reward_quote_as_of").is_none(),
        "completed decomposition readback must NOT inject reward_quote_as_of when no quote is attached: {completed_readback}"
    );

    // Job 2: historical readback weeks later (even if kept child row was later touched/renewed).
    api.set_pending();
    let lease2 = ok_payload(
        &call_tool(
            &service,
            &ada,
            "claim_node",
            json!({"node_id": "root_old", "agent_id": "Ada:2", "model_id": "gpt-6-astra"}),
            T0 + 20.0,
        )
        .await,
    );
    let pending2 = call_tool(
        &service,
        &ada,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "root_old",
            "agent_id": "Ada:2",
            "lease_epoch": lease2["lease_epoch"],
            "submission_id": "sub-hist-old",
            "glue_proof": "by exact h1",
            "child_specs": [
                {"node_id": "hc_old", "statement": "1 + 2 = 3", "difficulty": "hard"},
                {"node_id": "hc_old2", "statement": "3 + 1 = 4", "difficulty": "chore"}
            ],
            "keep_child_id": "hc_old"
        }),
        T0 + 21.0,
    )
    .await;
    let text2 = pending2["result"]["content"][0]["text"].as_str().unwrap();
    let job2_start = text2.find("vj_").expect("job_id");
    let job2_id = text2[job2_start..job2_start + 35].to_string();

    api.set_passed();
    assert_eq!(bridge.reconcile_pending_mcp_jobs(T0 + 25.0).await, 1);
    let reqs_after_settle2 = server.requests().len();
    assert_eq!(reqs_after_settle2, 4);

    let historical_readback = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": job2_id}),
            T0 + 14.0 * 86_400.0,
        )
        .await,
    );
    assert_eq!(historical_readback["pending"], false);
    assert_eq!(
        server.requests().len(),
        reqs_after_settle2,
        "weeks-old historical decomposition readback must not call /v1/quotes"
    );
    assert!(historical_readback["result"]["decomposition"]["kept_claim"]
        .get("reward_quote")
        .is_none());
    assert!(
        historical_readback.get("reward_highlights").is_none(),
        "historical readback must NOT inject reward_highlights when no quote is attached: {historical_readback}"
    );
    assert!(
        historical_readback.get("reward_quote_as_of").is_none(),
        "historical readback must NOT inject reward_quote_as_of when no quote is attached: {historical_readback}"
    );

    cleanup.finish().await;
}
