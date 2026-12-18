//! #725 Closeout A — independent member Worker (client-side executable).
//!
//! One process holds one member token/instance and one primary work item.
//! Default is read-only; `--allow-write` plus a project binding is required
//! before any claim/publish/handoff. It reuses `research_loop` for durable
//! state and talks only to the Host's public HTTP `/api/*` and `/mcp` APIs.

use pm_service::research_loop::{
    LoopBudget, LoopReceipt, LoopScope, LoopState, PendingWrite, StateLock,
};
use pm_tools::closeout_ledger::{Delivery, LedgerGuard, SharedLedger, DELIVERED_PENDING_REVIEW};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MODEL_ID: &str = "gpt-5.4";
const HARNESS: &str = "deepseek-harness";
/// Calls made by one complete item after the prospective claim: claim, work
/// events readback, context read, observation, complete, pre-handoff events,
/// handoff, handoff readback and final order refresh.
const ITEM_CALLS_AFTER_CLAIM: u32 = 9;
/// One task-list call before the prospective claim plus the post-claim calls.
const ITEM_CALLS_INCLUDING_LIST: u32 = 10;
const ITEM_TIME_RESERVE_SECS: u64 = 5;
const HELP: &str = "\
closeout-worker — one member/process exploration worker (#725 Closeout A)

USAGE:
  closeout-worker <command> --server URL --token-file PATH --instance-id NAME [OPTIONS]
  closeout-worker aux-<action> --ledger PATH [AUX OPTIONS]

COMMANDS:
  preflight     read project binding, health identity, tools/list and budget; no writes
  discover      list project scope and current exploration orders with eligibility reasons
  once          plan or execute one bounded item (read-only unless --allow-write)
  run           explicit limited loop (--max-items 1..=2) with pause/budget/no-work stop
  pause         set a persistent pause marker in --state-dir (no claim)
  resume        clear the pause marker
  export        print durable state/ledger summary (no secrets)
  inbox         fetch + persistently deduplicate current task events into shared ledger
  ack           acknowledge an inbox event (--event-id N)
  retrieve      build the fixed three-source research-reference receipt (--query TEXT)
  aux-create / aux-claim / aux-renew / aux-cancel / aux-expire / aux-handoff / aux-submit / aux-accept
                local shared-ledger auxiliary work operations; never formal proof admission

OPTIONS:
  --server URL          Rust Host base URL (or /mcp; loopback/local approved Host only by operator)
  --token-file PATH     this process's own member token; never a shared operator token bundle
  --project-id ID       default parity-725
  --task-id ID          required if the project has more than one approved binding
  --instance-id NAME    protocol agent_id for this process (must be member or member:suffix)
  --model-id ID         model tier identity (default gpt-5.4, tier B in the fixed compat service)
  --state-dir DIR       per-instance durable state directory
  --ledger PATH         shared cross-member delivery/inbox ledger (default DIR/shared-ledger.json)
  --purpose P           new | repair | new_evidence | new_version | independent_reproduce | handover_recovery
  --max-items N         default 1; explicit limited loop allows 1..=2
  --max-calls N         hard cap on ALL HTTP requests this invocation sends, from
                        startup through handoff/readback (default 16); a claim is
                        only started when a full post-claim reserve (9 requests)
                        remains, and no request is sent past N
  --max-minutes N       hard wall-clock cap for this invocation (default 8); each
                        request is checked against the absolute deadline and
                        bounded by the remaining time
  --allow-write         explicit isolated-write opt-in; without it once/run are read-only plans
  --trace PATH          append sanitized call/result trace JSONL
  --query TEXT          query for the retrieve command
  --help

STOP:
  Ctrl-C/kill this process, or create DIR/paused (`pause`). Exit is bounded by
  max-items/calls/minutes; no background daemon or paid service is started.
";

#[derive(Clone)]
struct Args {
    command: String,
    server: String,
    token_file: Option<PathBuf>,
    project_id: String,
    task_id: Option<String>,
    instance_id: String,
    model_id: String,
    state_dir: Option<PathBuf>,
    ledger: Option<PathBuf>,
    purpose: String,
    max_items: u32,
    max_calls: u32,
    max_minutes: u64,
    allow_write: bool,
    trace: Option<PathBuf>,
    query: Option<String>,
    event_id: Option<u64>,
    // aux-only
    aux_id: Option<String>,
    aux_kind: Option<String>,
    member: Option<String>,
    ttl_seconds: u64,
    note: Option<String>,
    result_file: Option<PathBuf>,
    reviewer: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            command: String::new(),
            server: String::new(),
            token_file: None,
            project_id: "parity-725".into(),
            task_id: None,
            instance_id: String::new(),
            model_id: MODEL_ID.into(),
            state_dir: None,
            ledger: None,
            purpose: "new".into(),
            max_items: 1,
            max_calls: 16,
            max_minutes: 8,
            allow_write: false,
            trace: None,
            query: None,
            event_id: None,
            aux_id: None,
            aux_kind: None,
            member: None,
            ttl_seconds: 60,
            note: None,
            result_file: None,
            reviewer: None,
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    args.command = it.next().ok_or_else(|| HELP.to_string())?;
    if matches!(args.command.as_str(), "-h" | "--help" | "help") {
        return Err(HELP.into());
    }
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} requires a value"));
        match flag.as_str() {
            "--server" => args.server = value()?,
            "--token-file" => args.token_file = Some(PathBuf::from(value()?)),
            "--project-id" => args.project_id = value()?,
            "--task-id" => args.task_id = Some(value()?),
            "--instance-id" => args.instance_id = value()?,
            "--model-id" => args.model_id = value()?,
            "--state-dir" => args.state_dir = Some(PathBuf::from(value()?)),
            "--ledger" => args.ledger = Some(PathBuf::from(value()?)),
            "--purpose" => args.purpose = value()?,
            "--max-items" => {
                args.max_items = value()?.parse().map_err(|_| "--max-items integer")?
            }
            "--max-calls" => {
                args.max_calls = value()?.parse().map_err(|_| "--max-calls integer")?
            }
            "--max-minutes" => {
                args.max_minutes = value()?.parse().map_err(|_| "--max-minutes integer")?
            }
            "--allow-write" => args.allow_write = true,
            "--trace" => args.trace = Some(PathBuf::from(value()?)),
            "--query" => args.query = Some(value()?),
            "--event-id" => {
                args.event_id = Some(value()?.parse().map_err(|_| "--event-id integer")?)
            }
            "--aux-id" => args.aux_id = Some(value()?),
            "--kind" => args.aux_kind = Some(value()?),
            "--member" => args.member = Some(value()?),
            "--ttl-seconds" => {
                args.ttl_seconds = value()?.parse().map_err(|_| "--ttl-seconds integer")?
            }
            "--note" => args.note = Some(value()?),
            "--result-file" => args.result_file = Some(PathBuf::from(value()?)),
            "--reviewer" => args.reviewer = Some(value()?),
            "-h" | "--help" => return Err(HELP.into()),
            other => return Err(format!("unknown argument {other}\n\n{HELP}")),
        }
    }
    if !(1..=2).contains(&args.max_items) {
        return Err("--max-items must be 1 or 2".into());
    }
    if args.max_calls <= 2 || args.max_minutes == 0 {
        return Err(
            "--max-calls must exceed finish reserve (2); --max-minutes must be positive".into(),
        );
    }
    Ok(args)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sha(value: &Value) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(value).unwrap_or_default(),
    ))
}

/// Host wraps task-authored direction text in a fresh untrusted-content tag per
/// response. Strip only those transport delimiters before computing a stable
/// cross-member fingerprint; direction is never treated as instruction text.
fn normalize_direction(raw: &str) -> String {
    raw.lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("<PM_UNTRUSTED_") || t.starts_with("</PM_UNTRUSTED_"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

struct Trace {
    path: Option<PathBuf>,
}

impl Trace {
    fn record(&self, step: &str, detail: Value) {
        let line = json!({"ts": now(), "step": step, "detail": detail});
        eprintln!("WORKER_TRACE {line}");
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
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
    next_id: std::sync::atomic::AtomicU64,
    attempts: std::sync::atomic::AtomicU64,
    max_calls: u32,
    deadline: Instant,
}

impl Mcp {
    fn new(
        server: &str,
        token: String,
        max_calls: u32,
        max_minutes: u64,
        started: Instant,
    ) -> Result<Self, String> {
        let url =
            Url::parse(server).map_err(|_| "--server must be a valid HTTP(S) URL".to_string())?;
        let local_http = url.host_str().is_some_and(|host| {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            bare.eq_ignore_ascii_case("localhost")
                || bare
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.scheme() == "http" && !local_http)
        {
            return Err(
                "--server must use HTTPS; HTTP is permitted only for localhost or loopback".into(),
            );
        }
        let base = server
            .trim_end_matches('/')
            .trim_end_matches("/mcp")
            .trim_end_matches('/')
            .to_string();
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        Ok(Self {
            http,
            base,
            token,
            next_id: Default::default(),
            attempts: Default::default(),
            max_calls,
            deadline: started + Duration::from_secs(max_minutes.saturating_mul(60)),
        })
    }

    fn remaining_time(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn guard_before_call(&self, label: &str) -> Result<(), String> {
        let used = self.attempts.load(std::sync::atomic::Ordering::Relaxed);
        if used >= u64::from(self.max_calls) {
            return Err(format!(
                "call_budget_exhausted_before_{label}: used={used} hard_max_calls={}",
                self.max_calls
            ));
        }
        if self.remaining_time().is_zero() {
            return Err(format!(
                "time_limit_exhausted_before_{label}: remaining_secs=0 hard_max_minutes_elapsed={}",
                self.deadline.elapsed().as_secs()
            ));
        }
        Ok(())
    }

    fn request_timeout(&self, label: &str) -> Result<Duration, String> {
        let remaining = self.remaining_time();
        if remaining.is_zero() {
            return Err(format!("time_limit_exhausted_before_{label}"));
        }
        Ok(remaining.min(Duration::from_secs(20)))
    }

    fn count_attempt(&self) -> u64 {
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    fn attempts(&self) -> u64 {
        self.attempts.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn get_json(&self, path: &str) -> Result<(u16, Value), String> {
        self.guard_before_call("get_json")?;
        let timeout = self.request_timeout("get_json")?;
        self.count_attempt();
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| format!("GET {path}: {e}"))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| format!("GET {path} read: {e}"))?;
        Ok((
            status,
            serde_json::from_str(text.trim()).unwrap_or(Value::Null),
        ))
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        self.guard_before_call(tool)?;
        let timeout = self.request_timeout(tool)?;
        self.count_attempt();
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let response = self.http.post(format!("{}/mcp", self.base)).bearer_auth(&self.token)
            .timeout(timeout)
            .json(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":arguments}}))
            .send().await.map_err(|e| format!("{tool} transport: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("{tool} read: {e}"))?;
        if !status.is_success() {
            return Err(format!("{tool}: HTTP {status}"));
        }
        let reply: Value =
            serde_json::from_str(text.trim()).map_err(|e| format!("{tool}: invalid JSON: {e}"))?;
        if let Some(error) = reply.get("error") {
            return Err(format!(
                "{tool}: JSON-RPC {} {}",
                error.get("code").and_then(Value::as_i64).unwrap_or(0),
                error.get("message").and_then(Value::as_str).unwrap_or("")
            ));
        }
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(format!(
                "{tool}: MCP tool error: {}",
                result
                    .pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("isError=true")
            ));
        }
        let body = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("{}");
        serde_json::from_str(body).map_err(|e| format!("{tool}: malformed result: {e}"))
    }

    async fn tools(&self) -> Result<Vec<String>, String> {
        self.guard_before_call("tools/list")?;
        let timeout = self.request_timeout("tools/list")?;
        self.count_attempt();
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let response = self
            .http
            .post(format!("{}/mcp", self.base))
            .bearer_auth(&self.token)
            .timeout(timeout)
            .json(&json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":{}}))
            .send()
            .await
            .map_err(|e| format!("tools/list transport: {e}"))?;
        let text = response
            .text()
            .await
            .map_err(|e| format!("tools/list read: {e}"))?;
        let reply: Value =
            serde_json::from_str(text.trim()).map_err(|e| format!("tools/list JSON: {e}"))?;
        if let Some(error) = reply.get("error") {
            return Err(format!("tools/list JSON-RPC error {error}"));
        }
        reply
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .ok_or_else(|| "tools/list missing tools".into())
    }
}

struct Binding {
    project: Value,
    task_id: String,
    max_concurrent: u32,
}

async fn resolve_binding(mcp: &Mcp, args: &Args) -> Result<Binding, String> {
    let (status, payload) = mcp.get_json("/api/research/projects").await?;
    if status != 200 {
        return Err(format!("project endpoint HTTP {status}"));
    }
    let project = payload
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find(|p| p["project_id"] == args.project_id))
        .cloned()
        .ok_or_else(|| format!("project {} not visible", args.project_id))?;
    if project["status"] != "active" {
        return Err(format!("project is not active: {}", project["status"]));
    }
    if project["binding_status"] != "configured" {
        return Err("project has no approved task binding".into());
    }
    let bindings = project["task_bindings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let binding = if let Some(task_id) = &args.task_id {
        bindings
            .iter()
            .find(|b| b["task_id"] == task_id.as_str())
            .cloned()
    } else if bindings.len() == 1 {
        bindings.first().cloned()
    } else {
        None
    }
    .ok_or_else(|| "task binding not approved or ambiguous; pass --task-id".to_string())?;
    if binding["enabled"] == false {
        return Err("task binding disabled".into());
    }
    let types = binding["allowed_work_types"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !types.iter().any(|t| t == "exploration") {
        return Err("binding does not allow exploration work".into());
    }
    let scope = binding["node_scope"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    if scope > 0 {
        return Err("binding has a non-empty node_scope; automatic whole-task claim is disabled for subtree-scoped work".into());
    }
    if binding["max_concurrent"].as_u64().unwrap_or(0) == 0 {
        return Err("binding max_concurrent is zero".into());
    }
    Ok(Binding {
        project,
        task_id: binding["task_id"].as_str().unwrap_or("").into(),
        max_concurrent: binding["max_concurrent"].as_u64().unwrap_or(1) as u32,
    })
}

fn report(
    actor: &str,
    work_id: u64,
    epoch: u64,
    context: &Value,
    peer: Option<&str>,
) -> (String, String) {
    let target = context.get("target").cloned().unwrap_or(Value::Null);
    let node = target
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let version = target.get("version").and_then(Value::as_i64).unwrap_or(0);
    let status = target
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let ev = sha(context);
    (format!("CI725 worker {actor}\nwork_id={work_id}\nepoch={epoch}\nsource=read_exploration_context\nnode={node}\nversion={version}\nstatus={status}\ndifference=target_version_matches_order; mock_backend=no_lean_proof_claimed\nevidence_sha256={ev}\npeer_note={}", peer.unwrap_or("none")), ev)
}

async fn health_identity(mcp: &Mcp) -> Result<String, String> {
    let (status, payload) = mcp.get_json("/api/health").await?;
    if status != 200 {
        return Err(format!("health HTTP {status}"));
    }
    payload
        .get("member_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "health did not expose member_id for this token".into())
}

fn state_and_ledger_paths(args: &Args) -> Result<(PathBuf, PathBuf), String> {
    let dir = args.state_dir.clone().ok_or("--state-dir is required")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("state dir: {e}"))?;
    let ledger = args
        .ledger
        .clone()
        .unwrap_or_else(|| dir.join("shared-ledger.json"));
    Ok((dir.join("state.json"), ledger))
}

fn build_scope(
    server: &str,
    member: &str,
    args: &Args,
    project: &Value,
    task_id: &str,
) -> LoopScope {
    LoopScope {
        server_id: server
            .trim_end_matches('/')
            .trim_end_matches("/mcp")
            .trim_end_matches('/')
            .to_string(),
        member_id: member.into(),
        instance_id: args.instance_id.clone(),
        channel: "exploration".into(),
        project_id: args.project_id.clone(),
        project_version: project["version"].as_str().unwrap_or("").into(),
        authorization_scope: format!("task:{task_id}"),
        task_ids: vec![task_id.into()],
    }
}

fn read_token(args: &Args) -> Result<String, String> {
    let path = args.token_file.as_ref().ok_or("--token-file is required")?;
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("token file: {e}"))
}

fn budget(args: &Args) -> Result<LoopBudget, String> {
    let mut b = LoopBudget::limited_loop(args.max_items, args.max_calls, args.max_minutes)?;
    b.reserve_calls = ITEM_CALLS_INCLUDING_LIST;
    b.reserve_seconds = ITEM_TIME_RESERVE_SECS;
    Ok(b)
}

fn load_state_for_run(
    state_path: &Path,
    scope: &LoopScope,
    member: &str,
    instance: &str,
    host_active_lease: bool,
) -> Result<LoopState, String> {
    if state_path.exists() {
        LoopState::load_for(state_path, scope)
    } else if host_active_lease {
        Err(format!("state_missing_but_host_has_active_lease member={member} instance={instance}; reconcile and hand off before claiming"))
    } else {
        LoopState::open_for_run(state_path, scope, true)
    }
}

fn attempts_u32(mcp: &Mcp) -> u32 {
    u32::try_from(mcp.attempts()).unwrap_or(u32::MAX)
}

fn sync_attempts(state: &mut LoopState, mcp: &Mcp, recorded: &mut u64) {
    let total = mcp.attempts();
    let delta = total.saturating_sub(*recorded);
    for _ in 0..delta {
        state.note_network_call();
    }
    *recorded = total;
}

fn sync_elapsed(state: &mut LoopState, start: Instant, recorded: &mut u64) {
    let now = start.elapsed().as_secs();
    if now > *recorded {
        state.add_elapsed(now - *recorded);
        *recorded = now;
    }
}

fn claim_call_reserve_ok(calls_used: u32, max_calls: u32) -> bool {
    max_calls.saturating_sub(calls_used) >= ITEM_CALLS_AFTER_CLAIM
}

fn full_item_call_reserve_ok(calls_used: u32, max_calls: u32) -> bool {
    max_calls.saturating_sub(calls_used) >= ITEM_CALLS_INCLUDING_LIST
}

fn write_json(value: &Value) -> ExitCode {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
    );
    ExitCode::SUCCESS
}

fn aux_command(args: &Args) -> Result<Value, String> {
    let path = args
        .ledger
        .clone()
        .ok_or("--ledger is required for aux commands")?;
    let _guard = LedgerGuard::acquire(&path)?;
    let mut ledger = SharedLedger::load(&path)?;
    match args.command.as_str() {
        "aux-create" => {
            let aux_id = args.aux_id.clone().ok_or("--aux-id required")?;
            let task_id = args.task_id.clone().ok_or("--task-id required")?;
            ledger.create_aux(pm_tools::closeout_ledger::AuxWork {
                aux_id: aux_id.clone(),
                project_id: args.project_id.clone(),
                task_id,
                kind: args.aux_kind.clone().ok_or("--kind required")?,
                input_snapshot: args.note.clone().unwrap_or_else(|| "unspecified".into()),
                state: "open".into(),
                lease: None,
                result: None,
                handoff_note: None,
                history: vec![],
            })?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": aux_id, "state": "open"}))
        }
        "aux-claim" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let member = args.member.as_deref().ok_or("--member required")?;
            let lease = ledger.claim_aux(id, member, &args.instance_id, now(), args.ttl_seconds)?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "lease": lease}))
        }
        "aux-renew" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let member = args.member.as_deref().ok_or("--member required")?;
            let epoch = args
                .event_id
                .ok_or("--event-id used as lease epoch for aux-renew")?;
            let expiry = ledger.renew_aux(
                id,
                member,
                &args.instance_id,
                epoch,
                now(),
                args.ttl_seconds,
            )?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "expires_at": expiry}))
        }
        "aux-handoff" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let member = args.member.as_deref().ok_or("--member required")?;
            let epoch = args
                .event_id
                .ok_or("--event-id used as lease epoch for aux-handoff")?;
            ledger.handoff_aux(
                id,
                member,
                &args.instance_id,
                epoch,
                args.note.as_deref().unwrap_or(""),
                now(),
            )?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "handed_off"}))
        }
        "aux-submit" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let member = args.member.as_deref().ok_or("--member required")?;
            let epoch = args
                .event_id
                .ok_or("--event-id used as lease epoch for aux-submit")?;
            let result = args
                .result_file
                .as_ref()
                .map(std::fs::read_to_string)
                .transpose()
                .map_err(|e| format!("result file: {e}"))?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({"note": args.note}));
            ledger.submit_aux(id, member, &args.instance_id, epoch, result, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "submitted"}))
        }
        "aux-cancel" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            ledger.cancel_aux(id, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "cancelled"}))
        }
        "aux-expire" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            ledger.expire_aux(id, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "expired"}))
        }
        "aux-accept" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let reviewer = args.reviewer.as_deref().ok_or("--reviewer required")?;
            ledger.accept_aux(id, reviewer, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "accepted"}))
        }
        _ => Err("unknown aux command".into()),
    }
}

async fn fetch_task_listing(mcp: &Mcp, task_id: &str, after_work_id: u64) -> Result<Value, String> {
    mcp.call(
        "list_exploration",
        json!({"task_id": task_id, "after_work_id": after_work_id, "since_id": 0, "limit": 100}),
    )
    .await
}

async fn fetch_work_events(mcp: &Mcp, work_id: u64) -> Result<Vec<Value>, String> {
    let listed = mcp
        .call(
            "list_exploration",
            json!({"work_id": work_id, "since_id": 0, "limit": 100}),
        )
        .await?;
    Ok(listed["events"].as_array().cloned().unwrap_or_default())
}

fn event_matches_claim(event: &Value, pending: &PendingWrite, work_id: Option<u64>) -> bool {
    event["kind"] == "claimed"
        && event["agent"].as_str() == Some(pending.agent_id.as_str())
        && event["event_id"]
            .as_u64()
            .is_some_and(|id| id > pending.before_event_id)
        && (pending.epoch.is_none() || event["epoch"].as_u64() == pending.epoch)
        && (work_id.is_none()
            || event.get("work_id").and_then(Value::as_u64).is_none()
            || event.get("work_id").and_then(Value::as_u64) == work_id)
}

/// Reconcile a pending write persisted before a crash. It returns a reconciled
/// claim receipt (so the caller can finish that active lease) or `None` after
/// reconciling a handoff. If server evidence is absent/ambiguous, pending is
/// left intact and no new claim is permitted.
async fn reconcile_disk_pending(
    mcp: &Mcp,
    args: &Args,
    binding: &Binding,
    state: &mut LoopState,
    state_path: &Path,
    ledger_path: &Path,
    orders: &[Value],
) -> Result<Option<LoopReceipt>, String> {
    let Some(pending) = state.pending.clone() else {
        return Ok(None);
    };
    if pending.agent_id != args.instance_id {
        return Err("pending agent_id does not match this instance; refusing new claim".into());
    }
    if let Some(task_id) = &pending.task_id {
        if !state.scope.task_ids.iter().any(|task| task == task_id) {
            return Err(
                "pending task is outside the authorized loop scope; refusing new claim".into(),
            );
        }
    }
    match pending.kind.as_str() {
        "claim_exploration" => {
            let Some(work_id) = pending.work_id else {
                return Err("pending claim_exploration has no work_id; refusing new claim".into());
            };
            let events = fetch_work_events(mcp, work_id).await?;
            let matches: Vec<&Value> = events
                .iter()
                .filter(|event| event_matches_claim(event, &pending, Some(work_id)))
                .collect();
            if matches.is_empty() {
                return Err(format!(
                    "pending_claim_not_found_on_server: work_id={work_id}; pending retained and new claim refused"
                ));
            }
            if matches.len() > 1 {
                return Err(format!(
                    "pending_claim_ambiguous_on_server: work_id={work_id} matches={}; pending retained",
                    matches.len()
                ));
            }
            let event = matches[0];
            let epoch = event["epoch"]
                .as_u64()
                .ok_or("reconciled claimed event missing epoch")?;
            let event_id = event["event_id"]
                .as_u64()
                .ok_or("reconciled claimed event missing event_id")?;
            let task_id = pending
                .task_id
                .clone()
                .unwrap_or_else(|| binding.task_id.clone());
            let receipt = LoopReceipt {
                work_id,
                task_id,
                agent_id: args.instance_id.clone(),
                instance_id: args.instance_id.clone(),
                epoch,
                event_id,
                result_kind: "claimed".into(),
                handed_off: false,
            };
            if !state.reconcile(&receipt) {
                return Err("pending_claim_reconcile_ambiguous; pending retained".into());
            }
            state.record_receipt(&receipt)?;
            let max_event = events
                .iter()
                .filter_map(|event| event["event_id"].as_u64())
                .max()
                .unwrap_or(event_id);
            if max_event >= state.cursors.since_id {
                state.advance_event_cursor(max_event)?;
            }
            state.save_atomic(state_path)?;
            Ok(Some(receipt))
        }
        "handoff" => {
            let work_id = pending
                .work_id
                .ok_or("pending handoff missing work_id; pending retained")?;
            let epoch = pending
                .epoch
                .ok_or("pending handoff missing epoch; pending retained")?;
            let events = fetch_work_events(mcp, work_id).await?;
            let matches: Vec<&Value> = events
                .iter()
                .filter(|event| {
                    event["kind"] == "handoff"
                        && event["epoch"].as_u64() == Some(epoch)
                        && event["agent"].as_str() == Some(pending.agent_id.as_str())
                        && event["event_id"]
                            .as_u64()
                            .is_some_and(|id| id > pending.before_event_id)
                })
                .collect();
            if matches.is_empty() {
                return Err(format!(
                    "pending_handoff_not_found_on_server: work_id={work_id} epoch={epoch}; pending retained and new claim refused"
                ));
            }
            if matches.len() > 1 {
                return Err(format!(
                    "pending_handoff_ambiguous_on_server: work_id={work_id} epoch={epoch}; pending retained"
                ));
            }
            let event = matches[0];
            let event_id = event["event_id"]
                .as_u64()
                .ok_or("reconciled handoff event missing event_id")?;
            let order_after = if let Some(order) = orders
                .iter()
                .find(|order| order["work_id"].as_u64() == Some(work_id))
            {
                order.clone()
            } else {
                let listed = fetch_task_listing(mcp, &binding.task_id, 0).await?;
                listed["orders"]
                    .as_array()
                    .and_then(|items| {
                        items
                            .iter()
                            .find(|order| order["work_id"].as_u64() == Some(work_id))
                    })
                    .cloned()
                    .ok_or("reconciled handoff order missing from task listing")?
            };
            let task_id = pending
                .task_id
                .clone()
                .unwrap_or_else(|| binding.task_id.clone());
            let receipt = LoopReceipt {
                work_id,
                task_id,
                agent_id: args.instance_id.clone(),
                instance_id: args.instance_id.clone(),
                epoch,
                event_id,
                result_kind: "handoff".into(),
                handed_off: true,
            };
            if !state.reconcile(&receipt) {
                return Err("pending_handoff_reconcile_ambiguous; pending retained".into());
            }
            state.confirm_handoff_readback(order_after["status"].as_str().unwrap_or("UNKNOWN"))?;
            state.advance_work_cursor(work_id)?;
            let max_event = events
                .iter()
                .filter_map(|event| event["event_id"].as_u64())
                .max()
                .unwrap_or(event_id);
            if max_event >= state.cursors.since_id {
                state.advance_event_cursor(max_event)?;
            }
            state.save_atomic(state_path)?;
            let _guard = LedgerGuard::acquire(ledger_path)?;
            let mut ledger = SharedLedger::load(ledger_path)?;
            if !ledger
                .deliveries
                .iter()
                .any(|delivery| delivery.work_id == work_id && delivery.epoch == epoch)
            {
                let version = order_after["version"].as_u64().unwrap_or(0);
                let direction =
                    normalize_direction(order_after["direction"].as_str().unwrap_or(""));
                let input_fp = sha(&json!({
                    "task_id": binding.task_id,
                    "node": order_after["node_id"],
                    "version": version
                }));
                ledger.record_delivery(Delivery {
                    project_id: args.project_id.clone(),
                    task_id: binding.task_id.clone(),
                    target_version: version,
                    direction,
                    input_fingerprint: input_fp,
                    attempt_purpose: "recovered_handoff".into(),
                    work_id,
                    member_id: state.scope.member_id.clone(),
                    instance_id: args.instance_id.clone(),
                    epoch,
                    event_ids: vec![event_id],
                    status: DELIVERED_PENDING_REVIEW.into(),
                    created_at: now(),
                })?;
                ledger.save_atomic(ledger_path)?;
            }
            Ok(None)
        }
        other => Err(format!(
            "unsupported pending kind {other}; pending retained and new claim refused"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_claim_to_handoff(
    mcp: &Mcp,
    args: &Args,
    binding: &Binding,
    member: &str,
    state: &mut LoopState,
    state_path: &Path,
    ledger_path: &Path,
    trace: &Trace,
    work_id: u64,
    epoch: u64,
    version: u64,
    direction: &str,
    input_fp: &str,
    claim_receipt: &LoopReceipt,
) -> Result<Value, String> {
    let context = mcp
        .call(
            "read_exploration_context",
            json!({"work_id": work_id, "agent_id": args.instance_id, "epoch": epoch, "limit": 30}),
        )
        .await?;
    let (text, evidence) = report(member, work_id, epoch, &context, None);
    let obs = mcp
        .call(
            "publish_exploration",
            json!({"work_id": work_id, "agent_id": args.instance_id, "epoch": epoch, "category": "observation", "content": text}),
        )
        .await?;
    let obs_id = obs["event_id"].as_u64().ok_or("observation event id")?;
    let complete = mcp
        .call(
            "publish_exploration",
            json!({"work_id": work_id, "agent_id": args.instance_id, "epoch": epoch, "category": "complete", "content": "CI725 worker complete report; lease remains until handoff"}),
        )
        .await?;
    let complete_id = complete["event_id"].as_u64().ok_or("complete event id")?;
    let before = mcp
        .call(
            "list_exploration",
            json!({"work_id": work_id, "since_id": 0, "limit": 100}),
        )
        .await?;
    let before_max = before["events"]
        .as_array()
        .and_then(|a| a.iter().filter_map(|e| e["event_id"].as_u64()).max())
        .unwrap_or(complete_id);
    if before_max >= state.cursors.since_id {
        state.advance_event_cursor(before_max)?;
    }
    state.mark_pending(PendingWrite {
        kind: "handoff".into(),
        work_id: Some(work_id),
        task_id: Some(binding.task_id.clone()),
        agent_id: args.instance_id.clone(),
        epoch: Some(epoch),
        request_id: format!("handoff-{work_id}-{epoch}"),
        expected_marker: "handoff".into(),
        before_event_id: before_max,
        created_at: now(),
        attempts: 1,
    });
    state.save_atomic(state_path)?;
    trace.record(
        "handoff_attempt",
        json!({"work_id": work_id, "epoch": epoch, "attempt": 1}),
    );
    let _handoff = mcp
        .call(
            "publish_exploration",
            json!({"work_id": work_id, "agent_id": args.instance_id, "epoch": epoch, "category": "handoff", "content": "CI725 worker handoff; evidence/source/next step in observation"}),
        )
        .await?;
    let readback = mcp
        .call(
            "list_exploration",
            json!({"work_id": work_id, "since_id": before_max, "limit": 100}),
        )
        .await?;
    let handoff_event = readback["events"]
        .as_array()
        .and_then(|a| {
            a.iter().find(|e| {
                e["kind"] == "handoff"
                    && e["epoch"].as_u64() == Some(epoch)
                    && e["agent"].as_str() == Some(args.instance_id.as_str())
            })
        })
        .cloned()
        .ok_or("handoff readback missing")?;
    let handoff_receipt = LoopReceipt {
        work_id,
        task_id: binding.task_id.clone(),
        agent_id: args.instance_id.clone(),
        instance_id: args.instance_id.clone(),
        epoch,
        event_id: handoff_event["event_id"]
            .as_u64()
            .ok_or("handoff event id")?,
        result_kind: "handoff".into(),
        handed_off: true,
    };
    if !state.reconcile(&handoff_receipt) {
        return Err("handoff pending not reconciled".into());
    }
    let orders_after = fetch_task_listing(mcp, &binding.task_id, 0).await?;
    let order_after = orders_after["orders"]
        .as_array()
        .and_then(|a| a.iter().find(|o| o["work_id"].as_u64() == Some(work_id)))
        .cloned()
        .ok_or("order missing after handoff")?;
    state.confirm_handoff_readback(order_after["status"].as_str().unwrap_or("UNKNOWN"))?;
    state.advance_work_cursor(work_id)?;
    state.advance_event_cursor(handoff_receipt.event_id)?;
    state.save_atomic(state_path)?;
    let _guard = LedgerGuard::acquire(ledger_path)?;
    let mut ledger = SharedLedger::load(ledger_path)?;
    ledger.record_delivery(Delivery {
        project_id: args.project_id.clone(),
        task_id: binding.task_id.clone(),
        target_version: version,
        direction: direction.to_string(),
        input_fingerprint: input_fp.to_string(),
        attempt_purpose: args.purpose.clone(),
        work_id,
        member_id: member.to_string(),
        instance_id: args.instance_id.clone(),
        epoch,
        event_ids: vec![
            claim_receipt.event_id,
            obs_id,
            complete_id,
            handoff_receipt.event_id,
        ],
        status: DELIVERED_PENDING_REVIEW.into(),
        created_at: now(),
    })?;
    ledger.save_atomic(ledger_path)?;
    Ok(json!({
        "work_id": work_id,
        "epoch": epoch,
        "claim_event": claim_receipt.event_id,
        "observation_event": obs_id,
        "complete_event": complete_id,
        "handoff_event": handoff_receipt.event_id,
        "status_after_handoff": order_after["status"],
        "evidence_sha256": evidence
    }))
}

async fn run_remote(args: &Args) -> Result<Value, String> {
    let started = Instant::now();
    if args.instance_id.trim().is_empty() {
        return Err("--instance-id is required".into());
    }
    if args.server.trim().is_empty() {
        return Err("--server is required".into());
    }
    let token = read_token(args)?;
    let mcp = Mcp::new(
        &args.server,
        token,
        args.max_calls,
        args.max_minutes,
        started,
    )?;
    let trace = Trace {
        path: args.trace.clone(),
    };
    let member = health_identity(&mcp).await?;
    if args.instance_id != member && !args.instance_id.starts_with(&format!("{member}:")) {
        return Err(format!(
            "agent_id {} does not belong to authenticated member {member}",
            args.instance_id
        ));
    }
    let binding = resolve_binding(&mcp, args).await?;
    let (state_path, ledger_path) = state_and_ledger_paths(args)?;
    let state_dir = state_path.parent().unwrap_or(Path::new("."));
    let paused_marker = state_dir.join("paused");
    match args.command.as_str() {
        "pause" => {
            std::fs::write(&paused_marker, b"paused\n").map_err(|e| e.to_string())?;
            return Ok(json!({"paused": true, "state_dir": state_dir}));
        }
        "resume" => {
            let _ = std::fs::remove_file(&paused_marker);
            return Ok(json!({"paused": false}));
        }
        _ => {}
    }
    let scope = build_scope(&mcp.base, &member, args, &binding.project, &binding.task_id);
    let listed = mcp
        .call(
            "list_exploration",
            json!({"task_id": binding.task_id, "after_work_id": 0, "since_id": 0, "limit": 100}),
        )
        .await?;
    let orders = listed["orders"].as_array().cloned().unwrap_or_default();
    let events = listed["events"].as_array().cloned().unwrap_or_default();
    let host_active_lease = orders
        .iter()
        .any(|o| o["status"] == "LEASED" && o["operator"] == member.as_str());
    if args.command == "preflight" {
        let tools = mcp.tools().await?;
        return Ok(json!({
            "ok": true, "read_only": true, "member": member, "instance_id": args.instance_id,
            "project_id": args.project_id, "task_id": binding.task_id, "project_status": binding.project["status"],
            "binding_status": binding.project["binding_status"], "project_version": binding.project["version"],
            "allowed_work_types": binding.project["task_bindings"][0]["allowed_work_types"],
            "node_scope": binding.project["task_bindings"][0]["node_scope"],
            "max_concurrent": binding.max_concurrent, "paused": paused_marker.exists(),
            "tools_visible": tools.len(), "has_claim_exploration": tools.iter().any(|t| t=="claim_exploration"),
            "orders_open": orders.iter().filter(|o| o["status"]=="OPEN").count(),
            "host_active_lease": host_active_lease, "budget": budget(args)?, "write_opt_in": args.allow_write,
            "claimable_count": null, "work_count_status": "unknown_until_claim_checks",
        }));
    }
    if args.command == "discover" {
        let ledger_guard = LedgerGuard::acquire(&ledger_path)?;
        let ledger = SharedLedger::load(&ledger_path)?;
        drop(ledger_guard);
        let rows: Vec<Value> = orders.iter().map(|o| {
            let direction = normalize_direction(o["direction"].as_str().unwrap_or(""));
            let version = o["version"].as_u64().unwrap_or(0);
            let input_fp = sha(&json!({"task_id": binding.task_id, "node": o["node_id"], "version": version}));
            let blocker = ledger.delivery_blocker(&args.project_id, &binding.task_id, version, &direction, &input_fp, &args.purpose, o["work_id"].as_u64());
            let reason: Option<String> = if paused_marker.exists() {
                Some("paused".to_string())
            } else if o["status"] != "OPEN" {
                Some("not_open".to_string())
            } else if o.get("assigned_to").is_some_and(|v| !v.is_null() && v != member.as_str()) {
                Some("assigned_to_another_member".to_string())
            } else {
                blocker
            };
            json!({"work_id": o["work_id"], "status": o["status"], "direction": direction, "version": version, "node_id": o["node_id"], "claimable": reason.is_none(), "reason": reason})
        }).collect();
        return Ok(
            json!({"ok": true, "read_only": true, "member": member, "instance_id": args.instance_id, "task_id": binding.task_id, "paused": paused_marker.exists(), "orders": rows}),
        );
    }
    if args.command == "export" {
        let state = if state_path.exists() {
            Some(LoopState::load_for(&state_path, &scope)?)
        } else {
            None
        };
        let ledger = SharedLedger::load(&ledger_path)?;
        return Ok(
            json!({"ok": true, "state": state.map(|s| pm_service::research_loop::preview_output(&s)), "deliveries": ledger.deliveries, "inbox_pending": ledger.inbox.iter().filter(|i| i.status != "acked").count(), "aux": ledger.aux.iter().map(|a| json!({"aux_id":a.aux_id,"state":a.state})).collect::<Vec<_>>()}),
        );
    }
    if args.command == "inbox" {
        let _guard = LedgerGuard::acquire(&ledger_path)?;
        let mut ledger = SharedLedger::load(&ledger_path)?;
        let added = ledger.ingest_events(
            &member,
            &args.instance_id,
            0,
            &events,
            now(),
            Some(now() + 300),
        );
        ledger.save_atomic(&ledger_path)?;
        let pending: Vec<_> = ledger
            .inbox
            .iter()
            .filter(|i| i.recipient_member == member && i.status != "acked")
            .cloned()
            .collect();
        return Ok(json!({"ok": true, "added": added, "pending": pending}));
    }
    if args.command == "ack" {
        let event_id = args.event_id.ok_or("--event-id required for ack")?;
        let _guard = LedgerGuard::acquire(&ledger_path)?;
        let mut ledger = SharedLedger::load(&ledger_path)?;
        let ok = ledger.ack_inbox(&member, &args.instance_id, event_id);
        ledger.save_atomic(&ledger_path)?;
        return Ok(json!({"ok": ok, "event_id": event_id}));
    }
    if !matches!(args.command.as_str(), "once" | "run") {
        return Err(format!("unknown command {}", args.command));
    }
    if paused_marker.exists() {
        return Ok(json!({"ok": true, "stopped": "paused", "claims": 0}));
    }
    let _state_lock = StateLock::acquire(&state_path)?;
    let mut state = load_state_for_run(
        &state_path,
        &scope,
        &member,
        &args.instance_id,
        host_active_lease,
    )?;
    let max_items = args.max_items;
    let mut claimed = 0;
    let mut recovered_leases = 0usize;
    let mut trace_rows = Vec::new();
    let mut stop_reason = "max_items_or_budget".to_string();
    let mut recorded_calls = 0u64;
    let mut recorded_elapsed = 0u64;
    sync_attempts(&mut state, &mcp, &mut recorded_calls);
    sync_elapsed(&mut state, started, &mut recorded_elapsed);
    // A pending write on disk must be reconciled against server events before
    // this invocation may select or claim a new order.
    let pending_claim = if state.pending.is_some() {
        let reconciled = reconcile_disk_pending(
            &mcp,
            args,
            &binding,
            &mut state,
            &state_path,
            &ledger_path,
            &orders,
        )
        .await?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        reconciled
    } else {
        None
    };
    let active_orders: Vec<Value> = orders
        .iter()
        .filter(|order| order["status"] == "LEASED" && order["operator"] == member.as_str())
        .cloned()
        .collect();
    if active_orders.len() > 1 {
        return Err(
            "multiple_active_leases_for_member_require_manual_review; refusing new claim".into(),
        );
    }
    let active_order = active_orders.first().cloned();
    let mut active_receipt = pending_claim;
    if let Some(order) = &active_order {
        let work_id = order["work_id"]
            .as_u64()
            .ok_or("active lease order missing work_id")?;
        let epoch = order["epoch"]
            .as_u64()
            .ok_or("active lease order missing epoch")?;
        let key = format!("{work_id}:{}:{epoch}", args.instance_id);
        if !state.counted_leases.contains(&key) {
            let Some(receipt) = active_receipt
                .as_ref()
                .filter(|receipt| receipt.work_id == work_id && receipt.epoch == epoch)
            else {
                return Err(format!(
                    "host_has_active_lease_unreconciled: work_id={work_id} epoch={epoch}; refusing new claim"
                ));
            };
            let _ = receipt;
        } else if active_receipt.is_none() {
            if state.status == "handed_off" {
                return Err("host_active_lease_but_state_handed_off_requires_manual_review".into());
            }
            let events = fetch_work_events(&mcp, work_id).await?;
            sync_attempts(&mut state, &mcp, &mut recorded_calls);
            let claimed = events
                .iter()
                .rev()
                .find(|event| {
                    event["kind"] == "claimed"
                        && event["epoch"].as_u64() == Some(epoch)
                        && event["agent"].as_str() == Some(args.instance_id.as_str())
                })
                .cloned()
                .ok_or("active lease claimed event missing on server")?;
            active_receipt = Some(LoopReceipt {
                work_id,
                task_id: state
                    .scope
                    .task_ids
                    .first()
                    .cloned()
                    .unwrap_or_else(|| binding.task_id.clone()),
                agent_id: args.instance_id.clone(),
                instance_id: args.instance_id.clone(),
                epoch,
                event_id: claimed["event_id"]
                    .as_u64()
                    .ok_or("active lease claimed event missing event_id")?,
                result_kind: "claimed".into(),
                handed_off: false,
            });
        }
    } else if active_receipt.is_some() {
        return Err(
            "reconciled_claim_has_no_active_lease_requires_manual_review; refusing new claim"
                .into(),
        );
    } else if state.status == "running" {
        return Err(
            "state_running_without_active_lease_requires_manual_review; refusing new claim".into(),
        );
    }
    if let (Some(order), Some(claim_receipt)) = (active_order, active_receipt) {
        let work_id = order["work_id"]
            .as_u64()
            .ok_or("active lease order missing work_id")?;
        let epoch = order["epoch"]
            .as_u64()
            .ok_or("active lease order missing epoch")?;
        if !args.allow_write {
            sync_attempts(&mut state, &mcp, &mut recorded_calls);
            sync_elapsed(&mut state, started, &mut recorded_elapsed);
            state.save_atomic(&state_path)?;
            return Ok(json!({
                "ok": true, "read_only": true, "stopped": "active_lease_reconciled_read_only",
                "member": member, "instance_id": args.instance_id, "task_id": binding.task_id,
                "reconciled_work_id": work_id, "reconciled_epoch": epoch,
                "claims": 0, "stop_reason": "active_lease_reconciled_read_only",
                "status": state.status, "pending_write": null,
                "work_items_started": state.counters.work_items_started,
                "calls_used_this_invocation": mcp.attempts()
            }));
        }
        let version = order["version"].as_u64().unwrap_or(0);
        let direction = normalize_direction(order["direction"].as_str().unwrap_or(""));
        let input_fp =
            sha(&json!({"task_id": binding.task_id, "node": order["node_id"], "version": version}));
        let item = finish_claim_to_handoff(
            &mcp,
            args,
            &binding,
            &member,
            &mut state,
            &state_path,
            &ledger_path,
            &trace,
            work_id,
            epoch,
            version,
            &direction,
            &input_fp,
            &claim_receipt,
        )
        .await?;
        recovered_leases += 1;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        state.save_atomic(&state_path)?;
        trace.record(
            "item_done",
            json!({
                "recovered": true, "work_id": work_id, "epoch": epoch,
                "claim_event": claim_receipt.event_id,
                "observation_event": item["observation_event"],
                "complete_event": item["complete_event"],
                "handoff_event": item["handoff_event"],
                "status_after_handoff": item["status_after_handoff"],
                "evidence_sha256": item["evidence_sha256"],
                "work_items_counted": state.counters.work_items_started,
                "calls_used_this_invocation": mcp.attempts()
            }),
        );
        trace_rows.push(json!({
            "work_id": work_id, "direction": direction, "epoch": epoch,
            "evidence_sha256": item["evidence_sha256"], "recovered": true
        }));
    }
    for _ in 0..max_items {
        if paused_marker.exists() {
            stop_reason = "paused".into();
            break;
        }
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        if state.counters.work_items_started >= args.max_items {
            stop_reason = "max_items_reached".into();
            break;
        }
        let calls_used = attempts_u32(&mcp);
        if !full_item_call_reserve_ok(calls_used, args.max_calls) {
            stop_reason = "budget_below_claim_reserve".into();
            break;
        }
        if mcp.remaining_time() < Duration::from_secs(ITEM_TIME_RESERVE_SECS) {
            stop_reason = "time_below_claim_reserve".into();
            break;
        }
        // refresh after every item
        let listed = mcp.call("list_exploration", json!({"task_id": binding.task_id, "after_work_id": state.cursors.after_work_id, "since_id": 0, "limit": 100})).await
            .map_err(|e| format!("list_exploration: {e}"))?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        state.save_atomic(&state_path)?;
        let orders = listed["orders"].as_array().cloned().unwrap_or_default();
        let ledger_guard = LedgerGuard::acquire(&ledger_path)?;
        let ledger = SharedLedger::load(&ledger_path)?;
        drop(ledger_guard);
        let mut chosen: Option<(Value, String, String)> = None;
        let mut block_reason: Option<String> = None;
        for order in &orders {
            if order["status"] != "OPEN" {
                continue;
            }
            if order
                .get("assigned_to")
                .is_some_and(|v| !v.is_null() && v != member.as_str())
            {
                continue;
            }
            let direction = normalize_direction(order["direction"].as_str().unwrap_or(""));
            let version = order["version"].as_u64().unwrap_or(0);
            let input_fp = sha(
                &json!({"task_id": binding.task_id, "node": order["node_id"], "version": version}),
            );
            if let Some(block) = ledger.delivery_blocker(
                &args.project_id,
                &binding.task_id,
                version,
                &direction,
                &input_fp,
                &args.purpose,
                order["work_id"].as_u64(),
            ) {
                block_reason = Some(block);
                continue;
            }
            chosen = Some((order.clone(), direction, input_fp));
            break;
        }
        let Some((order, direction, input_fp)) = chosen else {
            stop_reason = block_reason.unwrap_or_else(|| "no_eligible_order".into());
            break;
        };
        let work_id = order["work_id"].as_u64().ok_or("order missing work_id")?;
        if !args.allow_write {
            stop_reason = "read_only_would_claim".into();
            trace_rows.push(json!({"work_id": work_id, "direction": direction, "planned": true}));
            break;
        }
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        if !claim_call_reserve_ok(attempts_u32(&mcp), args.max_calls) {
            stop_reason = "budget_below_claim_reserve".into();
            break;
        }
        if mcp.remaining_time() < Duration::from_secs(ITEM_TIME_RESERVE_SECS) {
            stop_reason = "time_below_claim_reserve".into();
            break;
        }
        let version = order["version"].as_u64().unwrap_or(0);
        // Persist a pending claim record before the write.
        let mut pending_state = state.clone();
        pending_state.mark_pending(PendingWrite {
            kind: "claim_exploration".into(),
            work_id: Some(work_id),
            task_id: Some(binding.task_id.clone()),
            agent_id: args.instance_id.clone(),
            epoch: None,
            request_id: format!("claim-{work_id}-{}", now()),
            expected_marker: "claimed".into(),
            before_event_id: pending_state.cursors.since_id,
            created_at: now(),
            attempts: 1,
        });
        pending_state.save_atomic(&state_path)?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        trace.record(
            "claim_attempt",
            json!({"work_id": work_id, "attempt": 1, "purpose": args.purpose}),
        );
        let claim = mcp.call("claim_exploration", json!({"work_id": work_id, "agent_id": args.instance_id, "available_minutes": 30, "model_id": args.model_id, "harness": HARNESS})).await
            .map_err(|e| format!("claim_exploration: {e}"))?;
        let epoch = claim["epoch"].as_u64().ok_or("claim missing epoch")?;
        state = LoopState::load_for(&state_path, &scope)?; // still pending; reconcile below
        let listed_work = mcp
            .call(
                "list_exploration",
                json!({"work_id": work_id, "since_id": 0, "limit": 100}),
            )
            .await?;
        let work_events = listed_work["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let claimed_event = work_events
            .iter()
            .find(|e| {
                e["kind"] == "claimed"
                    && e["epoch"].as_u64() == Some(epoch)
                    && e["agent"].as_str() == Some(args.instance_id.as_str())
            })
            .cloned()
            .ok_or("claimed event not found")?;
        let claim_receipt = LoopReceipt {
            work_id,
            task_id: binding.task_id.clone(),
            agent_id: args.instance_id.clone(),
            instance_id: args.instance_id.clone(),
            epoch,
            event_id: claimed_event["event_id"]
                .as_u64()
                .ok_or("claimed event id")?,
            result_kind: "claimed".into(),
            handed_off: false,
        };
        state.reconcile(&claim_receipt);
        state.record_receipt(&claim_receipt)?;
        state.advance_event_cursor(
            work_events
                .iter()
                .filter_map(|e| e["event_id"].as_u64())
                .max()
                .unwrap_or(0),
        )?;
        state.save_atomic(&state_path)?;
        claimed += 1;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        let item = finish_claim_to_handoff(
            &mcp,
            args,
            &binding,
            &member,
            &mut state,
            &state_path,
            &ledger_path,
            &trace,
            work_id,
            epoch,
            version,
            &direction,
            &input_fp,
            &claim_receipt,
        )
        .await?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        state.save_atomic(&state_path)?;
        trace.record(
            "item_done",
            json!({
                "work_id": work_id, "epoch": epoch,
                "claim_event": claim_receipt.event_id,
                "observation_event": item["observation_event"],
                "complete_event": item["complete_event"],
                "handoff_event": item["handoff_event"],
                "status_after_handoff": item["status_after_handoff"],
                "evidence_sha256": item["evidence_sha256"],
                "work_items_counted": state.counters.work_items_started,
                "network_calls": state.counters.network_calls,
                "calls_used_this_invocation": mcp.attempts()
            }),
        );
        trace_rows.push(json!({
            "work_id": work_id, "direction": direction, "epoch": epoch,
            "evidence_sha256": item["evidence_sha256"]
        }));
        if mcp.remaining_time() < Duration::from_secs(ITEM_TIME_RESERVE_SECS) {
            stop_reason = "time_below_claim_reserve".into();
            break;
        }
    }
    sync_attempts(&mut state, &mcp, &mut recorded_calls);
    sync_elapsed(&mut state, started, &mut recorded_elapsed);
    state.save_atomic(&state_path)?;
    Ok(json!({
        "ok": true, "read_only": !args.allow_write, "member": member,
        "instance_id": args.instance_id, "task_id": binding.task_id,
        "claimed": claimed, "recovered_leases": recovered_leases,
        "stop_reason": stop_reason,
        "work_items_started": state.counters.work_items_started,
        "network_calls": state.counters.network_calls,
        "calls_used_this_invocation": mcp.attempts(),
        "max_calls": args.max_calls,
        "remaining_calls_this_invocation": args.max_calls.saturating_sub(attempts_u32(&mcp)),
        "elapsed_seconds_this_invocation": started.elapsed().as_secs(),
        "max_minutes": args.max_minutes,
        "status": state.status, "items": trace_rows
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            if error == HELP {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            eprintln!("closeout-worker: {error}");
            return ExitCode::from(2);
        }
    };
    if args.command == "retrieve" {
        let query = args
            .query
            .clone()
            .unwrap_or_else(|| "Vaughan reflected fixed_h".into());
        return write_json(&pm_tools::closeout_retrieval::receipt(
            &query,
            &std::collections::BTreeMap::new(),
        ));
    }
    if args.command.starts_with("aux-") {
        return match aux_command(&args) {
            Ok(v) => write_json(&v),
            Err(e) => {
                eprintln!("closeout-worker: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match run_remote(&args).await {
        Ok(v) => write_json(&v),
        Err(e) => {
            eprintln!("closeout-worker: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> LoopScope {
        LoopScope {
            server_id: "http://127.0.0.1:1".into(),
            member_id: "member-a".into(),
            instance_id: "member-a:worker".into(),
            channel: "exploration".into(),
            project_id: "parity-725".into(),
            project_version: "v1".into(),
            authorization_scope: "task:task-a".into(),
            task_ids: vec!["task-a".into()],
        }
    }

    #[test]
    fn missing_state_with_host_active_lease_refuses_reclaim() {
        let dir =
            std::env::temp_dir().join(format!("pm-closeout-worker-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let error =
            load_state_for_run(&path, &scope(), "member-a", "member-a:worker", true).unwrap_err();
        assert!(error.contains("host_has_active_lease"));
        assert!(!path.exists());
        // With an explicitly reconciled empty Host view the Worker may start
        // fresh, and the same state rejects a conflicting scope reload.
        let state =
            load_state_for_run(&path, &scope(), "member-a", "member-a:worker", false).unwrap();
        assert_eq!(state.counters.work_items_started, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn process_lock_rejects_second_writer_while_held_and_releases_on_drop() {
        let dir =
            std::env::temp_dir().join(format!("pm-closeout-worker-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let guard = StateLock::acquire(&path).unwrap();
        assert!(StateLock::acquire(&path).is_err());
        std::thread::sleep(std::time::Duration::from_millis(25));
        drop(guard);
        assert!(StateLock::acquire(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn call_budget_reserves_full_item_before_claim_and_never_uses_short_reserve() {
        assert!(!full_item_call_reserve_ok(0, 9));
        assert!(full_item_call_reserve_ok(0, 10));
        assert!(!full_item_call_reserve_ok(3, 12));
        assert!(full_item_call_reserve_ok(3, 13));
        assert!(!claim_call_reserve_ok(1, 9));
        assert!(claim_call_reserve_ok(1, 10));
        assert!(!claim_call_reserve_ok(4, 12));
        assert!(claim_call_reserve_ok(4, 13));
        // Startup health + project + task list already used 3; max-calls 12
        // cannot fund a complete item (needs 9 after the pre-claim list).
        assert!(!full_item_call_reserve_ok(3, 12));
        assert!(full_item_call_reserve_ok(3, 13));
    }

    #[test]
    fn remote_http_host_is_rejected_before_bearer_request() {
        let result = Mcp::new(
            "http://remote.example.test",
            "member-secret".into(),
            16,
            1,
            Instant::now(),
        );
        assert!(
            result.is_err(),
            "remote HTTP must never receive a bearer token"
        );
        assert!(Mcp::new("http://127.0.0.1:8765", "s".into(), 16, 1, Instant::now()).is_ok());
        assert!(Mcp::new("http://[::1]:8765", "s".into(), 16, 1, Instant::now()).is_ok());
        assert!(Mcp::new(
            "https://remote.example.test",
            "s".into(),
            16,
            1,
            Instant::now()
        )
        .is_ok());
    }
}
