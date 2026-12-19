//! Real isolated-stack exploration handoff drill (#725 1C / 2A / 2B).
//!
//! This launches the pinned compatibility Python Host and the current Rust
//! `pm-host` over a fresh PostgreSQL schema, then drives the public Rust Host
//! `/mcp` and `/api/research/projects` HTTP endpoints with member tokens.
//! Fixtures create only identities, two test tasks and a project config; all
//! work orders, claims, events, decisions, handoffs and receipts are produced
//! through real service calls. The verifier is the compatibility Host's mock
//! backend: this is a protocol drill, not a Lean proof or a real model run.

use pm_service::research_loop::{
    LoopBudget, LoopReceipt, LoopScope, LoopState, PendingWrite, StateLock,
};
use reqwest::{redirect::Policy, Client, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use std::env;
use std::error::Error;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

type DrillResult<T> = std::result::Result<T, String>;
const STARTUP: Duration = Duration::from_secs(20);
const MODEL_B: &str = "gpt-5.4";
const PROJECT_ID: &str = "parity-725";
const PROJECT_VERSION: &str = "ci-725-v1";
const TARGET_TASK: &str = "ci725_target";
const BOUNDARY_TASK: &str = "ci725_boundary";
const TARGET_ROOT: &str = "root_target";
const BOUNDARY_ROOT: &str = "root_boundary";
const PLANNER_AGENT: &str = "ci_planner";
const AGENT_A: &str = "ci_prover_a:agent_a";
const AGENT_B: &str = "ci_prover_b:agent_b";
const AGENT_C: &str = "ci_prover_c:agent_c";
const AGENT_SOLO: &str = "ci_prover_solo:agent_solo";

pub struct DrillOptions {
    pub pm_host: PathBuf,
    pub compat_checkout: PathBuf,
    pub trace: Option<PathBuf>,
}

fn nonce(bytes: usize) -> DrillResult<String> {
    let mut random = vec![0; bytes];
    getrandom::getrandom(&mut random).map_err(|e| format!("fixture randomness: {e}"))?;
    Ok(hex::encode(random))
}

fn port() -> DrillResult<u16> {
    TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("bind ephemeral port: {e}"))?
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|e| format!("read ephemeral port: {e}"))
}

fn clear_env(cmd: &mut Command) {
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PROOFMESH_") {
            cmd.env_remove(key);
        }
    }
}

fn host_command(exe: &Path, dsn: &str, schema: &str) -> Command {
    let mut cmd = Command::new(exe);
    clear_env(&mut cmd);
    cmd.env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_DB_SCHEMA", schema);
    cmd
}

async fn start(mut cmd: Command, port: u16, name: &str) -> DrillResult<Child> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("start {name}: {e}"))?;
    let ready = timeout(STARTUP, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("{name} exited during startup ({status})"));
            }
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    match ready {
        Ok(Ok(())) => Ok(child),
        Ok(Err(error)) => {
            let _ = child.kill().await;
            Err(error)
        }
        Err(_) => {
            let _ = child.kill().await;
            Err(format!("{name} did not listen within {STARTUP:?}"))
        }
    }
}

struct Trace {
    file: Option<PathBuf>,
    seq: u64,
}

impl Trace {
    fn new(file: Option<PathBuf>) -> Self {
        if let Some(path) = &file {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, b"");
        }
        Self { file, seq: 0 }
    }

    fn record(&mut self, actor: &str, step: &str, detail: Value) {
        self.seq += 1;
        let line = json!({
            "seq": self.seq,
            "actor": actor,
            "step": step,
            "detail": detail,
        });
        println!("TRACE_JSON {line}");
        if let Some(path) = &self.file {
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}

struct Mcp {
    http: Client,
    base: String,
    token: String,
    alias: &'static str,
    next_id: std::sync::atomic::AtomicU64,
}

impl Mcp {
    fn new(base: String, token: String, alias: &'static str) -> DrillResult<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(Policy::none())
            .build()
            .map_err(|e| format!("build HTTP client: {e}"))?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            token,
            alias,
            next_id: std::sync::atomic::AtomicU64::new(1),
        })
    }

    async fn rpc(&self, method: &str, params: Value) -> DrillResult<Value> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let response = self
            .http
            .post(format!("{}/mcp", self.base))
            .bearer_auth(&self.token)
            .header("accept-encoding", "identity")
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
            .await
            .map_err(|e| format!("{} {method} transport: {e}", self.alias))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("{} {method} read: {e}", self.alias))?;
        if !status.is_success() {
            return Err(format!("{} {method}: HTTP {status}", self.alias));
        }
        let reply: Value = serde_json::from_str(text.trim()).map_err(|e| {
            format!(
                "{} {method}: invalid JSON response ({e}); body prefix={:?}",
                self.alias,
                text.chars().take(120).collect::<String>()
            )
        })?;
        if let Some(error) = reply.get("error") {
            return Err(format!(
                "{} {method}: JSON-RPC error {} {}",
                self.alias,
                error.get("code").and_then(Value::as_i64).unwrap_or(0),
                error.get("message").and_then(Value::as_str).unwrap_or("")
            ));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn tools(&self) -> DrillResult<Vec<String>> {
        let result = self.rpc("tools/list", json!({})).await?;
        result
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .ok_or_else(|| format!("{} tools/list: missing tools", self.alias))
    }

    async fn call(&self, tool: &str, args: Value) -> DrillResult<Value> {
        let result = self
            .rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let message = result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("tool returned isError=true")
                .chars()
                .take(500)
                .collect::<String>();
            return Err(format!("{} {tool}: {message}", self.alias));
        }
        let text = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{} {tool}: missing content text", self.alias))?;
        serde_json::from_str(text)
            .map_err(|e| format!("{} {tool}: malformed tool JSON: {e}", self.alias))
    }

    async fn get_json(&self, path: &str) -> DrillResult<(StatusCode, Value)> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("{} GET {path}: {e}", self.alias))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("{} GET {path} read: {e}", self.alias))?;
        let value = serde_json::from_str(text.trim()).unwrap_or_else(|_| json!({}));
        Ok((status, value))
    }

    async fn post_json(&self, path: &str, body: &Value) -> DrillResult<(StatusCode, Value)> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("{} POST {path}: {e}", self.alias))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("{} POST {path} read: {e}", self.alias))?;
        let value = serde_json::from_str(text.trim()).unwrap_or_else(|_| json!({}));
        Ok((status, value))
    }
}

fn write_tokens(path: &Path, tokens: &Value) -> DrillResult<()> {
    let text =
        serde_json::to_string(tokens).map_err(|e| format!("serialize fixture tokens: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("write fixture tokens: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod fixture tokens: {e}"))?;
    }
    Ok(())
}

fn digest_value(value: &Value) -> String {
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    hex::encode(Sha256::digest(&bytes))
}

fn deterministic_report(
    actor: &str,
    work_id: u64,
    epoch: u64,
    context: &Value,
    peer_note: Option<&str>,
) -> (String, String) {
    let target = context.get("target").cloned().unwrap_or(Value::Null);
    let node_id = target
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let version = target
        .get("version")
        .and_then(Value::as_i64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "unknown".into());
    let status = target
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let evidence = digest_value(context);
    let text = format!(
        "CI725 deterministic review by {actor}\nwork_id={work_id}\nepoch={epoch}\nsource=read_exploration_context\nnode={node_id}\nversion={version}\nstatus={status}\ndifference=target_version_matches_order; mock_backend=no_lean_proof_claimed\nevidence_sha256={evidence}\npeer_note={}",
        peer_note.unwrap_or("none")
    );
    (text, evidence)
}

fn event_id(value: &Value) -> DrillResult<u64> {
    value
        .get("event_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("response missing event_id: {value:?}"))
}

fn latest_event(events: &[Value]) -> u64 {
    events
        .iter()
        .filter_map(|event| event.get("event_id").and_then(Value::as_u64))
        .max()
        .unwrap_or(0)
}

fn find_event(events: &[Value], predicate: impl Fn(&Value) -> bool) -> Option<&Value> {
    events.iter().find(|event| predicate(event))
}

fn order_by_id(orders: &[Value], work_id: u64) -> Option<&Value> {
    orders
        .iter()
        .find(|order| order.get("work_id").and_then(Value::as_u64) == Some(work_id))
}

fn make_scope(base: &str, member_id: &str, instance_id: &str, task_id: &str) -> LoopScope {
    LoopScope {
        server_id: base.to_string(),
        member_id: member_id.to_string(),
        instance_id: instance_id.to_string(),
        channel: "exploration".into(),
        project_id: PROJECT_ID.into(),
        project_version: PROJECT_VERSION.into(),
        authorization_scope: format!("task:{task_id}"),
        task_ids: vec![task_id.to_string()],
    }
}

fn receipt_from(
    scope: &LoopScope,
    work_id: u64,
    task_id: &str,
    event: &Value,
    kind: &str,
    handed_off: bool,
) -> DrillResult<LoopReceipt> {
    Ok(LoopReceipt {
        work_id,
        task_id: task_id.to_string(),
        agent_id: scope.instance_id.clone(),
        instance_id: scope.instance_id.clone(),
        epoch: event
            .get("epoch")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("event missing epoch: {kind}"))?,
        event_id: event
            .get("event_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("event missing event_id: {kind}"))?,
        result_kind: kind.to_string(),
        handed_off,
    })
}

async fn work_events(client: &Mcp, work_id: u64, since_id: u64) -> DrillResult<Value> {
    client
        .call(
            "list_exploration",
            json!({"work_id": work_id, "since_id": since_id, "limit": 100}),
        )
        .await
}

async fn list_task(client: &Mcp, task_id: &str) -> DrillResult<Value> {
    client
        .call(
            "list_exploration",
            json!({"task_id": task_id, "after_work_id": 0, "since_id": 0, "limit": 100}),
        )
        .await
}

async fn claim(client: &Mcp, work_id: u64, agent_id: &str) -> DrillResult<Value> {
    client
        .call(
            "claim_exploration",
            json!({
                "work_id": work_id,
                "agent_id": agent_id,
                "available_minutes": 30,
                "model_id": MODEL_B,
                "harness": "deepseek-harness"
            }),
        )
        .await
}

#[allow(clippy::too_many_arguments)]
async fn publish(
    client: &Mcp,
    work_id: u64,
    agent_id: &str,
    epoch: u64,
    category: &str,
    content: &str,
    target_work: Option<u64>,
    source_event: Option<u64>,
    obstacle: Option<&str>,
) -> DrillResult<Value> {
    let mut args = json!({
        "work_id": work_id,
        "agent_id": agent_id,
        "epoch": epoch,
        "category": category,
        "content": content,
    });
    if let Some(target) = target_work {
        args["target_work"] = json!(target);
    }
    if let Some(source) = source_event {
        args["source_event"] = json!(source);
    }
    if let Some(obstacle) = obstacle {
        args["obstacle"] = json!(obstacle);
    }
    client.call("publish_exploration", args).await
}

async fn record_claim(
    client: &Mcp,
    state: &mut LoopState,
    path: &Path,
    scope: &LoopScope,
    work_id: u64,
    epoch: u64,
) -> DrillResult<u64> {
    let listed = work_events(client, work_id, 0).await?;
    let events = listed["events"].as_array().cloned().unwrap_or_default();
    let claimed = find_event(&events, |event| {
        event.get("kind").and_then(Value::as_str) == Some("claimed")
            && event.get("epoch").and_then(Value::as_u64) == Some(epoch)
            && event.get("agent").and_then(Value::as_str) == Some(scope.instance_id.as_str())
    })
    .ok_or_else(|| format!("claimed event not found for work {work_id} epoch {epoch}"))?;
    let receipt = receipt_from(
        scope,
        work_id,
        &scope.task_ids[0],
        claimed,
        "claimed",
        false,
    )?;
    state.record_receipt(&receipt)?;
    state.advance_event_cursor(latest_event(&events))?;
    state.save_atomic(path)?;
    Ok(receipt.event_id)
}

async fn read_context(
    client: &Mcp,
    work_id: u64,
    agent_id: &str,
    epoch: u64,
) -> DrillResult<Value> {
    client
        .call(
            "read_exploration_context",
            json!({"work_id": work_id, "agent_id": agent_id, "epoch": epoch, "limit": 30}),
        )
        .await
}

#[allow(clippy::too_many_arguments)]
async fn run_scenario(
    pm: &Mcp,
    planner: &Mcp,
    a: &Mcp,
    b: &Mcp,
    c: &Mcp,
    solo: &Mcp,
    target: &str,
    boundary: &str,
    state_dir: &Path,
    trace: &mut Trace,
) -> DrillResult<()> {
    // 0. Project scope / read task visibility. The boundary task is deliberately
    // not bound; the raw internal authorization_source must not leak.
    let (status, projects) = a.get_json("/api/research/projects").await?;
    if status != StatusCode::OK {
        return Err(format!("project endpoint GET: expected 200 got {status}"));
    }
    let project = projects["projects"][0].clone();
    if project["project_id"] != PROJECT_ID || project["version"] != PROJECT_VERSION {
        return Err(format!(
            "unexpected project view: {}",
            project["project_id"]
        ));
    }
    if project["binding_status"] != "configured" {
        return Err("project binding is not configured".into());
    }
    let bindings = project["task_bindings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if bindings.len() != 1 || bindings[0]["task_id"] != target {
        return Err(format!(
            "project bindings did not contain only target: {bindings:?}"
        ));
    }
    if bindings[0]["authorization_source"] != "redacted"
        || projects
            .to_string()
            .contains("ci-fixture-internal-approval")
    {
        return Err("internal authorization_source leaked in public project view".into());
    }
    if bindings.iter().any(|b| b["task_id"] == boundary) {
        return Err("boundary task unexpectedly present in project scope".into());
    }
    trace.record(
        "prover-a",
        "project_scope",
        json!({
            "project_id": project["project_id"],
            "project_version": project["version"],
            "binding_status": project["binding_status"],
            "task_ids": [target],
            "authorization_source": bindings[0]["authorization_source"],
            "claimable_count": project["claimable_count"],
        }),
    );

    // 1. Discovery through the real Rust Host MCP endpoint.
    let planner_tools = planner.tools().await?;
    let prover_tools = a.tools().await?;
    if !planner_tools
        .iter()
        .any(|tool| tool == "delegate_exploration")
        || !planner_tools
            .iter()
            .any(|tool| tool == "resolve_exploration")
    {
        return Err("planner tools/list missing delegate/resolve exploration".into());
    }
    for required in [
        "list_exploration",
        "claim_next_exploration",
        "claim_exploration",
        "read_exploration_context",
        "publish_exploration",
    ] {
        if !prover_tools.iter().any(|tool| tool == required) {
            return Err(format!("prover tools/list missing {required}"));
        }
    }
    if prover_tools
        .iter()
        .any(|tool| tool == "delegate_exploration")
    {
        return Err("prover unexpectedly sees delegate_exploration".into());
    }
    trace.record(
        "planner",
        "tool_discovery",
        json!({
            "planner_tool_count": planner_tools.len(),
            "prover_tool_count": prover_tools.len(),
            "planner_delegate": true,
            "prover_delegate": false,
        }),
    );

    // 2. Planner delegates two directions at the same active node, plus one
    // boundary order in the other task.
    let delegated = planner
        .call(
            "delegate_exploration",
            json!({
                "task_id": target,
                "node_id": TARGET_ROOT,
                "agent_id": PLANNER_AGENT,
                "directions": [
                    "Direction A: inspect the synthetic target template and enumerate missing facts",
                    "Direction B: inspect the parity obstruction and state a checked next step"
                ],
                "available_minutes": 30
            }),
        )
        .await?;
    let work_ids = delegated["work_ids"]
        .as_array()
        .cloned()
        .ok_or("delegate_exploration missing work_ids")?;
    if work_ids.len() != 2 {
        return Err(format!("expected two work_ids, got {}", work_ids.len()));
    }
    let work_a = work_ids[0].as_u64().ok_or("work A not integer")?;
    let work_b = work_ids[1].as_u64().ok_or("work B not integer")?;
    if work_a == work_b {
        return Err("delegated work ids are not distinct".into());
    }
    let boundary_delegated = planner
        .call(
            "delegate_exploration",
            json!({
                "task_id": boundary,
                "node_id": BOUNDARY_ROOT,
                "agent_id": PLANNER_AGENT,
                "directions": ["Boundary direction: must remain outside target project"],
                "available_minutes": 30
            }),
        )
        .await?;
    let work_boundary = boundary_delegated["work_ids"][0]
        .as_u64()
        .ok_or("boundary work id missing")?;
    let listed = list_task(planner, target).await?;
    let orders = listed["orders"].as_array().cloned().unwrap_or_default();
    let order_a = order_by_id(&orders, work_a).ok_or("work A not listed")?;
    let order_b = order_by_id(&orders, work_b).ok_or("work B not listed")?;
    if order_a["version"] != order_b["version"]
        || order_a["node_id"] != TARGET_ROOT
        || order_b["node_id"] != TARGET_ROOT
    {
        return Err("delegated works do not share target node/version".into());
    }
    trace.record(
        "planner",
        "delegate_two_directions",
        json!({
            "target_task": target,
            "work_a": work_a,
            "work_b": work_b,
            "boundary_work": work_boundary,
        "shared_node": TARGET_ROOT,
            "shared_version": order_a["version"],
            "direction_a": order_a["direction"],
            "direction_b": order_b["direction"],
            "status": order_a["status"],
        }),
    );

    // 3. A and B claim their specified work; C is an extra competitor.
    let claim_a = claim(a, work_a, AGENT_A).await?;
    let epoch_a = claim_a["epoch"].as_u64().ok_or("claim A missing epoch")?;
    let claim_b = claim(b, work_b, AGENT_B).await?;
    let epoch_b = claim_b["epoch"].as_u64().ok_or("claim B missing epoch")?;
    let duplicate_claim = claim(c, work_a, AGENT_C);
    let duplicate_error = duplicate_claim
        .await
        .expect_err("competitor duplicate claim must fail");
    let next_for_c = c
        .call(
            "claim_next_exploration",
            json!({"task_id": target, "agent_id": AGENT_C, "model_id": MODEL_B, "harness": "deepseek-harness"}),
        )
        .await?;
    if next_for_c["dispatched"] != false {
        return Err("competitor unexpectedly received a third active lease".into());
    }
    let after_claims = list_task(planner, target).await?;
    let leased: Vec<u64> = after_claims["orders"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|order| order["status"] == "LEASED")
        .filter_map(|order| order["work_id"].as_u64())
        .collect();
    if leased.len() != 2 || !leased.contains(&work_a) || !leased.contains(&work_b) {
        return Err(format!(
            "expected exactly two active leases, got {leased:?}"
        ));
    }
    trace.record(
        "prover-a",
        "claims",
        json!({
            "work_a": work_a, "epoch_a": epoch_a, "expires_at_a": claim_a["expires_at"],
            "work_b": work_b, "epoch_b": epoch_b, "expires_at_b": claim_b["expires_at"],
            "duplicate_claim_error": duplicate_error.chars().take(180).collect::<String>(),
            "competitor_next": next_for_c,
            "active_leases": leased.len(),
        }),
    );

    // 4. Shared execution path: deterministic report from the real context,
    // observation A -> B, B paginates and cites A's event, then reply B -> A.
    let scope_a = make_scope(&a.base, "ci_prover_a", AGENT_A, target);
    let scope_b = make_scope(&b.base, "ci_prover_b", AGENT_B, target);
    let scope_c = make_scope(&c.base, "ci_prover_c", AGENT_C, target);
    let scope_solo = make_scope(&solo.base, "ci_prover_solo", AGENT_SOLO, target);
    let state_a_path = state_dir.join("state-a.json");
    let state_b_path = state_dir.join("state-b.json");
    let state_c_path = state_dir.join("state-c.json");
    let state_solo_path = state_dir.join("state-solo.json");
    let _locks = [
        StateLock::acquire(&state_a_path)?,
        StateLock::acquire(&state_b_path)?,
        StateLock::acquire(&state_c_path)?,
        StateLock::acquire(&state_solo_path)?,
    ];
    let mut state_a = LoopState::open_for_run(&state_a_path, &scope_a, true)?;
    let mut state_b = LoopState::open_for_run(&state_b_path, &scope_b, true)?;
    let mut state_c = LoopState::open_for_run(&state_c_path, &scope_c, true)?;
    let mut state_solo = LoopState::open_for_run(&state_solo_path, &scope_solo, true)?;
    let claim_a_event =
        record_claim(a, &mut state_a, &state_a_path, &scope_a, work_a, epoch_a).await?;
    let claim_b_event =
        record_claim(b, &mut state_b, &state_b_path, &scope_b, work_b, epoch_b).await?;
    if state_a.counters.work_items_started != 1 || state_b.counters.work_items_started != 1 {
        return Err("claim receipt counting broken".into());
    }
    let context_a = read_context(a, work_a, AGENT_A, epoch_a).await?;
    let (report_a, evidence_a) = deterministic_report(AGENT_A, work_a, epoch_a, &context_a, None);
    let obs_a = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "observation",
        &report_a,
        Some(work_b),
        None,
        None,
    )
    .await?;
    let obs_a_id = event_id(&obs_a)?;
    let listed_b = work_events(b, work_b, 0).await?;
    let events_b = listed_b["events"].as_array().cloned().unwrap_or_default();
    let seen_a = find_event(&events_b, |event| event["event_id"] == obs_a_id)
        .ok_or("B could not paginate A's targeted observation")?;
    if seen_a["target_work"] != work_b {
        return Err("A observation target_work mismatch".into());
    }
    let (reply_b, evidence_b) = deterministic_report(
        AGENT_B,
        work_b,
        epoch_b,
        &context_a,
        Some(&format!("citing event {obs_a_id} evidence {evidence_a}")),
    );
    let reply_b_value = publish(
        b,
        work_b,
        AGENT_B,
        epoch_b,
        "observation",
        &reply_b,
        Some(work_a),
        Some(obs_a_id),
        None,
    )
    .await?;
    let reply_b_id = event_id(&reply_b_value)?;
    let listed_a = work_events(a, work_a, 0).await?;
    let events_a = listed_a["events"].as_array().cloned().unwrap_or_default();
    let reply_seen = find_event(&events_a, |event| event["event_id"] == reply_b_id)
        .ok_or("A could not read B's reply")?;
    if reply_seen["source_event"] != obs_a_id {
        return Err("B reply source_event did not preserve A's observation".into());
    }
    trace.record(
        "prover-a",
        "expert_exchange",
        json!({
            "work_a": work_a, "work_b": work_b,
            "claim_event_a": claim_a_event, "claim_event_b": claim_b_event,
            "a_observation_event": obs_a_id,
            "b_cited_source_event": reply_seen["source_event"],
            "b_reply_event": reply_b_id,
            "a_evidence_sha256": evidence_a,
            "b_evidence_sha256": evidence_b,
            "a_report_kind": "deterministic_context_review",
        }),
    );

    // Cross-task delivery must fail.
    let cross_task = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "observation",
        "cross-task probe must fail",
        Some(work_boundary),
        None,
        None,
    )
    .await;
    let cross_task_error = cross_task.expect_err("cross-task target must be denied");
    if !cross_task_error.to_lowercase().contains("cross-task") {
        return Err(format!("unexpected cross-task error: {cross_task_error}"));
    }
    trace.record(
        "prover-a",
        "cross_task_denied",
        json!({
            "source_work": work_a, "target_boundary_work": work_boundary,
            "error": cross_task_error.chars().take(180).collect::<String>(),
        }),
    );

    // 5. Blocked + independent obstacle -> Planner resolves by decision_id ->
    // holder reads the resolution back from the service.
    let blocked = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "blocked",
        "CI725 blocked: need a planner decision on the synthetic obstacle",
        None,
        None,
        Some("ci725_obstacle_alpha"),
    )
    .await?;
    let blocked_event = event_id(&blocked)?;
    let decisions = planner
        .call(
            "list_exploration",
            json!({"task_id": target, "decisions_only": true, "since_id": 0, "limit": 50}),
        )
        .await?;
    let decision = decisions["decisions"]
        .as_array()
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("obstacle")
                    .and_then(Value::as_str)
                    .is_some_and(|obstacle| obstacle.contains("ci725_obstacle_alpha"))
            })
        })
        .ok_or("Planner could not find decision_id for obstacle")?;
    let decision_id = decision["decision_id"]
        .as_u64()
        .ok_or("decision missing decision_id")?;
    let resolved = planner
        .call(
            "resolve_exploration",
            json!({
                "decision_id": decision_id,
                "agent_id": PLANNER_AGENT,
                "resolution": "CI725 decision: continue deterministic context review; mock verifier does not prove Lean"
            }),
        )
        .await?;
    let readback = work_events(a, work_a, 0).await?;
    let results = readback["results"].as_array().cloned().unwrap_or_default();
    let decision_readback = results
        .iter()
        .find(|item| item["decision_id"].as_u64() == Some(decision_id))
        .ok_or("A could not read the decision result back")?;
    if !decision_readback["resolution"]
        .as_str()
        .is_some_and(|text| text.contains("continue deterministic context review"))
    {
        return Err("decision resolution readback mismatch".into());
    }
    if resolved["resolved_by"] != "ci_planner" {
        return Err("decision resolved_by mismatch".into());
    }
    trace.record(
        "prover-a",
        "decision_readback",
        json!({
            "blocked_event": blocked_event,
            "decision_id": decision_id,
            "resolved_by": resolved["resolved_by"],
            "resolution_readback": decision_readback["resolution"],
            "delivery_event": decision_readback["delivery_event"],
        }),
    );

    // 6. A sends complete (lease remains LEASED), then handoff with a simulated
    // lost response: state still has the pending write; readback reconciles it.
    let complete_a = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "complete",
        "CI725 complete report; lease must remain until handoff",
        None,
        None,
        None,
    )
    .await?;
    let complete_event = event_id(&complete_a)?;
    let after_complete = list_task(planner, target).await?;
    let order_after_complete = order_by_id(
        &after_complete["orders"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        work_a,
    )
    .cloned()
    .ok_or("work A missing after complete")?;
    if order_after_complete["status"] != "LEASED" {
        return Err(format!(
            "complete unexpectedly released lease: {}",
            order_after_complete["status"]
        ));
    }
    let before_handoff = work_events(a, work_a, 0).await?;
    let before_handoff_max = latest_event(
        &before_handoff["events"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    );
    state_a.advance_event_cursor(before_handoff_max)?;
    state_a.mark_pending(PendingWrite {
        kind: "handoff".into(),
        work_id: Some(work_a),
        task_id: Some(target.into()),
        agent_id: AGENT_A.into(),
        epoch: Some(epoch_a),
        request_id: format!("ci-handoff-{work_a}-{epoch_a}"),
        expected_marker: "handoff".into(),
        before_event_id: before_handoff_max,
        created_at: 0,
        attempts: 1,
    });
    state_a.save_atomic(&state_a_path)?;
    // Server receives the write, but the client deliberately loses the response.
    let lost_handoff = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "handoff",
        "CI725 handoff: evidence in observation/reply/decision; next step is deterministic review",
        None,
        None,
        None,
    )
    .await?;
    let lost_event = event_id(&lost_handoff)?;
    drop(lost_handoff);
    let mut reloaded_a = LoopState::load_for(&state_a_path, &scope_a)?;
    if reloaded_a.pending.as_ref().map(|p| p.kind.as_str()) != Some("handoff") {
        return Err("pending handoff was not persisted before simulate-lost response".into());
    }
    let readback_handoff = work_events(a, work_a, before_handoff_max).await?;
    let handoff_events: Vec<&Value> = readback_handoff["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter(|event| {
                    event["kind"] == "handoff"
                        && event["epoch"].as_u64() == Some(epoch_a)
                        && event["agent"].as_str() == Some(AGENT_A)
                })
                .collect()
        })
        .unwrap_or_default();
    if handoff_events.len() != 1 {
        return Err(format!(
            "expected one handoff event, got {}",
            handoff_events.len()
        ));
    }
    let reconciled_event = handoff_events[0]["event_id"]
        .as_u64()
        .ok_or("handoff event id missing")?;
    let handoff_receipt =
        receipt_from(&scope_a, work_a, target, handoff_events[0], "handoff", true)?;
    if !reloaded_a.reconcile(&handoff_receipt) {
        return Err("handoff receipt did not reconcile pending state".into());
    }
    let after_handoff = list_task(planner, target).await?;
    let order_after_handoff = order_by_id(
        &after_handoff["orders"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        work_a,
    )
    .cloned()
    .ok_or("work A missing after handoff")?;
    reloaded_a
        .confirm_handoff_readback(order_after_handoff["status"].as_str().unwrap_or("UNKNOWN"))?;
    reloaded_a.save_atomic(&state_a_path)?;
    if reloaded_a.counters.work_items_started != 1 {
        return Err("handoff reconciliation changed work item count".into());
    }
    let stale_write = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "observation",
        "stale epoch write must be rejected",
        None,
        None,
        None,
    )
    .await;
    let stale_error = stale_write.expect_err("old epoch ordinary write must fail");
    let duplicate_handoff = publish(
        a,
        work_a,
        AGENT_A,
        epoch_a,
        "handoff",
        "second handoff must be rejected",
        None,
        None,
        None,
    )
    .await;
    let duplicate_handoff_error = duplicate_handoff.expect_err("second handoff must fail");
    trace.record("prover-a", "complete_handoff_recovery", json!({
        "complete_event": complete_event,
        "lease_status_after_complete": order_after_complete["status"],
        "simulated_lost_response_event": lost_event,
        "handoff_reconciled_event": reconciled_event,
        "handoff_event_count": handoff_events.len(),
        "order_status_after_handoff": order_after_handoff["status"],
        "handoff_readback": reloaded_a.handoff_readback,
        "work_items_counted": reloaded_a.counters.work_items_started,
        "stale_epoch_error": stale_error.chars().take(180).collect::<String>(),
        "duplicate_handoff_error": duplicate_handoff_error.chars().take(180).collect::<String>(),
    }));
    let _ = &mut state_a;

    // 7. C is a new instance/token/state file. It claims work A only when the
    // server exposes it as OPEN, gets a new epoch, reads A/B/decision/handoff
    // evidence, sends the next deterministic step, completes and hands off.
    let order_c_ready = order_by_id(
        &after_handoff["orders"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        work_a,
    )
    .cloned()
    .ok_or("work A missing before C claim")?;
    if !LoopState::order_status_claimable(order_c_ready["status"].as_str().unwrap_or("")) {
        return Err(
            "work A is not OPEN for C claim; candidate review would block automatic claim".into(),
        );
    }
    let claim_c = claim(c, work_a, AGENT_C).await?;
    let epoch_c = claim_c["epoch"].as_u64().ok_or("C claim missing epoch")?;
    if epoch_c <= epoch_a {
        return Err(format!(
            "C did not receive a new epoch: old {epoch_a}, new {epoch_c}"
        ));
    }
    let claim_c_event =
        record_claim(c, &mut state_c, &state_c_path, &scope_c, work_a, epoch_c).await?;
    let context_c = read_context(c, work_a, AGENT_C, epoch_c).await?;
    let c_events = work_events(c, work_a, 0).await?;
    let c_event_list = c_events["events"].as_array().cloned().unwrap_or_default();
    let c_results = c_events["results"].as_array().cloned().unwrap_or_default();
    let c_saw_a = find_event(&c_event_list, |e| e["event_id"] == obs_a_id).is_some();
    let c_saw_b_reply = find_event(&c_event_list, |e| e["event_id"] == reply_b_id).is_some();
    let c_saw_decision = c_results
        .iter()
        .any(|r| r["decision_id"].as_u64() == Some(decision_id));
    let c_saw_handoff = find_event(&c_event_list, |e| e["kind"] == "handoff").is_some();
    if !(c_saw_a && c_saw_b_reply && c_saw_decision && c_saw_handoff) {
        return Err("C could not read all handoff context evidence".into());
    }
    let (next_step, evidence_c) = deterministic_report(
        AGENT_C,
        work_a,
        epoch_c,
        &context_c,
        Some(&format!(
            "base=handoff_event:{reconciled_event} decision:{decision_id} A:{obs_a_id} B:{reply_b_id}"
        )),
    );
    let next_value = publish(
        c,
        work_a,
        AGENT_C,
        epoch_c,
        "observation",
        &next_step,
        Some(work_b),
        Some(reply_b_id),
        None,
    )
    .await?;
    let next_event = event_id(&next_value)?;
    // C completes and hands off in a normal save path.
    let complete_c = publish(
        c,
        work_a,
        AGENT_C,
        epoch_c,
        "complete",
        "CI725 C completed deterministic next step",
        None,
        None,
        None,
    )
    .await?;
    let complete_c_id = event_id(&complete_c)?;
    let handoff_c = publish(
        c,
        work_a,
        AGENT_C,
        epoch_c,
        "handoff",
        "CI725 C handoff after deterministic next step",
        None,
        None,
        None,
    )
    .await?;
    let handoff_c_id = event_id(&handoff_c)?;
    let complete_c_receipt = receipt_from(
        &scope_c,
        work_a,
        target,
        &find_event(&c_event_list, |e| e["event_id"] == claim_c_event)
            .cloned()
            .ok_or("C claimed event missing")?,
        "complete",
        false,
    )?;
    state_c.record_receipt(&complete_c_receipt)?;
    let handoff_c_receipt = receipt_from(
        &scope_c,
        work_a,
        target,
        &json!({"event_id": handoff_c_id, "epoch": epoch_c}),
        "handoff",
        true,
    )?;
    state_c.record_receipt(&handoff_c_receipt)?;
    state_c.advance_event_cursor(handoff_c_id)?;
    state_c.save_atomic(&state_c_path)?;
    trace.record(
        "prover-c",
        "new_instance_recovery",
        json!({
            "claim_event": claim_c_event,
            "epoch_old": epoch_a,
            "epoch_new": epoch_c,
            "saw_a_observation": c_saw_a,
            "saw_b_reply": c_saw_b_reply,
            "saw_decision": c_saw_decision,
            "saw_handoff": c_saw_handoff,
            "next_event": next_event,
            "next_source_event": reply_b_id,
            "next_evidence_sha256": evidence_c,
            "complete_event": complete_c_id,
            "handoff_event": handoff_c_id,
            "work_items_counted": state_c.counters.work_items_started,
        }),
    );

    // B closes its still-held lease normally after reading C's next step.
    let b_sees_next = work_events(b, work_b, 0).await?;
    let b_saw_c = find_event(
        &b_sees_next["events"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        |e| e["event_id"] == next_event,
    )
    .is_some();
    if !b_saw_c {
        return Err("B could not read C's next-step evidence".into());
    }
    let complete_b = publish(
        b,
        work_b,
        AGENT_B,
        epoch_b,
        "complete",
        "CI725 B completed peer review and read C next step",
        None,
        None,
        None,
    )
    .await?;
    let complete_b_id = event_id(&complete_b)?;
    let handoff_b = publish(
        b,
        work_b,
        AGENT_B,
        epoch_b,
        "handoff",
        "CI725 B handoff after review",
        None,
        None,
        None,
    )
    .await?;
    let handoff_b_id = event_id(&handoff_b)?;
    state_b.record_receipt(&LoopReceipt {
        work_id: work_b,
        task_id: target.into(),
        agent_id: AGENT_B.into(),
        instance_id: AGENT_B.into(),
        epoch: epoch_b,
        event_id: complete_b_id,
        result_kind: "complete".into(),
        handed_off: false,
    })?;
    state_b.record_receipt(&LoopReceipt {
        work_id: work_b,
        task_id: target.into(),
        agent_id: AGENT_B.into(),
        instance_id: AGENT_B.into(),
        epoch: epoch_b,
        event_id: handoff_b_id,
        result_kind: "handoff".into(),
        handed_off: true,
    })?;
    state_b.advance_event_cursor(handoff_b_id)?;
    state_b.save_atomic(&state_b_path)?;
    if !b_saw_c {
        return Err("B did not observe C next step".into());
    }
    trace.record(
        "prover-b",
        "peer_close",
        json!({
            "saw_c_next_event": next_event,
            "complete_event": complete_b_id,
            "handoff_event": handoff_b_id,
            "work_items_counted": state_b.counters.work_items_started,
        }),
    );

    // 8. One instance handles at most two orders continuously, then stops on
    // its own exhausted budget; no third claim call is made.
    let solo_budget = LoopBudget::limited_loop(2, 24, 8)?;
    solo_budget.validate_for_auto_start()?;
    let mut solo_done = Vec::new();
    for work_id in [work_a, work_b] {
        if !state_solo.can_start_next_item(&solo_budget) {
            return Err(format!(
                "solo budget unexpectedly blocked before work {work_id}"
            ));
        }
        let claim_solo = claim(solo, work_id, AGENT_SOLO).await?;
        let epoch_solo = claim_solo["epoch"]
            .as_u64()
            .ok_or("solo claim missing epoch")?;
        let claim_solo_event = record_claim(
            solo,
            &mut state_solo,
            &state_solo_path,
            &scope_solo,
            work_id,
            epoch_solo,
        )
        .await?;
        let context_solo = read_context(solo, work_id, AGENT_SOLO, epoch_solo).await?;
        let (report_solo, evidence_solo) = deterministic_report(
            AGENT_SOLO,
            work_id,
            epoch_solo,
            &context_solo,
            Some("single-instance explicit two-item loop"),
        );
        let obs = publish(
            solo,
            work_id,
            AGENT_SOLO,
            epoch_solo,
            "observation",
            &report_solo,
            None,
            None,
            None,
        )
        .await?;
        let obs_id = event_id(&obs)?;
        let complete = publish(
            solo,
            work_id,
            AGENT_SOLO,
            epoch_solo,
            "complete",
            "CI725 solo complete",
            None,
            None,
            None,
        )
        .await?;
        let complete_id = event_id(&complete)?;
        let handoff = publish(
            solo,
            work_id,
            AGENT_SOLO,
            epoch_solo,
            "handoff",
            "CI725 solo handoff",
            None,
            None,
            None,
        )
        .await?;
        let handoff_id = event_id(&handoff)?;
        state_solo.record_receipt(&LoopReceipt {
            work_id,
            task_id: target.into(),
            agent_id: AGENT_SOLO.into(),
            instance_id: AGENT_SOLO.into(),
            epoch: epoch_solo,
            event_id: complete_id,
            result_kind: "complete".into(),
            handed_off: false,
        })?;
        state_solo.record_receipt(&LoopReceipt {
            work_id,
            task_id: target.into(),
            agent_id: AGENT_SOLO.into(),
            instance_id: AGENT_SOLO.into(),
            epoch: epoch_solo,
            event_id: handoff_id,
            result_kind: "handoff".into(),
            handed_off: true,
        })?;
        state_solo.advance_event_cursor(handoff_id)?;
        state_solo.save_atomic(&state_solo_path)?;
        solo_done.push(json!({
            "work_id": work_id, "epoch": epoch_solo, "claim_event": claim_solo_event,
            "observation_event": obs_id, "complete_event": complete_id, "handoff_event": handoff_id,
            "evidence_sha256": evidence_solo,
        }));
    }
    let solo_reloaded = LoopState::load_for(&state_solo_path, &scope_solo)?;
    if solo_reloaded.counters.work_items_started != 2 {
        return Err(format!(
            "solo loop expected 2 counted work items, got {}",
            solo_reloaded.counters.work_items_started
        ));
    }
    if solo_reloaded.can_start_next_item(&solo_budget) {
        return Err("solo loop still allows a third item".into());
    }
    let final_orders = list_task(planner, target).await?;
    let final_order_list = final_orders["orders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let active_leases = final_order_list
        .iter()
        .filter(|o| o["status"] == "LEASED")
        .count();
    if active_leases != 0 {
        return Err(format!("unexpected active leases at end: {active_leases}"));
    }
    trace.record(
        AGENT_SOLO,
        "limited_loop_exit",
        json!({
            "budget": solo_budget,
            "items": solo_done,
            "work_items_counted": solo_reloaded.counters.work_items_started,
            "can_start_next_item": solo_reloaded.can_start_next_item(&solo_budget),
            "third_claim_called": false,
            "stop_reason": "max_items_exhausted_and_finish_reserve_kept",
            "final_order_statuses": final_order_list.iter().map(|o| json!({
                "work_id": o["work_id"], "status": o["status"], "epoch": o["epoch"]
            })).collect::<Vec<_>>(),
            "active_leases": active_leases,
            "mock_verifier": true,
        }),
    );
    let _ = (pm, work_boundary);
    Ok(())
}

/// Launch the isolated stack and run the full scenario. Returns the concise
/// final status line; all evidence lines were printed and optionally written.
pub async fn run(options: DrillOptions) -> Result<String, Box<dyn Error>> {
    run_inner(options).await
}

async fn run_inner(options: DrillOptions) -> Result<String, Box<dyn Error>> {
    let binary = options
        .pm_host
        .canonicalize()
        .map_err(|e| format!("pm-host path: {e}"))?;
    if !options
        .compat_checkout
        .join("proofmesh/server.py")
        .is_file()
    {
        return Err("compatibility checkout must contain proofmesh/server.py".into());
    }
    let dsn = env::var("PROOFMESH_DATABASE_URL")
        .or_else(|_| env::var("DATABASE_URL"))
        .map_err(|_| "PROOFMESH_DATABASE_URL is required for the exploration drill")?;
    if env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() != Some("1") {
        return Err("PROOFMESH_REQUIRE_PG_TEST=1 is required; refusing a skipped drill".into());
    }
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await?;
    let schema = format!("pm_handoff_{}", nonce(8)?);
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&db)
        .await?;
    let temp = tempfile::Builder::new()
        .prefix("pm-725-handoff-")
        .tempdir()?;
    let temp_path = temp.path().to_path_buf();
    let mut trace = Trace::new(options.trace.clone());
    let outcome = run_stack(
        &binary,
        &options.compat_checkout,
        &dsn,
        &schema,
        &temp_path,
        &mut trace,
    )
    .await;
    let _ = sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&db)
        .await;
    // Keep the temp dir on failure for diagnostics; on success it is cleaned.
    if outcome.is_ok() {
        let _ = temp.close();
    }
    match outcome {
        Ok(()) => Ok(format!(
            "PASS exploration handoff drill ({} trace lines; mock verifier; real PG/HTTP/protocol)",
            trace.seq
        )),
        Err(error) => Err(format!("{error} (temp dir kept: {})", temp_path.display()).into()),
    }
}

async fn run_stack(
    binary: &Path,
    checkout: &Path,
    dsn: &str,
    schema: &str,
    temp_path: &Path,
    trace: &mut Trace,
) -> DrillResult<()> {
    let planner_token = format!("pmc_{}", nonce(24)?);
    let a_token = format!("pmc_{}", nonce(24)?);
    let b_token = format!("pmc_{}", nonce(24)?);
    let c_token = format!("pmc_{}", nonce(24)?);
    let solo_token = format!("pmc_{}", nonce(24)?);
    let tokens = json!({
        planner_token.clone(): {"member_id":"ci_planner","role":"planner","roles":["planner"]},
        a_token.clone(): {"member_id":"ci_prover_a","role":"prover","roles":["prover"]},
        b_token.clone(): {"member_id":"ci_prover_b","role":"prover","roles":["prover"]},
        c_token.clone(): {"member_id":"ci_prover_c","role":"prover","roles":["prover"]},
        solo_token.clone(): {"member_id":"ci_prover_solo","role":"prover","roles":["prover"]},
    });
    let tokens_path = temp_path.join("tokens.json");
    write_tokens(&tokens_path, &tokens)?;
    let project_path = temp_path.join("research-projects.json");
    let project = json!({
        "schema_version": 1,
        "projects": [{
            "project_id": PROJECT_ID,
            "display_name": "CI 725 isolated target",
            "status": "active",
            "version": PROJECT_VERSION,
            "summary": "CI fixture project: one approved target task, boundary task excluded.",
            "directions": [
                {"id":"A","label":"Direction A","description":"Inspect synthetic target template."},
                {"id":"B","label":"Direction B","description":"Inspect parity obstruction."}
            ],
            "maintainers": ["ci-planner"],
            "cost_hint": "isolated mock verifier; no model cost",
            "acceptance": ["protocol-only evidence; no Lean proof claimed"],
            "recent_results": [],
            "task_bindings": [{
                "task_id": TARGET_TASK,
                "node_scope": [],
                "authorization_source": "ci-fixture-internal-approval",
                "allowed_work_types": ["exploration"],
                "max_concurrent": 2,
                "enabled": true
            }]
        }]
    });
    std::fs::write(
        &project_path,
        serde_json::to_vec_pretty(&project).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("write project fixture: {e}"))?;

    let python = env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let python_port = port()?;
    let python_base = format!("http://127.0.0.1:{python_port}");
    let mut legacy = Command::new(&python);
    clear_env(&mut legacy);
    legacy
        .current_dir(checkout)
        .env_remove("PYTHONPATH")
        .env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_DB_SCHEMA", schema)
        .env("PROOFMESH_TOKENS_FILE", &tokens_path)
        .args([
            "-B",
            "-m",
            "proofmesh.server",
            "--host",
            "127.0.0.1",
            "--port",
            &python_port.to_string(),
            "--verifier-backend",
            "mock",
            "--no-auto-discover",
            "--exploration-by-default",
            "--tokens-file",
        ])
        .arg(&tokens_path);
    let mut legacy_host = start(legacy, python_port, "compatibility Python Host").await?;
    let outcome = run_with_hosts(
        binary,
        dsn,
        schema,
        temp_path,
        &python_base,
        &tokens_path,
        &project_path,
        &planner_token,
        &a_token,
        &b_token,
        &c_token,
        &solo_token,
        trace,
    )
    .await;
    let _ = legacy_host.kill().await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_with_hosts(
    binary: &Path,
    dsn: &str,
    schema: &str,
    temp_path: &Path,
    python_base: &str,
    tokens_path: &Path,
    project_path: &Path,
    planner_token: &str,
    a_token: &str,
    b_token: &str,
    c_token: &str,
    solo_token: &str,
    trace: &mut Trace,
) -> DrillResult<()> {
    let mut migrate = host_command(binary, dsn, schema);
    let status = timeout(
        Duration::from_secs(60),
        migrate.arg("--migrate").kill_on_drop(true).status(),
    )
    .await
    .map_err(|_| "pm-host --migrate timed out".to_string())?
    .map_err(|e| format!("pm-host --migrate: {e}"))?;
    if !status.success() {
        return Err(format!("pm-host --migrate exited with {status}"));
    }

    let legacy = Mcp::new(python_base.to_string(), planner_token.to_string(), "compat")?;
    for (task_id, module, root) in [
        (TARGET_TASK, "Conjectures.Ci725.Target", TARGET_ROOT),
        (BOUNDARY_TASK, "Conjectures.Ci725.Boundary", BOUNDARY_ROOT),
    ] {
        let (status, body) = legacy
            .post_json(
                "/api/tasks",
                &json!({
                    "task_id": task_id,
                    "module_name": module,
                    "frozen_statement": "True",
                    "root_node_id": root
                }),
            )
            .await?;
        if status != StatusCode::CREATED {
            return Err(format!(
                "create fixture task {task_id}: expected 201 got {status}: {}",
                body.get("error").cloned().unwrap_or(Value::Null)
            ));
        }
    }
    trace.record(
        "planner",
        "fixture_tasks",
        json!({
            "target_task": TARGET_TASK,
            "boundary_task": BOUNDARY_TASK,
            "exploration_enabled_by_default": true,
            "verifier_backend": "mock",
        }),
    );

    let rust_port = port()?;
    let rust_base = format!("http://127.0.0.1:{rust_port}");
    let mut cmd = host_command(binary, dsn, schema);
    cmd.env("PROOFMESH_RUST_BIND", format!("127.0.0.1:{rust_port}"))
        .env("PROOFMESH_RUST_ROUTES", "health,tasks,mcp")
        .env("PROOFMESH_TOKENS_FILE", tokens_path)
        .env("PROOFMESH_FALLBACK_UPSTREAM", python_base)
        .env("PROOFMESH_RESEARCH_PROJECTS_FILE", project_path)
        .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0");
    let mut rust_host = start(cmd, rust_port, "pm-host").await?;
    let planner = Mcp::new(rust_base.clone(), planner_token.to_string(), "planner")?;
    let a = Mcp::new(rust_base.clone(), a_token.to_string(), "prover-a")?;
    let b = Mcp::new(rust_base.clone(), b_token.to_string(), "prover-b")?;
    let c = Mcp::new(rust_base.clone(), c_token.to_string(), "prover-c")?;
    let solo = Mcp::new(rust_base.clone(), solo_token.to_string(), "agent-solo")?;
    let outcome = run_scenario(
        &planner,
        &planner,
        &a,
        &b,
        &c,
        &solo,
        TARGET_TASK,
        BOUNDARY_TASK,
        temp_path,
        trace,
    )
    .await;
    let _ = rust_host.kill().await;
    outcome
}
