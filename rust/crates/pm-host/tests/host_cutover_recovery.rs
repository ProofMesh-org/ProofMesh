//! Track 10B / #890. Real-process Host restart and cutover recovery coverage.
//!
//! Every test uses a private migrated PostgreSQL schema and real `pm-host`
//! children. The schema is removed by the parent test task after the child
//! task exits, including when an assertion panics.

use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use std::{
    env,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::time::sleep;

const MEMBER: &str = "Ada";
const AGENT: &str = "Ada:host-cutover";
const TASK_MODULE: &str = "Conjectures.Area.Name";
const TASK_STATEMENT: &str = "theorem recovery : True";
const CHECKPOINT: &str = "by trivial";
const CHECKPOINT_SUBMISSION: &str = "checkpoint-recovery-1";
const PROOF_SUBMISSION: &str = "proof-recovery-1";

struct Host {
    child: Child,
    addr: SocketAddr,
    client: Client,
    secret: String,
}

struct VerifierStub {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl VerifierStub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind verifier stub");
        let addr = listener.local_addr().expect("read verifier stub address");
        listener
            .set_nonblocking(true)
            .expect("set verifier stub nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            const MAX_REQUEST_BYTES: usize = 64 * 1024;
            while !thread_stop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set verifier stub read timeout");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let mut header_end = None;
                while header_end.is_none() && request.len() < MAX_REQUEST_BYTES {
                    let Ok(read) = stream.read(&mut buffer) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    header_end = request.windows(4).position(|window| window == b"\r\n\r\n");
                }
                let content_length = header_end
                    .and_then(|end| {
                        request[..end]
                            .split(|byte| *byte == b'\n')
                            .find_map(|line| {
                                let line = std::str::from_utf8(line).ok()?.trim();
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                    })
                    .unwrap_or(0);
                let body_start = header_end.map_or(request.len(), |end| end + 4);
                let body_end = body_start.saturating_add(content_length);
                while header_end.is_some()
                    && request.len() < body_end
                    && request.len() < MAX_REQUEST_BYTES
                {
                    let Ok(read) = stream.read(&mut buffer) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = header_end
                    .filter(|_| content_length <= MAX_REQUEST_BYTES)
                    .filter(|_| request.len() >= body_end)
                    .and_then(|_| {
                        serde_json::from_slice::<Value>(&request[body_start..body_end]).ok()
                    });
                let valid = body.is_some();
                let response = if let Some(body) = body {
                    let request_id = body["request"]["request_id"]
                        .as_str()
                        .unwrap_or("stub-request");
                    json!({"status":"enqueued","request_id":request_id}).to_string()
                } else {
                    json!({"error":"invalid request"}).to_string()
                };
                let status = if valid { "200 OK" } else { "400 Bad Request" };
                let wire = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                );
                let _ = stream.write_all(wire.as_bytes());
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for VerifierStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn host_command(dsn: &str, schema: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pm-host"));
    command
        .env_clear()
        .env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_RUST_PG_SCHEMA", schema);
    if let Some(system_root) = env::var_os("SYSTEMROOT") {
        command.env("SYSTEMROOT", system_root);
    }
    command
}

impl Host {
    async fn start(dsn: &str, schema: &str, verifier_url: &str) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0")
            .expect("allocate Host port")
            .local_addr()
            .expect("read Host port");
        let secret = generate_entity_id("host").expect("generate Host token suffix");
        let member_tokens = format!("Plan:Plan-{secret}:planner;{MEMBER}:Ada-{secret}:prover");
        let child = host_command(dsn, schema)
            .env("PROOFMESH_RUST_BIND", addr.to_string())
            .env("PROOFMESH_RUST_ROUTES", "health,mcp,live")
            .env("PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS", "true")
            .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
            .env("PROOFMESH_RUST_BACKEND", "mock")
            .env("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "0")
            .env("PM_VERIFY_URL", verifier_url)
            .env(
                "PM_VERIFY_SUBMIT_TOKEN",
                "test-submit-token-890-0123456789abcdef",
            )
            .env(
                "PM_VERIFY_RECEIPT_KEY",
                "test-receipt-key-890-0123456789abcdef",
            )
            .env("PM_VERIFY_WORKER_ID", "recovery-stub")
            .env("PROOFMESH_RUST_MEMBER_TOKENS", member_tokens)
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start pm-host");
        let host = Self {
            child,
            addr,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .expect("build HTTP client"),
            secret,
        };
        let mut host = host;
        host.wait_until_healthy().await;
        host
    }

    fn token(&self, member: &str) -> String {
        match member {
            "Plan" => format!("Plan-{}", self.secret),
            MEMBER => format!("Ada-{}", self.secret),
            other => panic!("unknown test member {other}"),
        }
    }

    fn request(&self, member: &str, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("http://{}{}", self.addr, path))
            .bearer_auth(self.token(member))
    }

    async fn call(
        &self,
        member: &str,
        method: Method,
        path: &str,
        body: Option<&Value>,
        expected: StatusCode,
    ) -> Value {
        let mut request = self.request(member, method.clone(), path);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.expect("send Host request");
        let status = response.status();
        let text = response.text().await.expect("read Host response");
        assert_eq!(status, expected, "{member} {method} {path}: {text}");
        if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|error| {
                panic!("invalid JSON from {member} {method} {path}: {error}: {text}")
            })
        }
    }

    async fn wait_until_healthy(&mut self) {
        // `origin/dev` exposes the readiness-backed health contract at
        // `/api/health`. This is the native Host equivalent of the requested
        // health/readiness probe for this branch.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                self.child.try_wait().expect("poll Host startup").is_none(),
                "pm-host exited during startup"
            );
            if let Ok(response) = self
                .request(MEMBER, Method::GET, "/api/health")
                .send()
                .await
            {
                if response.status() == StatusCode::OK {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "pm-host did not become healthy");
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn mcp(&self, member: &str, name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        let reply = self
            .call(member, Method::POST, "/mcp", Some(&request), StatusCode::OK)
            .await;
        assert!(reply.get("error").is_none(), "MCP RPC error: {reply}");
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "MCP tool error: {reply}");
        serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .expect("MCP tool JSON text"),
        )
        .expect("decode MCP tool result")
    }

    async fn mcp_error(&self, member: &str, name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        let reply = self
            .call(member, Method::POST, "/mcp", Some(&request), StatusCode::OK)
            .await;
        assert!(
            reply.get("error").is_none(),
            "unexpected MCP RPC error: {reply}"
        );
        assert_eq!(reply["result"]["isError"], true, "expected MCP tool error");
        reply
    }

    async fn live(&self) -> Value {
        self.call(
            MEMBER,
            Method::GET,
            "/api/cluster/live?public=0",
            None,
            StatusCode::OK,
        )
        .await
    }

    fn stop_gracefully(&mut self) {
        #[cfg(unix)]
        unsafe {
            assert_eq!(libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM), 0);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        self.child.wait().expect("wait for graceful Host shutdown");
    }

    fn kill_abruptly(&mut self) {
        self.child.kill().expect("SIGKILL Host");
        self.child.wait().expect("wait for killed Host");
    }
}

async fn migrate_schema(dsn: &str, schema: &str) {
    let status = host_command(dsn, schema)
        .arg("--migrate")
        .status()
        .expect("run pm-host --migrate");
    assert!(status.success(), "pm-host --migrate failed with {status}");
}

async fn create_fixture() -> Option<(String, PgPoolHandle, String, VerifierStub)> {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        eprintln!("Skipping Host cutover recovery test (PROOFMESH_DATABASE_URL unset)");
        return None;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect PG16 test database");
    let schema = generate_entity_id("pm_cutover").expect("generate test schema");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .expect("create isolated test schema");
    migrate_schema(&dsn, &schema).await;
    Some((dsn, admin, schema, VerifierStub::start()))
}

async fn finish_fixture(admin: PgPoolHandle, schema: &str) {
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop isolated test schema");
    admin.close().await;
}

async fn seed_task(host: &Host) -> (String, String) {
    let task_id = generate_entity_id("task").expect("generate task id");
    let node_id = generate_entity_id("node").expect("generate node id");
    let created = host
        .mcp(
            "Plan",
            "manage_task",
            json!({
                "action": "create",
                "task_id": task_id,
                "root_node_id": node_id,
                "module_name": TASK_MODULE,
                "frozen_statement": TASK_STATEMENT,
                "imports": ["Init"],
                "backend": "lean"
            }),
        )
        .await;
    assert_eq!(created["task_id"], task_id);
    (task_id, node_id)
}

async fn claim(host: &Host, node_id: &str) -> Value {
    host.mcp(
        MEMBER,
        "claim_node",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "model_id": "gpt-6-luna",
            "model_family": "recovery-test",
            "harness": "pm-host-integration",
            "harness_version": "1"
        }),
    )
    .await
}

async fn checkpoint(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "save_checkpoint",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "lease_epoch": lease_epoch,
            "version": 1,
            "checkpoint": CHECKPOINT,
            "submission_id": CHECKPOINT_SUBMISSION
        }),
    )
    .await
}

async fn renew(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "manage_lease",
        json!({"action": "renew", "node_id": node_id, "agent_id": AGENT, "lease_epoch": lease_epoch}),
    )
    .await
}

async fn submit_proof(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "submit_proof",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "lease_epoch": lease_epoch,
            "submission_id": PROOF_SUBMISSION,
            "proof_body": "by trivial",
            "helpers": "",
            "imports": ["Init"],
            "input_tokens": 1,
            "output_tokens": 1
        }),
    )
    .await
}

async fn assert_live_claim(host: &Host) {
    let snapshot = host.live().await;
    assert_eq!(
        snapshot["online"]["provers"]["active_leased_nodes"], 1,
        "{snapshot}"
    );
    let members = snapshot["online"]["provers"]["members"]
        .as_array()
        .expect("live prover members");
    let ada = members
        .iter()
        .find(|member| member["member"] == MEMBER)
        .expect("Ada in live snapshot");
    assert_eq!(ada["active_leased_nodes"], 1, "{snapshot}");
}

async fn durable_state(pool: &PgPoolHandle, task_id: &str, node_id: &str) -> (String, i32, i64) {
    let row: (String, i32, i64) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_epoch, count(*) OVER ()
         FROM nodes WHERE task_id=$1 AND node_id=$2",
    )
    .bind(task_id)
    .bind(node_id)
    .fetch_one(pool.pool())
    .await
    .expect("read durable node state");
    row
}

async fn durable_counts(pool: &PgPoolHandle, node_id: &str) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM nodes WHERE node_id=$1),
            (SELECT count(*) FROM contribution_sessions WHERE node_id=$1 AND outcome='ACTIVE'),
            (SELECT count(*) FROM external_verification_jobs WHERE node_id=$1 AND submission_id=$2),
            (SELECT count(*) FROM submission_receipts WHERE node_id=$1)",
    )
    .bind(node_id)
    .bind(PROOF_SUBMISSION)
    .fetch_one(pool.pool())
    .await
    .expect("read durable recovery counts")
}

async fn run_fixture<F, Fut>(exercise: F)
where
    F: FnOnce(String, PgPoolHandle, String, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Some((dsn, admin, schema, verifier)) = create_fixture().await else {
        return;
    };
    let cleanup_schema = schema.clone();
    let verifier_url = verifier.url();
    let exercise_pool =
        PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .expect("connect isolated exercise pool");
    let outcome = tokio::spawn(exercise(dsn, exercise_pool, schema, verifier_url)).await;
    drop(verifier);
    finish_fixture(admin, &cleanup_schema).await;
    outcome.expect("Host recovery exercise task")
}

#[tokio::test]
async fn graceful_rolling_cutover_preserves_mcp_leases_checkpoints_and_live_snapshot() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let started = Instant::now();
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let health = host_a
            .call(MEMBER, Method::GET, "/api/health", None, StatusCode::OK)
            .await;
        assert!(health.is_object(), "health response: {health}");
        let (task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        assert_eq!(lease["node_id"], node_id);
        assert_eq!(lease["claimed_by"], AGENT);
        assert_eq!(lease["lease_epoch"], 1);
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        let saved = checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_eq!(saved["replayed"], false);
        assert_live_claim(&host_a).await;

        let cutover_ready = Instant::now();
        let mut host_b = Host::start(&dsn, &schema, &verifier_url).await;
        host_b.wait_until_healthy().await;
        assert!(
            cutover_ready.elapsed() < Duration::from_secs(5),
            "candidate readiness exceeded 5s: {:?}",
            cutover_ready.elapsed()
        );
        host_a.stop_gracefully();

        let renewed = renew(&host_b, &node_id, lease_epoch).await;
        assert_eq!(renewed["node_id"], node_id);
        assert_eq!(renewed["lease_epoch"], lease_epoch);
        let replayed_checkpoint = checkpoint(&host_b, &node_id, lease_epoch).await;
        assert_eq!(replayed_checkpoint["replayed"], true);
        assert_live_claim(&host_b).await;
        let proof = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(proof["status"], "QUEUED");
        let proof_replay = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(proof_replay["job_id"], proof["job_id"]);
        let claim_replay = host_b
            .mcp_error(
                MEMBER,
                "claim_node",
                json!({
                    "node_id": node_id,
                    "agent_id": AGENT,
                    "model_id": "gpt-6-luna",
                    "model_family": "recovery-test",
                    "harness": "pm-host-integration",
                    "harness_version": "1"
                }),
            )
            .await;
        assert!(claim_replay["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not claimable"));

        let (checkpoint_text, epoch, node_count) = durable_state(&pool, &task_id, &node_id).await;
        assert_eq!(checkpoint_text, CHECKPOINT);
        assert_eq!(epoch, 1);
        assert_eq!(node_count, 1);
        assert_eq!(durable_counts(&pool, &node_id).await.0, 1);
        eprintln!(
            "graceful_rolling_cutover_ms={}",
            started.elapsed().as_millis()
        );
    })
    .await;
}

#[tokio::test]
async fn abrupt_sigkill_failover_recovers_within_five_seconds_with_idempotent_replay() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let (task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;

        let failover_started = Instant::now();
        host_a.kill_abruptly();
        let host_b = Host::start(&dsn, &schema, &verifier_url).await;
        let recovered = failover_started.elapsed();
        assert!(
            recovered < Duration::from_secs(5),
            "SIGKILL failover exceeded 5s: {recovered:?}"
        );
        renew(&host_b, &node_id, lease_epoch).await;
        assert_live_claim(&host_b).await;
        let proof = submit_proof(&host_b, &node_id, lease_epoch).await;
        let replay = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(replay["job_id"], proof["job_id"]);

        let (checkpoint_text, epoch, node_count) = durable_state(&pool, &task_id, &node_id).await;
        assert_eq!(checkpoint_text, CHECKPOINT);
        assert_eq!(epoch, 1);
        assert_eq!(node_count, 1);
        let (nodes, sessions, jobs, receipts) = durable_counts(&pool, &node_id).await;
        assert_eq!((nodes, sessions, jobs), (1, 1, 1));
        assert_eq!(receipts, 1);
        eprintln!("abrupt_sigkill_failover_ms={}", recovered.as_millis());
    })
    .await;
}

#[tokio::test]
async fn failed_candidate_startup_does_not_disrupt_active_host() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let (_task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;

        let invalid_addr = TcpListener::bind("127.0.0.1:0")
            .expect("allocate invalid candidate port")
            .local_addr()
            .expect("read invalid candidate port");
        let mut candidate = host_command(
            "postgresql://invalid:invalid@127.0.0.1:1/invalid?connect_timeout=1",
            "pm_candidate_missing_890",
        )
        .env("PROOFMESH_RUST_BIND", invalid_addr.to_string())
        .env("PROOFMESH_RUST_ROUTES", "health,mcp,live")
        .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
        .env("PROOFMESH_RUST_BACKEND", "mock")
        .env("PM_VERIFY_URL", &verifier_url)
        .env(
            "PM_VERIFY_SUBMIT_TOKEN",
            "test-submit-token-890-0123456789abcdef",
        )
        .env(
            "PM_VERIFY_RECEIPT_KEY",
            "test-receipt-key-890-0123456789abcdef",
        )
        .env("PM_VERIFY_WORKER_ID", "recovery-stub")
        .env(
            "PROOFMESH_RUST_MEMBER_TOKENS",
            format!("Ada:{}:prover", host_a.secret),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start failed candidate");
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if candidate
                .try_wait()
                .expect("poll failed candidate")
                .is_some()
            {
                break;
            }
            if Instant::now() >= deadline {
                let _ = candidate.kill();
                let _ = candidate.wait();
                panic!("failed candidate did not exit");
            }
            sleep(Duration::from_millis(20)).await;
        }
        let output = candidate
            .wait_with_output()
            .expect("collect failed candidate output");
        assert!(
            !output.status.success(),
            "invalid candidate unexpectedly succeeded"
        );

        host_a.wait_until_healthy().await;
        renew(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;
        let proof = submit_proof(&host_a, &node_id, lease_epoch).await;
        let replay = submit_proof(&host_a, &node_id, lease_epoch).await;
        assert_eq!(replay["job_id"], proof["job_id"]);
        assert_eq!(durable_counts(&pool, &node_id).await.0, 1);
    })
    .await;
}
