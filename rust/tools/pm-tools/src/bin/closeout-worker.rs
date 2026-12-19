//! #725 Closeout A — independent member Worker (client-side executable).
//!
//! One process holds one member token/instance and one primary work item.
//! Default is read-only; `--allow-write` plus a project binding is required
//! before any claim/publish/handoff. It reuses `research_loop` for durable
//! state and talks only to the Host's public HTTP `/api/*` and `/mcp` APIs.

use pm_service::research_loop::{
    LoopBudget, LoopReceipt, LoopScope, LoopState, PendingWrite, Publication, StateLock,
};
use pm_tools::closeout_ledger::{Delivery, LedgerGuard, SharedLedger, DELIVERED_PENDING_REVIEW};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MODEL_ID: &str = "gpt-5.4";
const HARNESS: &str = "deepseek-harness";
const ALLOWED_PURPOSES: [&str; 7] = [
    "new",
    "repair",
    "new_evidence",
    "new_version",
    "independent_reproduce",
    "handover_recovery",
    "recovered_handoff",
];
const MAX_EVIDENCE_BYTES: usize = 3800;
const LIST_PAGE_LIMIT: u64 = 100;
const MAX_LIST_PAGES: usize = 50;
/// Calls made by one complete item after the prospective claim: claim, work
/// events readback, context read, observation, complete, server ledger record,
/// pre-handoff events, handoff, handoff readback and final order refresh (plus
/// small safety margin for a blocker check).
const ITEM_CALLS_AFTER_CLAIM: u32 = 11;
/// One task-list call before the prospective claim plus the post-claim calls.
const ITEM_CALLS_INCLUDING_LIST: u32 = 12;
const ITEM_TIME_RESERVE_SECS: u64 = 5;
const HELP: &str = "\
closeout-worker — one member/process exploration worker (#725 Closeout A/B)

USAGE:
  closeout-worker <command> --server URL --token-file PATH --instance-id NAME [OPTIONS]
  closeout-worker aux-<action> --ledger PATH [AUX OPTIONS]

COMMANDS:
  preflight     read project binding, health identity, tools/list and budget; strictly read-only
  discover      list project scope and current exploration orders with eligibility reasons; read-only
  submit        formal submission for an existing active lease (--work-id N --epoch E --evidence-file PATH):
                publishes observation/complete, records to server E1 ledger BEFORE handoff
  once          plan or execute one bounded item (strictly read-only unless --allow-write)
  run           explicit limited loop (--max-items 1..=2) with pause/budget/no-work stop
  pause         set a persistent pause marker in --state-dir (no claim)
  resume        clear the pause marker
  export        print durable state/ledger summary (no secrets); strictly read-only
  inbox         fetch + persistently deduplicate & escalate task events into shared ledger
  ack           acknowledge an inbox event (--event-id N)
  retrieve      build the fixed three-source research-reference receipt (--query TEXT)
  aux-create / aux-claim / aux-renew / aux-cancel / aux-expire / aux-handoff / aux-submit / aux-accept
                local prototype shared-ledger auxiliary work operations; never formal proof admission
                (use --aux-id, --task-id, --kind, --member, --event-id, --ttl-seconds, --note, --result-file, --reviewer)

OPTIONS:
  --server URL          Rust Host base URL (or /mcp; loopback/local approved Host only by operator)
  --token-file PATH     this process's own member token; never a shared operator token bundle
  --project-id ID       default parity-725
  --task-id ID          required if the project has more than one approved binding
  --instance-id NAME    protocol agent_id for this process (must be member or member:suffix)
  --model-id ID         model tier identity (default gpt-5.4)
  --state-dir DIR       per-instance durable state directory
  --ledger PATH         local cache shared ledger (default DIR/shared-ledger.json)
  --purpose P           new | repair | new_evidence | new_version | independent_reproduce | handover_recovery | recovered_handoff
  --evidence-file PATH  formal research observation/evidence file (required for writes unless --drill)
  --summary TEXT        optional complete-report summary text
  --summary-file PATH   optional complete-report summary file
  --handoff-note TEXT   optional handoff note text
  --work-id N           target work_id for `submit`
  --epoch E             target lease epoch for `submit`
  --no-handoff          for `submit`, record server ledger receipt without releasing the lease
  --drill               explicit opt-in to emit marked fixed [DRILL] text instead of --evidence-file
  --local-ledger-only   skip POST /api/research/closeout/* (for hosts without research-closeout enabled)
  --max-items N         per-invocation item cap (default 1; `once` always forces 1; `run` allows 1..=2)
  --max-calls N         hard cap on ALL HTTP requests this invocation sends (default 24)
  --max-minutes N       hard wall-clock cap for this invocation (default 8)
  --allow-write         explicit isolated-write opt-in; without it zero disk or server writes occur
  --trace PATH          append sanitized call/result trace JSONL
  --query TEXT          query for the retrieve command
  --help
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
    // formal / drill submission options
    evidence_file: Option<PathBuf>,
    summary: Option<String>,
    summary_file: Option<PathBuf>,
    handoff_note: Option<String>,
    work_id: Option<u64>,
    epoch: Option<u64>,
    no_handoff: bool,
    drill: bool,
    local_ledger_only: bool,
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
            max_calls: 24,
            max_minutes: 8,
            allow_write: false,
            trace: None,
            query: None,
            event_id: None,
            evidence_file: None,
            summary: None,
            summary_file: None,
            handoff_note: None,
            work_id: None,
            epoch: None,
            no_handoff: false,
            drill: false,
            local_ledger_only: false,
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
            "--evidence-file" => args.evidence_file = Some(PathBuf::from(value()?)),
            "--summary" => args.summary = Some(value()?),
            "--summary-file" => args.summary_file = Some(PathBuf::from(value()?)),
            "--handoff-note" => args.handoff_note = Some(value()?),
            "--work-id" => args.work_id = Some(value()?.parse().map_err(|_| "--work-id integer")?),
            "--epoch" => args.epoch = Some(value()?.parse().map_err(|_| "--epoch integer")?),
            "--no-handoff" => args.no_handoff = true,
            "--drill" => args.drill = true,
            "--local-ledger-only" => args.local_ledger_only = true,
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
    if !ALLOWED_PURPOSES.contains(&args.purpose.as_str()) {
        return Err(format!(
            "invalid --purpose {:?}; expected one of: {}",
            args.purpose,
            ALLOWED_PURPOSES.join(", ")
        ));
    }
    if args.command == "once" {
        args.max_items = 1;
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

#[derive(Debug)]
enum McpError {
    Http {
        status: u16,
        retry_after: Option<u64>,
        detail: String,
    },
    Rpc {
        code: i64,
        message: String,
    },
    Tool(String),
    Transport(String),
    Budget(String),
    Other(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http {
                status,
                retry_after: Some(secs),
                detail,
            } => write!(f, "HTTP {status} (retry-after={secs}s): {detail}"),
            Self::Http { status, detail, .. } => write!(f, "HTTP {status}: {detail}"),
            Self::Rpc { code, message } => write!(f, "JSON-RPC {code} {message}"),
            Self::Tool(msg) => write!(f, "MCP tool error: {msg}"),
            Self::Transport(msg) => write!(f, "transport: {msg}"),
            Self::Budget(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl McpError {
    /// True when the request was explicitly rejected by the server (HTTP
    /// 4xx/5xx including 408/429, JSON-RPC error, or MCP tool error) or blocked
    /// by local budget before sending, so a pending write record may be cleared
    /// safely instead of deadlocking the worker. `Transport` errors (dropped
    /// connection / read failure) and `Other` (malformed 2xx body) stay
    /// ambiguous and retain `pending` for server-event reconciliation.
    fn is_deterministic_rejection(&self) -> bool {
        match self {
            Self::Http { status, .. } => (400..=599).contains(status),
            Self::Rpc { .. } | Self::Tool(_) | Self::Budget(_) => true,
            Self::Transport(_) | Self::Other(_) => false,
        }
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|secs| secs.min(60))
}

fn compression_hint(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("accept-encoding")
        || lower.contains("gzip")
        || lower.contains("zstd")
        || lower.contains("compress")
}

fn retry_delay_for_429(
    attempt: u32,
    retry_after: Option<u64>,
    remaining: Duration,
) -> Option<Duration> {
    let secs = retry_after.unwrap_or_else(|| (1u64 << attempt.min(5)).min(30));
    let delay = Duration::from_secs(secs.max(1));
    if remaining <= delay + Duration::from_millis(200) {
        None
    } else {
        Some(delay)
    }
}

fn is_readonly_mcp_tool(tool: &str) -> bool {
    matches!(tool, "list_exploration" | "read_exploration_context")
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
            .gzip(true)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let budget_secs = max_minutes
            .checked_mul(60)
            .ok_or_else(|| "--max-minutes overflows seconds".to_string())?;
        let deadline = started
            .checked_add(Duration::from_secs(budget_secs))
            .ok_or_else(|| "--max-minutes overflows monotonic clock".to_string())?;
        Ok(Self {
            http,
            base,
            token,
            next_id: Default::default(),
            attempts: Default::default(),
            max_calls,
            deadline,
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
        let mut attempt = 0u32;
        loop {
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
            let retry_after = parse_retry_after(response.headers());
            let text = response
                .text()
                .await
                .map_err(|e| format!("GET {path} read: {e}"))?;
            if status == 429 {
                if compression_hint(&text) {
                    return Err(format!(
                        "GET {path}: HTTP 429 compression negotiation rejected (gzip enabled): {}",
                        text.trim()
                    ));
                }
                if let Some(delay) =
                    retry_delay_for_429(attempt, retry_after, self.remaining_time())
                {
                    if self.attempts() < u64::from(self.max_calls) {
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                        continue;
                    }
                }
                return Err(format!(
                    "GET {path}: HTTP 429 rate-limited (budget/deadline reached)"
                ));
            }
            return Ok((
                status,
                serde_json::from_str(text.trim()).unwrap_or(Value::Null),
            ));
        }
    }

    async fn post_json_idempotent(&self, path: &str, body: &Value) -> Result<Value, McpError> {
        let mut attempt = 0u32;
        loop {
            self.guard_before_call(path).map_err(McpError::Budget)?;
            let timeout = self.request_timeout(path).map_err(McpError::Budget)?;
            self.count_attempt();
            let response = self
                .http
                .post(format!("{}{path}", self.base))
                .bearer_auth(&self.token)
                .timeout(timeout)
                .json(body)
                .send()
                .await
                .map_err(|e| McpError::Transport(format!("POST {path}: {e}")))?;
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers());
            let text = response
                .text()
                .await
                .map_err(|e| McpError::Transport(format!("POST {path} read: {e}")))?;
            if status == 429 {
                if compression_hint(&text) {
                    return Err(McpError::Http {
                        status,
                        retry_after,
                        detail: format!(
                            "POST {path}: compression negotiation rejected (gzip enabled): {}",
                            text.trim()
                        ),
                    });
                }
                if let Some(delay) =
                    retry_delay_for_429(attempt, retry_after, self.remaining_time())
                {
                    if self.attempts() < u64::from(self.max_calls) {
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                        continue;
                    }
                }
                return Err(McpError::Http {
                    status,
                    retry_after,
                    detail: format!("POST {path}: rate-limited (budget/deadline reached)"),
                });
            }
            if !(200..300).contains(&status) {
                return Err(McpError::Http {
                    status,
                    retry_after,
                    detail: format!("POST {path}: {}", text.trim()),
                });
            }
            return serde_json::from_str(text.trim())
                .map_err(|e| McpError::Other(format!("POST {path}: invalid JSON: {e}")));
        }
    }

    async fn record_server_delivery(&self, payload: &Value) -> Result<Value, String> {
        match self
            .post_json_idempotent("/api/research/closeout/deliveries", payload)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(err) if matches!(err.status(), Some(404 | 503)) => Err(format!(
                "server closeout ledger unavailable ({err}); enable the `research-closeout` route group on the Host or pass --local-ledger-only"
            )),
            Err(err) => Err(format!("server closeout ledger record failed: {err}")),
        }
    }

    async fn check_server_blocker(&self, payload: &Value) -> Result<Option<String>, String> {
        match self
            .post_json_idempotent("/api/research/closeout/delivery-blocker", payload)
            .await
        {
            Ok(reply) => Ok(if reply["blocked"].as_bool().ok_or("invalid server blocker response")? {
                reply["reason"].as_str().map(str::to_string).or_else(|| {
                    Some("duplicate_delivery_pending_review: blocked by server ledger".into())
                })
            } else {
                None
            }),
            Err(err) if matches!(err.status(), Some(404 | 503)) => Err(format!(
                "server closeout blocker unavailable ({err}); enable `research-closeout` or pass --local-ledger-only"
            )),
            Err(err) => Err(format!("server closeout blocker failed: {err}")),
        }
    }

    async fn find_server_delivery(
        &self,
        expected: &Value,
        member: &str,
    ) -> Result<Option<ServerReceipt>, String> {
        let project_id = expected["project_id"].as_str().ok_or("missing project")?;
        let task_id = expected["task_id"].as_str().ok_or("missing task")?;
        let mut after: Option<i64> = None;
        for _ in 0..MAX_LIST_PAGES {
            let mut path = format!(
                "/api/research/closeout/deliveries?project_id={}&task_id={}&limit={LIST_PAGE_LIMIT}",
                encode_query_component(project_id),
                encode_query_component(task_id),
            );
            if let Some(cursor) = after {
                path.push_str(&format!("&after_delivery_id={cursor}"));
            }
            let (status, payload) = self.get_json(&path).await?;
            if matches!(status, 404 | 503) {
                return Err(format!(
                    "server closeout ledger unavailable (HTTP {status}); enable `research-closeout` or pass --local-ledger-only"
                ));
            }
            if status != 200 {
                return Err(format!("server closeout list failed: HTTP {status}"));
            }
            let deliveries = payload["deliveries"]
                .as_array()
                .ok_or_else(|| "server closeout list missing deliveries array".to_string())?;
            if let Some(delivery) = deliveries.iter().find(|d| {
                d["work_id"] == expected["work_id"]
                    && d["epoch"] == expected["epoch"]
                    && d["member_id"] == member
            }) {
                return validate_delivery(delivery, expected, member).map(Some);
            }
            let has_more = payload["has_more"].as_bool().unwrap_or(false);
            let next = payload["next_after_delivery_id"].as_i64();
            if !has_more {
                return Ok(None);
            }
            match next {
                Some(cursor) if after.is_none_or(|prev| cursor > prev) => after = Some(cursor),
                _ => return Err("server closeout list pagination cursor did not advance".into()),
            }
        }
        Err("server closeout list exceeded MAX_LIST_PAGES".into())
    }

    async fn call_mcp(&self, tool: &str, arguments: Value) -> Result<Value, McpError> {
        let mut attempt = 0u32;
        loop {
            self.guard_before_call(tool).map_err(McpError::Budget)?;
            let timeout = self.request_timeout(tool).map_err(McpError::Budget)?;
            self.count_attempt();
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let response = self
                .http
                .post(format!("{}/mcp", self.base))
                .bearer_auth(&self.token)
                .timeout(timeout)
                .json(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":arguments}}))
                .send()
                .await
                .map_err(|e| McpError::Transport(format!("{tool}: {e}")))?;
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers());
            let text = response
                .text()
                .await
                .map_err(|e| McpError::Transport(format!("{tool} read: {e}")))?;
            if status == 429 {
                if compression_hint(&text) {
                    return Err(McpError::Http {
                        status,
                        retry_after,
                        detail: format!(
                            "{tool}: compression negotiation rejected (gzip enabled): {}",
                            text.trim()
                        ),
                    });
                }
                if is_readonly_mcp_tool(tool) {
                    if let Some(delay) =
                        retry_delay_for_429(attempt, retry_after, self.remaining_time())
                    {
                        if self.attempts() < u64::from(self.max_calls) {
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                            continue;
                        }
                    }
                }
                return Err(McpError::Http {
                    status,
                    retry_after,
                    detail: format!("{tool}: rate-limited (no blind write retry)"),
                });
            }
            if !(200..300).contains(&status) {
                return Err(McpError::Http {
                    status,
                    retry_after,
                    detail: format!("{tool}: {}", text.trim()),
                });
            }
            let reply: Value = serde_json::from_str(text.trim())
                .map_err(|e| McpError::Other(format!("{tool}: invalid JSON: {e}")))?;
            if let Some(error) = reply.get("error") {
                return Err(McpError::Rpc {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
            let result = reply.get("result").cloned().unwrap_or(Value::Null);
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                return Err(McpError::Tool(
                    result
                        .pointer("/content/0/text")
                        .and_then(Value::as_str)
                        .unwrap_or("isError=true")
                        .to_string(),
                ));
            }
            let body = result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            return serde_json::from_str(body)
                .map_err(|e| McpError::Other(format!("{tool}: malformed result: {e}")));
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        self.call_mcp(tool, arguments)
            .await
            .map_err(|e| format!("{tool}: {e}"))
    }

    async fn tools(&self) -> Result<Vec<String>, String> {
        let mut attempt = 0u32;
        loop {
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
            let status = response.status();
            let retry_after = parse_retry_after(response.headers());
            let text = response
                .text()
                .await
                .map_err(|e| format!("tools/list read: {e}"))?;
            if status.as_u16() == 429 {
                if compression_hint(&text) {
                    return Err(format!(
                        "tools/list: HTTP 429 compression negotiation rejected (gzip enabled): {}",
                        text.trim()
                    ));
                }
                if let Some(delay) =
                    retry_delay_for_429(attempt, retry_after, self.remaining_time())
                {
                    if self.attempts() < u64::from(self.max_calls) {
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                        continue;
                    }
                }
                return Err("tools/list: HTTP 429 rate-limited (budget/deadline reached)".into());
            }
            if !status.is_success() {
                return Err(format!("tools/list: HTTP {status}"));
            }
            let reply: Value =
                serde_json::from_str(text.trim()).map_err(|e| format!("tools/list JSON: {e}"))?;
            if let Some(error) = reply.get("error") {
                return Err(format!("tools/list JSON-RPC error {error}"));
            }
            return reply
                .pointer("/result/tools")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect()
                })
                .ok_or_else(|| "tools/list missing tools".into());
        }
    }
}

struct Binding {
    project: Value,
    task_id: String,
    allowed_work_types: Value,
    node_scope: Value,
    max_concurrent: u32,
}

impl Binding {
    fn includes_node(&self, node: &Value) -> bool {
        self.node_scope
            .as_array()
            .is_none_or(|nodes| nodes.is_empty() || nodes.contains(node))
    }
}

fn select_binding_from_payload(
    payload: &Value,
    project_id: &str,
    task_id_filter: Option<&str>,
    allow_scoped: bool,
) -> Result<Binding, String> {
    let project = payload
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find(|p| p["project_id"] == project_id))
        .cloned()
        .ok_or_else(|| format!("project {project_id} not visible"))?;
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
    let binding = if let Some(task_id) = task_id_filter {
        bindings
            .iter()
            .find(|b| b["task_id"].as_str() == Some(task_id))
            .cloned()
    } else if bindings.len() == 1 {
        bindings.first().cloned()
    } else {
        None
    }
    .ok_or_else(|| "task binding not approved or ambiguous; pass --task-id".to_string())?;
    if binding.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Err("task binding is disabled or missing explicit enabled=true".into());
    }
    let types = binding["allowed_work_types"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !types.iter().any(|t| t == "exploration") {
        return Err("binding does not allow exploration work".into());
    }
    match binding.get("node_scope") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.is_empty() => {}
        Some(Value::Array(items)) => {
            if !items
                .iter()
                .all(|item| item.as_str().is_some_and(|node| !node.trim().is_empty()))
            {
                return Err("binding node_scope contains invalid node IDs".into());
            }
            if !allow_scoped {
                return Err("binding has a non-empty node_scope; use preflight and explicit submit after claiming the scoped work through MCP".into());
            }
        }
        Some(_) => return Err("binding node_scope must be an array or null".into()),
    }
    let max_concurrent = binding
        .get("max_concurrent")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| "binding max_concurrent must be a positive integer".to_string())?;
    let task_id = binding
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "binding task_id is missing".to_string())?
        .to_string();
    Ok(Binding {
        allowed_work_types: binding["allowed_work_types"].clone(),
        node_scope: binding
            .get("node_scope")
            .cloned()
            .unwrap_or_else(|| json!([])),
        project,
        task_id,
        max_concurrent: u32::try_from(max_concurrent).unwrap_or(u32::MAX),
    })
}

async fn resolve_binding(mcp: &Mcp, args: &Args) -> Result<Binding, String> {
    let (status, payload) = mcp.get_json("/api/research/projects").await?;
    if status != 200 {
        return Err(format!("project endpoint HTTP {status}"));
    }
    select_binding_from_payload(
        &payload,
        &args.project_id,
        args.task_id.as_deref(),
        matches!(args.command.as_str(), "preflight" | "submit"),
    )
}

fn report(
    actor: &str,
    work_id: u64,
    epoch: u64,
    context: &Value,
    peer: Option<&str>,
    saved_evidence: Option<&str>,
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
    let ev = saved_evidence.map_or_else(|| sha(context), str::to_owned);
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

struct SubmissionContent {
    mode: &'static str,
    observation: String,
    complete: String,
    handoff: String,
    evidence_sha256: String,
}

fn read_bounded_text_file(path: &Path, flag: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{flag}: {e}"))?;
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim().to_string();
    if trimmed.is_empty() {
        return Err(format!("{flag} must not be empty"));
    }
    if trimmed.len() > MAX_EVIDENCE_BYTES {
        return Err(format!("{flag} exceeds {MAX_EVIDENCE_BYTES} bytes"));
    }
    Ok(trimmed)
}

fn is_drill_prefixed(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("[DRILL — NOT A FORMAL RESEARCH ARTIFACT]")
        || trimmed.starts_with("[DRILL]")
}

#[cfg(test)]
fn load_submission_content(
    args: &Args,
    actor: &str,
    work_id: u64,
    epoch: u64,
    context: &Value,
) -> Result<SubmissionContent, String> {
    load_submission_content_with_evidence(args, actor, work_id, epoch, context, None)
}

fn load_submission_content_with_evidence(
    args: &Args,
    actor: &str,
    work_id: u64,
    epoch: u64,
    context: &Value,
    saved_evidence: Option<&str>,
) -> Result<SubmissionContent, String> {
    let summary_override = if let Some(path) = &args.summary_file {
        Some(read_bounded_text_file(path, "--summary-file")?)
    } else if let Some(text) = &args.summary {
        let t = text.replace("\r\n", "\n").trim().to_string();
        if t.is_empty() || t.len() > MAX_EVIDENCE_BYTES {
            return Err(format!("--summary must be 1..={MAX_EVIDENCE_BYTES} bytes"));
        }
        Some(t)
    } else {
        None
    };
    if let Some(path) = &args.evidence_file {
        let observation = read_bounded_text_file(path, "--evidence-file")?;
        let evidence_sha256 = hex::encode(Sha256::digest(observation.as_bytes()));
        let complete = summary_override.unwrap_or_else(|| {
            format!(
                "Formal exploration complete report (work_id={work_id}, epoch={epoch}, evidence_sha256={evidence_sha256}); awaiting server ledger receipt before handoff."
            )
        });
        let handoff = args.handoff_note.clone().unwrap_or_else(|| {
            format!(
                "Formal handoff after server ledger receipt (evidence_sha256={evidence_sha256})."
            )
        });
        return Ok(SubmissionContent {
            mode: "formal",
            observation,
            complete,
            handoff,
            evidence_sha256,
        });
    }
    if args.drill {
        let (text, evidence_sha256) = report(actor, work_id, epoch, context, None, saved_evidence);
        let observation = format!("[DRILL — NOT A FORMAL RESEARCH ARTIFACT]\n{text}");
        let complete = summary_override.unwrap_or_else(|| {
            "[DRILL] CI725 worker complete report; lease remains until handoff".into()
        });
        let handoff = args.handoff_note.clone().unwrap_or_else(|| {
            "[DRILL] CI725 worker handoff; evidence/source/next step in observation".into()
        });
        return Ok(SubmissionContent {
            mode: "drill",
            observation,
            complete,
            handoff,
            evidence_sha256,
        });
    }
    Err(
        "refusing to publish fixed drill text: pass --evidence-file PATH for a formal submission, or --drill for an explicit drill run"
            .into(),
    )
}

fn state_and_ledger_paths(args: &Args, allow_create: bool) -> Result<(PathBuf, PathBuf), String> {
    let dir = args.state_dir.clone().ok_or("--state-dir is required")?;
    if allow_create {
        std::fs::create_dir_all(&dir).map_err(|e| format!("state dir: {e}"))?;
    }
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

fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn read_state_readonly(path: &Path, scope: &LoopScope) -> Result<Option<LoopState>, String> {
    match std::fs::metadata(path) {
        Ok(_) => LoopState::load_for(path, scope).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("stat loop state failed: {error}")),
    }
}

fn load_state_for_run(
    state_path: &Path,
    scope: &LoopScope,
    member: &str,
    instance: &str,
    host_active_lease: bool,
) -> Result<LoopState, String> {
    match std::fs::metadata(state_path) {
        Ok(_) => LoopState::load_for(state_path, scope),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if host_active_lease {
                Err(format!("state_missing_but_host_has_active_lease member={member} instance={instance}; reconcile and hand off before claiming"))
            } else {
                LoopState::open_for_run(state_path, scope, true)
            }
        }
        Err(error) => Err(format!("stat loop state failed: {error}")),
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
            let result = match args.result_file.as_ref() {
                Some(file) => {
                    let raw =
                        std::fs::read_to_string(file).map_err(|e| format!("result file: {e}"))?;
                    serde_json::from_str::<Value>(&raw)
                        .map_err(|e| format!("invalid JSON in --result-file: {e}"))?
                }
                None => json!({"note": args.note}),
            };
            ledger.submit_aux(id, member, &args.instance_id, epoch, result, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "submitted"}))
        }
        "aux-cancel" => {
            let id = args.aux_id.as_deref().ok_or("--aux-id required")?;
            let member = args
                .member
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .ok_or("--member required for aux-cancel")?;
            ledger.cancel_aux(id, now())?;
            ledger.save_atomic(&path)?;
            Ok(json!({"aux_id": id, "state": "cancelled", "cancelled_by": member}))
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

async fn fetch_task_listing_all(
    mcp: &Mcp,
    task_id: &str,
    start_after_work_id: u64,
    start_since_id: u64,
    paginate_events: bool,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let mut after_work_id = start_after_work_id;
    let mut since_id = start_since_id;
    let mut orders_by_id: BTreeMap<u64, Value> = BTreeMap::new();
    let mut events_by_id: BTreeMap<u64, Value> = BTreeMap::new();
    for _ in 0..MAX_LIST_PAGES {
        let listed = mcp
            .call(
                "list_exploration",
                json!({
                    "task_id": task_id,
                    "after_work_id": after_work_id,
                    "since_id": since_id,
                    "limit": LIST_PAGE_LIMIT,
                }),
            )
            .await?;
        let page_orders = listed["orders"].as_array().cloned().unwrap_or_default();
        let page_events = listed["events"].as_array().cloned().unwrap_or_default();
        let mut max_work = after_work_id;
        for order in &page_orders {
            if let Some(id) = order["work_id"].as_u64() {
                max_work = max_work.max(id);
                orders_by_id.insert(id, order.clone());
            }
        }
        let mut max_event = since_id;
        for event in &page_events {
            if let Some(id) = event["event_id"].as_u64() {
                max_event = max_event.max(id);
                events_by_id.insert(id, event.clone());
            }
        }
        let more_orders = (page_orders.len() as u64) >= LIST_PAGE_LIMIT && max_work > after_work_id;
        let more_events = paginate_events
            && (page_events.len() as u64) >= LIST_PAGE_LIMIT
            && max_event > since_id;
        after_work_id = max_work;
        since_id = max_event;
        if !more_orders && !more_events {
            return Ok((
                orders_by_id.into_values().collect(),
                events_by_id.into_values().collect(),
            ));
        }
    }
    Err(format!(
        "list_exploration for task {task_id} exceeded MAX_LIST_PAGES ({MAX_LIST_PAGES})"
    ))
}

async fn fetch_work_events_all(
    mcp: &Mcp,
    work_id: u64,
    start_since_id: u64,
) -> Result<Vec<Value>, String> {
    let mut since_id = start_since_id;
    let mut events_by_id: BTreeMap<u64, Value> = BTreeMap::new();
    for _ in 0..MAX_LIST_PAGES {
        let listed = mcp
            .call(
                "list_exploration",
                json!({"work_id": work_id, "since_id": since_id, "limit": LIST_PAGE_LIMIT}),
            )
            .await?;
        let page_events = listed["events"]
            .as_array()
            .ok_or("list_exploration missing events")?;
        let mut max_event = since_id;
        for event in page_events {
            if let Some(id) = event["event_id"].as_u64() {
                max_event = max_event.max(id);
                // The Host also returns messages addressed to this work from
                // other orders. Advance the cursor but never reuse their ids.
                if event["work_id"].as_u64() != Some(work_id) {
                    continue;
                }
                let mut event = event.clone();
                if let (Some(tag), Some(text)) = (
                    listed["untrusted_data_delimiter"].as_str(),
                    event["content"].as_str(),
                ) {
                    if let Some(inner) = text
                        .strip_prefix(&format!("<{tag}>\n"))
                        .and_then(|s| s.strip_suffix(&format!("\n</{tag}>")))
                    {
                        event["content"] = Value::String(inner.to_owned());
                    }
                }
                events_by_id.insert(id, event);
            }
        }
        if (page_events.len() as u64) >= LIST_PAGE_LIMIT && max_event > since_id {
            since_id = max_event;
        } else {
            return Ok(events_by_id.into_values().collect());
        }
    }
    Err(format!(
        "list_exploration events for work {work_id} exceeded MAX_LIST_PAGES ({MAX_LIST_PAGES})"
    ))
}

async fn fetch_single_order(
    mcp: &Mcp,
    task_id: &str,
    work_id: u64,
) -> Result<Option<Value>, String> {
    let listed = mcp
        .call(
            "list_exploration",
            json!({"work_id": work_id, "since_id": 0, "limit": 1}),
        )
        .await?;
    if let Some(found) = listed["orders"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|o| o["work_id"].as_u64() == Some(work_id))
        })
        .cloned()
    {
        return Ok(Some(found));
    }
    let (orders, _) =
        fetch_task_listing_all(mcp, task_id, work_id.saturating_sub(1), 0, false).await?;
    Ok(orders
        .into_iter()
        .find(|o| o["work_id"].as_u64() == Some(work_id)))
}

fn advance_work_monotonic(state: &mut LoopState, work_id: u64) -> Result<(), String> {
    if work_id >= state.cursors.after_work_id {
        state.advance_work_cursor(work_id)?;
    }
    Ok(())
}

fn advance_event_monotonic(state: &mut LoopState, event_id: u64) -> Result<(), String> {
    if event_id >= state.cursors.since_id {
        state.advance_event_cursor(event_id)?;
    }
    Ok(())
}

fn persist_local_delivery_cache(ledger_path: &Path, delivery: Delivery) -> Result<(), String> {
    let _guard = LedgerGuard::acquire_with_timeout(ledger_path, Duration::from_secs(5))?;
    let mut ledger = SharedLedger::load(ledger_path)?;
    if let Some(existing) = ledger
        .deliveries
        .iter_mut()
        .find(|d| d.work_id == delivery.work_id && d.epoch == delivery.epoch)
    {
        if existing.project_id != delivery.project_id || existing.task_id != delivery.task_id {
            return Err(
                "local ledger conflict: existing delivery belongs to another project/task".into(),
            );
        }
        let mut merged: BTreeSet<u64> = existing.event_ids.iter().copied().collect();
        merged.extend(delivery.event_ids.iter().copied());
        existing.event_ids = merged.into_iter().collect();
        existing.status = delivery.status;
        ledger.save_atomic(ledger_path)?;
        return Ok(());
    }
    ledger.record_delivery(delivery)?;
    ledger.save_atomic(ledger_path)
}

#[allow(clippy::too_many_arguments)]
fn delivery_payload(
    args: &Args,
    task_id: &str,
    version: u64,
    direction: &str,
    input_fp: &str,
    attempt_purpose: &str,
    work_id: u64,
    epoch: u64,
    event_ids: &[u64],
) -> Value {
    json!({
        "project_id": args.project_id,
        "task_id": task_id,
        "target_version": version,
        "direction": direction,
        "input_fingerprint": input_fp,
        "attempt_purpose": attempt_purpose,
        "work_id": work_id,
        "instance_id": args.instance_id,
        "epoch": epoch,
        "event_ids": event_ids,
    })
}

#[derive(serde::Deserialize)]
struct ServerReceipt {
    delivery_id: i64,
    event_ids: Vec<u64>,
    status: String,
    attempt_purpose: String,
}

// A successful HTTP exchange can still be a replay of a withdrawn receipt.
fn validate_delivery(
    delivery: &Value,
    payload: &Value,
    member: &str,
) -> Result<ServerReceipt, String> {
    let receipt: ServerReceipt = serde_json::from_value(delivery.clone())
        .map_err(|err| format!("invalid server receipt: {err}"))?;
    if receipt.delivery_id <= 0 || receipt.event_ids.is_empty() || receipt.event_ids.contains(&0) {
        return Err("server receipt missing positive delivery or event ids".into());
    }
    if !matches!(
        receipt.status.as_str(),
        DELIVERED_PENDING_REVIEW | "accepted"
    ) {
        return Err("server receipt is not pending review or accepted".into());
    }
    if delivery["member_id"] != member {
        return Err("server receipt member mismatch".into());
    }
    for (key, value) in payload.as_object().ok_or("expected delivery object")? {
        if delivery.get(key) != Some(value) {
            return Err(format!("server receipt mismatch: {key}"));
        }
    }
    Ok(receipt)
}

fn blocker_payload(
    args: &Args,
    task_id: &str,
    version: u64,
    direction: &str,
    input_fp: &str,
    attempt_purpose: &str,
    work_id: Option<u64>,
) -> Value {
    json!({
        "project_id": args.project_id,
        "task_id": task_id,
        "target_version": version,
        "direction": direction,
        "input_fingerprint": input_fp,
        "attempt_purpose": attempt_purpose,
        "work_id": work_id,
    })
}

fn observe_resumed_events(state: &mut LoopState, events: &[Value]) {
    for event in events {
        let Some(event_id) = event["event_id"].as_u64() else {
            continue;
        };
        let Some(work_id) = event["work_id"].as_u64() else {
            continue;
        };
        let reopened = matches!(event["kind"].as_str(), Some("resumed" | "reopened"));
        state.observe_event(event_id, work_id, reopened);
    }
}

fn require_write_content_args(args: &Args) -> Result<(), String> {
    if args.evidence_file.is_some() || args.drill {
        Ok(())
    } else {
        Err(
            "refusing to publish fixed drill text: pass --evidence-file PATH for a formal submission, or --drill for an explicit drill run"
                .into(),
        )
    }
}

fn event_matches_claim(event: &Value, pending: &PendingWrite, work_id: Option<u64>) -> bool {
    event["kind"] == "claimed"
        && event["agent"].as_str() == Some(pending.agent_id.as_str())
        && event["event_id"]
            .as_u64()
            .is_some_and(|id| id > pending.before_event_id)
        && (pending.epoch.is_none() || event["epoch"].as_u64() == pending.epoch)
        && event["work_id"].as_u64() == work_id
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
            let events = fetch_work_events_all(mcp, work_id, pending.before_event_id).await?;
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
            advance_event_monotonic(state, max_event)?;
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
            let events = fetch_work_events_all(mcp, work_id, pending.before_event_id).await?;
            let matches: Vec<&Value> = events
                .iter()
                .filter(|event| {
                    event["kind"] == "handoff"
                        && event["work_id"].as_u64() == Some(work_id)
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
                fetch_single_order(mcp, &binding.task_id, work_id)
                    .await?
                    .ok_or("reconciled handoff order missing from task listing")?
            };
            let task_id = pending
                .task_id
                .clone()
                .unwrap_or_else(|| binding.task_id.clone());
            let receipt = LoopReceipt {
                work_id,
                task_id: task_id.clone(),
                agent_id: args.instance_id.clone(),
                instance_id: args.instance_id.clone(),
                epoch,
                event_id,
                result_kind: "handoff".into(),
                handed_off: true,
            };
            let mut next_state = state.clone();
            if !next_state.reconcile(&receipt) {
                return Err("pending_handoff_reconcile_ambiguous; pending retained".into());
            }
            next_state.confirm_handoff_readback_after_event(
                order_after["status"].as_str().unwrap_or("UNKNOWN"),
            )?;
            advance_work_monotonic(&mut next_state, work_id)?;
            let max_event = events
                .iter()
                .filter_map(|event| event["event_id"].as_u64())
                .max()
                .unwrap_or(event_id);
            advance_event_monotonic(&mut next_state, max_event)?;

            // Persist the server E1 ledger receipt and local cache BEFORE
            // clearing `pending` in state.json so a crash leaves recovery safe.
            let version = order_after["version"].as_u64().unwrap_or(0);
            let direction = normalize_direction(order_after["direction"].as_str().unwrap_or(""));
            let input_fp = sha(&json!({
                "task_id": task_id,
                "node": order_after["node_id"],
                "version": version
            }));
            let mut cached_ids = vec![event_id];
            let mut status = DELIVERED_PENDING_REVIEW.to_owned();
            let mut purpose = "recovered_handoff".to_owned();
            if !args.local_ledger_only {
                let payload = delivery_payload(
                    args,
                    &task_id,
                    version,
                    &direction,
                    &input_fp,
                    "recovered_handoff",
                    work_id,
                    epoch,
                    &[event_id],
                );
                // An earlier formal receipt predates the handoff and has its
                // own event ids and purpose. Verify the rest of the binding.
                let mut expected = payload.clone();
                if let Some(fields) = expected.as_object_mut() {
                    fields.remove("event_ids");
                    fields.remove("attempt_purpose");
                }
                let member = &state.scope.member_id;
                let receipt = if let Some(stored) =
                    mcp.find_server_delivery(&expected, member).await?
                {
                    stored
                } else {
                    match mcp
                        .post_json_idempotent("/api/research/closeout/deliveries", &payload)
                        .await
                    {
                        Ok(reply) => validate_delivery(&reply["delivery"], &payload, member)?,
                        Err(err) if err.status() == Some(409) => mcp
                            .find_server_delivery(&expected, member)
                            .await?
                            .ok_or("conflicting handoff receipt; pending retained")?,
                        Err(err) => {
                            return Err(format!("server closeout ledger backfill failed: {err}"))
                        }
                    }
                };
                cached_ids.extend(receipt.event_ids);
                cached_ids.sort_unstable();
                cached_ids.dedup();
                status = receipt.status;
                purpose = receipt.attempt_purpose;
            }
            persist_local_delivery_cache(
                ledger_path,
                Delivery {
                    project_id: args.project_id.clone(),
                    task_id,
                    target_version: version,
                    direction,
                    input_fingerprint: input_fp,
                    attempt_purpose: purpose,
                    work_id,
                    member_id: state.scope.member_id.clone(),
                    instance_id: args.instance_id.clone(),
                    epoch,
                    event_ids: cached_ids,
                    status,
                    created_at: now(),
                },
            )?;
            next_state.publication = None;
            *state = next_state;
            state.save_atomic(state_path)?;
            Ok(None)
        }
        other => Err(format!(
            "unsupported pending kind {other}; pending retained and new claim refused"
        )),
    }
}

fn validate_target(context: &Value, order: &Value, claim: &LoopReceipt) -> Result<(), String> {
    let target = &context["target"];
    let node = order["node_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("order missing node ID")?;
    let version = order["version"].as_u64().ok_or("order missing version")?;
    if order["work_id"] != claim.work_id
        || order.get("task_id").is_some_and(|id| id != &claim.task_id)
        || order
            .get("current_version")
            .is_some_and(|value| value != version)
        || target["node_id"] != node
        || target["version"] != version
        || context
            .get("task_id")
            .is_some_and(|id| id != &claim.task_id)
        || context.get("work_id").is_some_and(|id| id != claim.work_id)
        || context.get("epoch").is_some_and(|id| id != claim.epoch)
    {
        return Err("target identity/version mismatch; refusing publication".into());
    }
    Ok(())
}

fn publication_event(
    events: &[Value],
    claim: &LoopReceipt,
    kind: &str,
    content: &str,
    after: u64,
) -> Result<Option<u64>, String> {
    let expected = content.replace("\r\n", "\n");
    let mut matches = events.iter().filter_map(|event| {
        let id = event["event_id"].as_u64()?;
        let actual = event["content"].as_str()?.replace("\r\n", "\n");
        (id > after
            && event["kind"] == kind
            && event["work_id"] == claim.work_id
            && event["epoch"] == claim.epoch
            && event["agent"] == claim.agent_id
            && actual.trim() == expected.trim())
        .then_some(id)
    });
    let matched = matches.next();
    if matches.next().is_some() {
        return Err(format!(
            "ambiguous {kind} publication; manual review required"
        ));
    }
    Ok(matched)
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
    order: &Value,
    claim_receipt: &LoopReceipt,
    skip_handoff: bool,
) -> Result<Value, String> {
    let version = order["version"].as_u64().ok_or("order missing version")?;
    let node_id = order["node_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("order missing node ID")?;
    let direction = normalize_direction(
        order["direction"]
            .as_str()
            .ok_or("order missing direction")?,
    );
    let direction = direction.as_str();
    let fingerprint = sha(&json!({"task_id":binding.task_id,"node":node_id,"version":version}));
    let input_fp = fingerprint.as_str();
    let min_reserve = if skip_handoff { 3 } else { 5 };
    if args.max_calls.saturating_sub(attempts_u32(mcp)) < min_reserve {
        return Err(format!(
            "insufficient_call_reserve_to_finish_lease: need>={min_reserve} remaining={}",
            args.max_calls.saturating_sub(attempts_u32(mcp))
        ));
    }
    if mcp.remaining_time().is_zero() {
        return Err("time_limit_exhausted_before_finish_lease".into());
    }
    let context = mcp
        .call(
            "read_exploration_context",
            json!({"work_id": work_id, "agent_id": args.instance_id, "epoch": epoch, "limit": 30}),
        )
        .await?;
    validate_target(&context, order, claim_receipt)?;
    let saved_evidence = state
        .publication
        .as_ref()
        .filter(|p| {
            p.work_id == work_id
                && p.epoch == epoch
                && p.claim_event == claim_receipt.event_id
                && p.node_id == node_id
                && p.version == version
        })
        .map(|p| p.evidence_sha256.clone());
    let content = load_submission_content_with_evidence(
        args,
        member,
        work_id,
        epoch,
        &context,
        saved_evidence.as_deref(),
    )?;
    // Reuse only the actual submitted text, even when a lease contains
    // other progress notes or a previous submission with different evidence.
    let existing_events = fetch_work_events_all(mcp, work_id, 0).await?;
    let existing_obs = if content.mode == "formal" && is_drill_prefixed(&content.observation) {
        None
    } else {
        publication_event(
            &existing_events,
            claim_receipt,
            "observation",
            &content.observation,
            claim_receipt.event_id,
        )?
    };
    let mut pub_journal = Publication {
        work_id,
        epoch,
        claim_event: claim_receipt.event_id,
        node_id: node_id.to_owned(),
        version,
        direction: direction.to_owned(),
        purpose: args.purpose.clone(),
        evidence_sha256: content.evidence_sha256.clone(),
        observation_event: existing_obs,
        complete_event: None,
        handoff_event: None,
    };
    let obs_id = if let Some(id) = existing_obs {
        id
    } else {
        state.publication = Some(pub_journal.clone());
        state.save_atomic(state_path)?;
        let obs = mcp
            .call(
                "publish_exploration",
                json!({
                    "work_id": work_id,
                    "agent_id": args.instance_id,
                    "epoch": epoch,
                    "category": "observation",
                    "content": content.observation,
                }),
            )
            .await?;
        let id = obs["event_id"].as_u64().ok_or("observation event id")?;
        pub_journal.observation_event = Some(id);
        id
    };
    let existing_complete = if content.mode == "formal" && is_drill_prefixed(&content.complete) {
        None
    } else {
        publication_event(
            &existing_events,
            claim_receipt,
            "complete",
            &content.complete,
            obs_id,
        )?
    };
    pub_journal.complete_event = existing_complete;
    let complete_id = if let Some(id) = existing_complete {
        id
    } else {
        state.publication = Some(pub_journal.clone());
        state.save_atomic(state_path)?;
        let complete = mcp
            .call(
                "publish_exploration",
                json!({
                    "work_id": work_id,
                    "agent_id": args.instance_id,
                    "epoch": epoch,
                    "category": "complete",
                    "content": content.complete,
                }),
            )
            .await?;
        let id = complete["event_id"].as_u64().ok_or("complete event id")?;
        pub_journal.complete_event = Some(id);
        id
    };
    state.publication = Some(pub_journal);
    let mut event_ids_set = BTreeSet::new();
    if claim_receipt.event_id > 0 {
        event_ids_set.insert(claim_receipt.event_id);
    }
    event_ids_set.insert(obs_id);
    event_ids_set.insert(complete_id);
    let pre_handoff_ids: Vec<u64> = event_ids_set.iter().copied().collect();

    // Record the formal delivery receipt on the server E1 ledger BEFORE
    // publishing `handoff` (while the lease is still held by this instance).
    let server_receipt = if args.local_ledger_only {
        None
    } else {
        let payload = delivery_payload(
            args,
            &binding.task_id,
            version,
            direction,
            input_fp,
            &args.purpose,
            work_id,
            epoch,
            &pre_handoff_ids,
        );
        let reply = mcp.record_server_delivery(&payload).await?;
        Some(validate_delivery(&reply["delivery"], &payload, member)?)
    };
    let server_delivery_id = server_receipt.as_ref().map(|r| r.delivery_id);
    let status = server_receipt.map_or_else(|| DELIVERED_PENDING_REVIEW.to_owned(), |r| r.status);
    trace.record(
        "server_delivery_recorded",
        json!({
            "work_id": work_id,
            "epoch": epoch,
            "mode": content.mode,
            "server_delivery_id": server_delivery_id,
            "local_ledger_only": args.local_ledger_only,
        }),
    );

    // Persist the evidence before giving up the lease. If the handoff
    // response is lost, reconciliation adds its event to this same row.
    persist_local_delivery_cache(
        ledger_path,
        Delivery {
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
            event_ids: pre_handoff_ids,
            status: status.clone(),
            created_at: now(),
        },
    )?;
    if skip_handoff {
        let max_seen = existing_events
            .iter()
            .filter_map(|e| e["event_id"].as_u64())
            .max()
            .unwrap_or(0)
            .max(obs_id)
            .max(complete_id);
        advance_event_monotonic(state, max_seen)?;
        state.save_atomic(state_path)?;
        return Ok(json!({
            "work_id": work_id,
            "epoch": epoch,
            "mode": content.mode,
            "handed_off": false,
            "claim_event": claim_receipt.event_id,
            "observation_event": obs_id,
            "complete_event": complete_id,
            "handoff_event": null,
            "server_delivery_id": server_delivery_id,
            "evidence_sha256": content.evidence_sha256,
        }));
    }

    let before_events = fetch_work_events_all(mcp, work_id, complete_id.saturating_sub(1)).await?;
    let before_max = before_events
        .iter()
        .filter_map(|e| e["event_id"].as_u64())
        .max()
        .unwrap_or(complete_id)
        .max(complete_id);
    mcp.guard_before_call("handoff")?;
    let _ = mcp.request_timeout("handoff")?;
    advance_event_monotonic(state, before_max)?;
    let prev_status = state.status.clone();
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
    let _handoff = match mcp
        .call_mcp(
            "publish_exploration",
            json!({
                "work_id": work_id,
                "agent_id": args.instance_id,
                "epoch": epoch,
                "category": "handoff",
                "content": content.handoff,
            }),
        )
        .await
    {
        Ok(handoff) => handoff,
        Err(err) if err.is_deterministic_rejection() => {
            state.pending = None;
            state.status = prev_status;
            state.save_atomic(state_path)?;
            return Err(format!("publish_exploration rejected: {err}"));
        }
        Err(err) => {
            return Err(format!("publish_exploration: {err}"));
        }
    };
    let readback_events = fetch_work_events_all(mcp, work_id, before_max).await?;
    let handoff_event = readback_events
        .iter()
        .find(|e| {
            e["kind"] == "handoff"
                && e["work_id"].as_u64() == Some(work_id)
                && e["epoch"].as_u64() == Some(epoch)
                && e["agent"].as_str() == Some(args.instance_id.as_str())
                && e["event_id"].as_u64().is_some_and(|id| id > before_max)
        })
        .ok_or("handoff readback missing")?;
    let handoff_event_id = handoff_event["event_id"]
        .as_u64()
        .ok_or("handoff event id")?;
    let handoff_receipt = LoopReceipt {
        work_id,
        task_id: binding.task_id.clone(),
        agent_id: args.instance_id.clone(),
        instance_id: args.instance_id.clone(),
        epoch,
        event_id: handoff_event_id,
        result_kind: "handoff".into(),
        handed_off: true,
    };
    let mut next_state = state.clone();
    if !next_state.reconcile(&handoff_receipt) {
        return Err("handoff pending not reconciled".into());
    }
    let order_after = fetch_single_order(mcp, &binding.task_id, work_id)
        .await?
        .ok_or("order missing after handoff")?;
    next_state.confirm_handoff_readback_after_event(
        order_after["status"].as_str().unwrap_or("UNKNOWN"),
    )?;
    advance_work_monotonic(&mut next_state, work_id)?;
    advance_event_monotonic(&mut next_state, handoff_receipt.event_id)?;
    next_state.publication = None;
    if let Some(pub_state) = &mut state.publication {
        pub_state.handoff_event = Some(handoff_event_id);
        state.save_atomic(state_path)?;
    }

    // Write local ledger cache BEFORE clearing `pending` in state.json.
    event_ids_set.insert(handoff_event_id);
    persist_local_delivery_cache(
        ledger_path,
        Delivery {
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
            event_ids: event_ids_set.into_iter().collect(),
            status,
            created_at: now(),
        },
    )?;
    *state = next_state;
    state.save_atomic(state_path)?;
    Ok(json!({
        "work_id": work_id,
        "epoch": epoch,
        "mode": content.mode,
        "handed_off": true,
        "claim_event": claim_receipt.event_id,
        "observation_event": obs_id,
        "complete_event": complete_id,
        "handoff_event": handoff_receipt.event_id,
        "server_delivery_id": server_delivery_id,
        "status_after_handoff": order_after["status"],
        "evidence_sha256": content.evidence_sha256,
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
    let wants_write = matches!(args.command.as_str(), "pause" | "resume" | "inbox" | "ack")
        || (args.allow_write && matches!(args.command.as_str(), "once" | "run" | "submit"));
    let (state_path, ledger_path) = state_and_ledger_paths(args, wants_write)?;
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
    if args.command == "export" {
        let state = read_state_readonly(&state_path, &scope)?;
        let ledger = SharedLedger::load(&ledger_path)?;
        return Ok(json!({
            "ok": true,
            "read_only": true,
            "state": state.map(|s| pm_service::research_loop::preview_output(&s)),
            "deliveries": ledger.deliveries,
            "inbox_pending": ledger.inbox.iter().filter(|i| i.status != "acked").count(),
            "aux": ledger.aux.iter().map(|a| json!({"aux_id": a.aux_id, "state": a.state})).collect::<Vec<_>>()
        }));
    }
    if args.command == "inbox" {
        let _guard = LedgerGuard::acquire(&ledger_path)?;
        let mut ledger = SharedLedger::load(&ledger_path)?;
        let start_since_id = ledger
            .inbox
            .iter()
            .filter(|i| i.recipient_member == member && i.recipient_instance == args.instance_id)
            .map(|i| i.event_id)
            .max()
            .unwrap_or(0);
        let (_, inbox_events) = fetch_task_listing_all(
            &mcp,
            &binding.task_id,
            i64::MAX as u64,
            start_since_id,
            true,
        )
        .await?;
        let ts = now();
        let added = ledger.ingest_events(
            &member,
            &args.instance_id,
            0,
            &inbox_events,
            ts,
            Some(ts.saturating_add(300)),
        );
        let escalated = ledger.escalate_due(ts);
        ledger.save_atomic(&ledger_path)?;
        let pending: Vec<_> = ledger
            .inbox
            .iter()
            .filter(|i| {
                i.recipient_member == member
                    && i.recipient_instance == args.instance_id
                    && i.status != "acked"
            })
            .cloned()
            .collect();
        return Ok(json!({
            "ok": true,
            "added": added,
            "escalated": escalated,
            "pending": pending
        }));
    }
    if args.command == "ack" {
        let event_id = args.event_id.ok_or("--event-id required for ack")?;
        let _guard = LedgerGuard::acquire(&ledger_path)?;
        let mut ledger = SharedLedger::load(&ledger_path)?;
        let ok = ledger.ack_inbox(&member, &args.instance_id, event_id);
        ledger.save_atomic(&ledger_path)?;
        return Ok(json!({"ok": ok, "event_id": event_id}));
    }
    let (orders, events) = fetch_task_listing_all(&mcp, &binding.task_id, 0, 0, false).await?;
    let host_active_lease = orders
        .iter()
        .any(|o| o["status"] == "LEASED" && o["operator"] == member.as_str());
    if args.command == "preflight" {
        let tools = mcp.tools().await?;
        return Ok(json!({
            "ok": true, "read_only": true, "member": member, "instance_id": args.instance_id,
            "project_id": args.project_id, "task_id": binding.task_id, "project_status": binding.project["status"],
            "binding_status": binding.project["binding_status"], "project_version": binding.project["version"],
            "allowed_work_types": binding.allowed_work_types,
            "node_scope": binding.node_scope,
            "max_concurrent": binding.max_concurrent, "paused": paused_marker.exists(),
            "tools_visible": tools.len(), "has_claim_exploration": tools.iter().any(|t| t=="claim_exploration"),
            "orders_open": orders.iter().filter(|o| o["status"]=="OPEN" && binding.includes_node(&o["node_id"])).count(),
            "host_active_lease": host_active_lease, "budget": budget(args)?,
            "max_calls": args.max_calls, "max_minutes": args.max_minutes,
            "write_opt_in": args.allow_write,
            "local_ledger_only": args.local_ledger_only,
            "claimable_count": null, "work_count_status": "unknown_until_claim_checks",
        }));
    }
    if args.command == "discover" {
        let ledger = args
            .local_ledger_only
            .then(|| SharedLedger::load(&ledger_path))
            .transpose()?;
        let mut rows: Vec<Value> = Vec::with_capacity(orders.len());
        for o in &orders {
            let direction = normalize_direction(o["direction"].as_str().unwrap_or(""));
            let version = o["version"].as_u64().unwrap_or(0);
            let input_fp =
                sha(&json!({"task_id": binding.task_id, "node": o["node_id"], "version": version}));
            let reason: Option<String> = if paused_marker.exists() {
                Some("paused".to_string())
            } else if o["status"] != "OPEN" {
                Some("not_open".to_string())
            } else if o
                .get("assigned_to")
                .is_some_and(|v| !v.is_null() && v != member.as_str())
            {
                Some("assigned_to_another_member".to_string())
            } else if let Some(ledger) = &ledger {
                ledger.delivery_blocker(
                    &args.project_id,
                    &binding.task_id,
                    version,
                    &direction,
                    &input_fp,
                    &args.purpose,
                    o["work_id"].as_u64(),
                )
            } else if mcp.attempts() < u64::from(args.max_calls) && !mcp.remaining_time().is_zero()
            {
                let payload = blocker_payload(
                    args,
                    &binding.task_id,
                    version,
                    &direction,
                    &input_fp,
                    &args.purpose,
                    o["work_id"].as_u64(),
                );
                mcp.check_server_blocker(&payload).await?
            } else {
                Some("server_blocker_unchecked_budget".to_string())
            };
            rows.push(json!({
                "work_id": o["work_id"],
                "status": o["status"],
                "direction": direction,
                "version": version,
                "node_id": o["node_id"],
                "claimable": reason.is_none(),
                "reason": reason
            }));
        }
        return Ok(json!({
            "ok": true,
            "read_only": true,
            "member": member,
            "instance_id": args.instance_id,
            "task_id": binding.task_id,
            "paused": paused_marker.exists(),
            "orders": rows
        }));
    }
    if args.command == "submit" {
        let work_id = args.work_id.ok_or("--work-id is required for submit")?;
        let epoch = args
            .epoch
            .filter(|e| *e > 0)
            .ok_or("--epoch (positive integer) is required for submit")?;
        let order = if let Some(found) = orders
            .iter()
            .find(|o| o["work_id"].as_u64() == Some(work_id))
        {
            found.clone()
        } else {
            fetch_single_order(&mcp, &binding.task_id, work_id)
                .await?
                .ok_or_else(|| format!("work order {work_id} not found"))?
        };
        if let Some(order_task) = order.get("task_id").and_then(Value::as_str) {
            if order_task != binding.task_id {
                return Err(format!(
                    "work order {work_id} belongs to task {order_task}, not {}",
                    binding.task_id
                ));
            }
        }
        if !binding.includes_node(&order["node_id"]) {
            return Err(format!(
                "work order {work_id} is outside the binding's explicit node_scope"
            ));
        }
        // A successful handoff releases the lease before its response can
        // be lost. Reconcile that exact write before requiring LEASED.
        let _state_lock = if args.allow_write {
            if paused_marker.exists() {
                return Ok(json!({"ok": true, "stopped": "paused", "submitted": false}));
            }
            Some(StateLock::acquire_with_timeout(
                &state_path,
                Duration::from_secs(2),
            )?)
        } else {
            None
        };
        let mut disk_state = if args.allow_write {
            read_state_readonly(&state_path, &scope)?
        } else {
            None
        };
        if let Some(state) = &mut disk_state {
            if let Some(pending) = &state.pending {
                if pending.work_id != Some(work_id) || pending.epoch.is_some_and(|e| e != epoch) {
                    return Err("pending write belongs to another attempt; recover it first".into());
                }
                let handoff = pending.kind == "handoff";
                reconcile_disk_pending(
                    &mcp,
                    args,
                    &binding,
                    state,
                    &state_path,
                    &ledger_path,
                    &orders,
                )
                .await?;
                if handoff {
                    return Ok(json!({
                        "ok": true, "read_only": false, "submitted": true, "recovered": true,
                        "member": member, "instance_id": args.instance_id, "task_id": binding.task_id,
                        "item": {"work_id":work_id, "epoch":epoch, "handed_off":true,
                                 "status_after_handoff":state.handoff_readback},
                        "calls_used_this_invocation": mcp.attempts(),
                    }));
                }
            }
        }
        if order["status"] != "LEASED" {
            return Err(format!(
                "work order {work_id} is not LEASED (status={})",
                order["status"]
            ));
        }
        if order["operator"].as_str() != Some(member.as_str()) {
            return Err(format!(
                "work order {work_id} lease is not owned by member {member}"
            ));
        }
        let holder_agent = order
            .get("agent")
            .or_else(|| order.get("agent_id"))
            .and_then(Value::as_str);
        if holder_agent != Some(args.instance_id.as_str()) {
            return Err(format!(
                "work order {work_id} lease agent {holder_agent:?} does not match --instance-id {}",
                args.instance_id
            ));
        }
        if order["epoch"].as_u64() != Some(epoch) {
            return Err(format!(
                "work order {work_id} epoch {} does not match --epoch {epoch}",
                order["epoch"]
            ));
        }
        let version = order["version"].as_u64().unwrap_or(0);
        let direction = normalize_direction(order["direction"].as_str().unwrap_or(""));
        if !args.allow_write {
            return Ok(json!({
                "ok": true,
                "read_only": true,
                "would_submit": true,
                "work_id": work_id,
                "epoch": epoch,
                "task_id": binding.task_id,
                "version": version,
                "direction": direction,
                "no_handoff": args.no_handoff,
                "has_evidence_file": args.evidence_file.is_some(),
                "drill": args.drill,
                "local_ledger_only": args.local_ledger_only,
                "calls_used_this_invocation": mcp.attempts(),
            }));
        }
        require_write_content_args(args)?;
        let mut state = match disk_state {
            Some(existing) => existing,
            None => LoopState::new(scope.clone())?,
        };
        let work_events = fetch_work_events_all(&mcp, work_id, 0).await?;
        let claimed_event = work_events
            .iter()
            .rev()
            .find(|e| {
                e["kind"] == "claimed"
                    && e["epoch"].as_u64() == Some(epoch)
                    && e["agent"].as_str() == Some(args.instance_id.as_str())
            })
            .cloned()
            .ok_or("active lease claimed event missing on server")?;
        let claim_receipt = LoopReceipt {
            work_id,
            task_id: binding.task_id.clone(),
            agent_id: args.instance_id.clone(),
            instance_id: args.instance_id.clone(),
            epoch,
            event_id: claimed_event["event_id"]
                .as_u64()
                .ok_or("active lease claimed event missing event_id")?,
            result_kind: "claimed".into(),
            handed_off: false,
        };
        let lease_key = format!("{work_id}:{}:{epoch}", args.instance_id);
        if !state.counted_leases.contains(&lease_key) {
            state.record_receipt(&claim_receipt)?;
        }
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
            &order,
            &claim_receipt,
            args.no_handoff,
        )
        .await?;
        return Ok(json!({
            "ok": true,
            "read_only": false,
            "submitted": true,
            "member": member,
            "instance_id": args.instance_id,
            "task_id": binding.task_id,
            "item": item,
            "calls_used_this_invocation": mcp.attempts(),
        }));
    }
    if !matches!(args.command.as_str(), "once" | "run") {
        return Err(format!("unknown command {}", args.command));
    }
    if paused_marker.exists() {
        return Ok(json!({"ok": true, "stopped": "paused", "claims": 0}));
    }
    if !args.allow_write {
        let state_opt = read_state_readonly(&state_path, &scope)?;
        if let Some(pending) = state_opt.as_ref().and_then(|s| s.pending.as_ref()) {
            return Ok(json!({
                "ok": true,
                "read_only": true,
                "stopped": "pending_write_present_read_only",
                "member": member,
                "instance_id": args.instance_id,
                "task_id": binding.task_id,
                "pending_kind": pending.kind,
                "pending_work_id": pending.work_id,
                "claims": 0,
                "calls_used_this_invocation": mcp.attempts(),
            }));
        }
        if host_active_lease {
            let active = orders
                .iter()
                .find(|o| o["status"] == "LEASED" && o["operator"] == member.as_str());
            return Ok(json!({
                "ok": true,
                "read_only": true,
                "stopped": "active_lease_present_read_only",
                "member": member,
                "instance_id": args.instance_id,
                "task_id": binding.task_id,
                "active_work_id": active.and_then(|o| o["work_id"].as_u64()),
                "active_epoch": active.and_then(|o| o["epoch"].as_u64()),
                "claims": 0,
                "calls_used_this_invocation": mcp.attempts(),
            }));
        }
        let after_work_id = state_opt.as_ref().map_or(0, |s| s.cursors.after_work_id);
        let reopened: Vec<u64> = state_opt
            .as_ref()
            .map(|s| s.reopened_work_ids.clone())
            .unwrap_or_default();
        let ledger = args
            .local_ledger_only
            .then(|| SharedLedger::load(&ledger_path))
            .transpose()?;
        let mut planned: Option<Value> = None;
        let mut block_reason: Option<String> = None;
        let mut candidates: Vec<Value> = Vec::new();
        let mut seen_ids: BTreeSet<u64> = BTreeSet::new();
        for wid in reopened {
            if let Some(o) = orders.iter().find(|o| o["work_id"].as_u64() == Some(wid)) {
                if seen_ids.insert(wid) {
                    candidates.push(o.clone());
                }
            }
        }
        for o in &orders {
            let Some(wid) = o["work_id"].as_u64() else {
                continue;
            };
            if wid > after_work_id && seen_ids.insert(wid) {
                candidates.push(o.clone());
            }
        }
        for order in &candidates {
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
            if let Some(ledger) = &ledger {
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
            } else {
                let payload = blocker_payload(
                    args,
                    &binding.task_id,
                    version,
                    &direction,
                    &input_fp,
                    &args.purpose,
                    order["work_id"].as_u64(),
                );
                if let Some(block) = mcp.check_server_blocker(&payload).await? {
                    block_reason = Some(block);
                    continue;
                }
            }
            planned = Some(json!({
                "work_id": order["work_id"],
                "direction": direction,
                "planned": true
            }));
            break;
        }
        let stop_reason = if planned.is_some() {
            "read_only_would_claim".to_string()
        } else {
            block_reason.unwrap_or_else(|| "no_eligible_order".to_string())
        };
        return Ok(json!({
            "ok": true,
            "read_only": true,
            "member": member,
            "instance_id": args.instance_id,
            "task_id": binding.task_id,
            "claimed": 0,
            "recovered_leases": 0,
            "stop_reason": stop_reason,
            "calls_used_this_invocation": mcp.attempts(),
            "items": planned.into_iter().collect::<Vec<_>>(),
        }));
    }
    require_write_content_args(args)?;
    let _state_lock = StateLock::acquire_with_timeout(&state_path, Duration::from_secs(2))?;
    let mut state = load_state_for_run(
        &state_path,
        &scope,
        &member,
        &args.instance_id,
        host_active_lease,
    )?;
    let max_items = args.max_items;
    let mut claimed = 0u32;
    let mut recovered_leases = 0usize;
    let mut trace_rows = Vec::new();
    let stop_reason: String;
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
    // Account for a recovered claim before the general event scan marks its
    // event as seen. The receipt path also counts the recovered lease once.
    observe_resumed_events(&mut state, &events);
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
            let work_events = fetch_work_events_all(&mcp, work_id, 0).await?;
            sync_attempts(&mut state, &mcp, &mut recorded_calls);
            let claimed_ev = work_events
                .iter()
                .rev()
                .find(|event| {
                    event["kind"] == "claimed"
                        && event["work_id"].as_u64() == Some(work_id)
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
                event_id: claimed_ev["event_id"]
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
        let direction = normalize_direction(order["direction"].as_str().unwrap_or(""));
        let work_id = order["work_id"]
            .as_u64()
            .ok_or("active lease order missing work_id")?;
        let epoch = order["epoch"]
            .as_u64()
            .ok_or("active lease order missing epoch")?;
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
            &order,
            &claim_receipt,
            false,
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
                "mode": item["mode"],
                "claim_event": claim_receipt.event_id,
                "observation_event": item["observation_event"],
                "complete_event": item["complete_event"],
                "handoff_event": item["handoff_event"],
                "server_delivery_id": item["server_delivery_id"],
                "status_after_handoff": item["status_after_handoff"],
                "evidence_sha256": item["evidence_sha256"],
                "work_items_counted": state.counters.work_items_started,
                "calls_used_this_invocation": mcp.attempts()
            }),
        );
        trace_rows.push(json!({
            "work_id": work_id, "direction": direction, "epoch": epoch,
            "mode": item["mode"],
            "server_delivery_id": item["server_delivery_id"],
            "evidence_sha256": item["evidence_sha256"], "recovered": true
        }));
    }
    loop {
        if paused_marker.exists() {
            stop_reason = "paused".into();
            break;
        }
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        if claimed >= max_items {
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
        // refresh after every item (paginated, plus any newly reopened events)
        let (page_orders, page_events) = fetch_task_listing_all(
            &mcp,
            &binding.task_id,
            state.cursors.after_work_id,
            state.cursors.since_id,
            true,
        )
        .await?;
        observe_resumed_events(&mut state, &page_events);
        let max_task_event = page_events
            .iter()
            .filter_map(|e| e["event_id"].as_u64())
            .max()
            .unwrap_or(0)
            .max(state.cursors.since_id);
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        state.save_atomic(&state_path)?;
        let reopened_ids: Vec<u64> = state.reopened_work_ids.clone();
        let reopened_set: BTreeSet<u64> = reopened_ids.iter().copied().collect();
        let mut candidates: Vec<Value> = Vec::new();
        let mut seen_ids: BTreeSet<u64> = BTreeSet::new();
        for wid in reopened_ids {
            if !seen_ids.insert(wid) {
                continue;
            }
            if let Some(o) = page_orders
                .iter()
                .find(|o| o["work_id"].as_u64() == Some(wid))
            {
                candidates.push(o.clone());
            } else if let Some(o) = fetch_single_order(&mcp, &binding.task_id, wid).await? {
                candidates.push(o);
            } else {
                state.take_reopened_work(wid);
            }
        }
        for order in page_orders {
            if let Some(wid) = order["work_id"].as_u64() {
                if seen_ids.insert(wid) {
                    candidates.push(order);
                }
            }
        }
        let ledger = if args.local_ledger_only {
            let _guard = LedgerGuard::acquire(&ledger_path)?;
            Some(SharedLedger::load(&ledger_path)?)
        } else {
            None
        };
        let mut chosen: Option<(Value, String)> = None;
        let mut block_reason: Option<String> = None;
        for order in &candidates {
            let Some(wid) = order["work_id"].as_u64() else {
                continue;
            };
            if order["status"] != "OPEN" {
                if reopened_set.contains(&wid)
                    && matches!(
                        order["status"].as_str(),
                        Some("CLOSED" | "ADOPTED" | "COMPLETED" | "CANCELLED")
                    )
                {
                    state.take_reopened_work(wid);
                }
                continue;
            }
            if order
                .get("assigned_to")
                .is_some_and(|v| !v.is_null() && v != member.as_str())
            {
                if reopened_set.contains(&wid) {
                    state.take_reopened_work(wid);
                }
                continue;
            }
            let direction = normalize_direction(order["direction"].as_str().unwrap_or(""));
            let version = order["version"].as_u64().unwrap_or(0);
            let input_fp = sha(
                &json!({"task_id": binding.task_id, "node": order["node_id"], "version": version}),
            );
            if let Some(ledger) = &ledger {
                if let Some(block) = ledger.delivery_blocker(
                    &args.project_id,
                    &binding.task_id,
                    version,
                    &direction,
                    &input_fp,
                    &args.purpose,
                    Some(wid),
                ) {
                    block_reason = Some(block);
                    continue;
                }
            } else {
                let payload = blocker_payload(
                    args,
                    &binding.task_id,
                    version,
                    &direction,
                    &input_fp,
                    &args.purpose,
                    Some(wid),
                );
                if let Some(block) = mcp.check_server_blocker(&payload).await? {
                    block_reason = Some(block);
                    continue;
                }
            }
            chosen = Some((order.clone(), direction));
            break;
        }
        let Some((order, direction)) = chosen else {
            advance_event_monotonic(&mut state, max_task_event)?;
            stop_reason = block_reason.unwrap_or_else(|| "no_eligible_order".into());
            break;
        };
        let work_id = order["work_id"].as_u64().ok_or("order missing work_id")?;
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
        let pre_claim_work_events =
            fetch_work_events_all(&mcp, work_id, state.cursors.since_id).await?;
        let max_work_event = pre_claim_work_events
            .iter()
            .filter_map(|e| e["event_id"].as_u64())
            .max()
            .unwrap_or(0);
        let before_event_id = max_task_event.max(max_work_event);
        mcp.guard_before_call("claim_exploration")?;
        let _ = mcp.request_timeout("claim_exploration")?;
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
            before_event_id,
            created_at: now(),
            attempts: 1,
        });
        pending_state.save_atomic(&state_path)?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        trace.record(
            "claim_attempt",
            json!({"work_id": work_id, "attempt": 1, "purpose": args.purpose}),
        );
        let claim = match mcp
            .call_mcp(
                "claim_exploration",
                json!({
                    "work_id": work_id,
                    "agent_id": args.instance_id,
                    "available_minutes": 30,
                    "model_id": args.model_id,
                    "harness": HARNESS,
                }),
            )
            .await
        {
            Ok(claim) => claim,
            Err(err) if err.is_deterministic_rejection() => {
                // Server definitively refused the claim; clear `pending` so the
                // worker does not deadlock waiting for a non-existent lease.
                state.pending = None;
                state.save_atomic(&state_path)?;
                return Err(format!("claim_exploration rejected: {err}"));
            }
            Err(err) => {
                return Err(format!("claim_exploration: {err}"));
            }
        };
        let epoch = claim["epoch"].as_u64().ok_or("claim missing epoch")?;
        state = LoopState::load_for(&state_path, &scope)?; // still pending; reconcile below
        let work_events = fetch_work_events_all(&mcp, work_id, before_event_id).await?;
        let claimed_event = work_events
            .iter()
            .find(|e| {
                e["kind"] == "claimed"
                    && e["work_id"].as_u64() == Some(work_id)
                    && e["epoch"].as_u64() == Some(epoch)
                    && e["agent"].as_str() == Some(args.instance_id.as_str())
            })
            .cloned()
            .ok_or("claimed event not found")?;
        let claim_event_id = claimed_event["event_id"]
            .as_u64()
            .ok_or("claimed event id")?;
        let claim_receipt = LoopReceipt {
            work_id,
            task_id: binding.task_id.clone(),
            agent_id: args.instance_id.clone(),
            instance_id: args.instance_id.clone(),
            epoch,
            event_id: claim_event_id,
            result_kind: "claimed".into(),
            handed_off: false,
        };
        if !state.reconcile(&claim_receipt) {
            return Err("claim pending reconciliation failed; pending retained".into());
        }
        state.take_reopened_work(work_id);
        state.record_receipt(&claim_receipt)?;
        let max_ev = work_events
            .iter()
            .filter_map(|e| e["event_id"].as_u64())
            .max()
            .unwrap_or(claim_event_id)
            .max(before_event_id);
        advance_event_monotonic(&mut state, max_ev)?;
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
            &order,
            &claim_receipt,
            false,
        )
        .await?;
        sync_attempts(&mut state, &mcp, &mut recorded_calls);
        sync_elapsed(&mut state, started, &mut recorded_elapsed);
        state.save_atomic(&state_path)?;
        trace.record(
            "item_done",
            json!({
                "work_id": work_id, "epoch": epoch,
                "mode": item["mode"],
                "claim_event": claim_receipt.event_id,
                "observation_event": item["observation_event"],
                "complete_event": item["complete_event"],
                "handoff_event": item["handoff_event"],
                "server_delivery_id": item["server_delivery_id"],
                "status_after_handoff": item["status_after_handoff"],
                "evidence_sha256": item["evidence_sha256"],
                "work_items_counted": state.counters.work_items_started,
                "network_calls": state.counters.network_calls,
                "calls_used_this_invocation": mcp.attempts()
            }),
        );
        trace_rows.push(json!({
            "work_id": work_id, "direction": direction, "epoch": epoch,
            "mode": item["mode"],
            "server_delivery_id": item["server_delivery_id"],
            "evidence_sha256": item["evidence_sha256"]
        }));
        if claimed >= max_items {
            stop_reason = "max_items_reached".into();
            break;
        }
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

    #[test]
    fn recovery_demands_one_exact_publication_and_a_current_target() {
        let claim = LoopReceipt {
            work_id: 1,
            task_id: "t".into(),
            agent_id: "a".into(),
            instance_id: "a".into(),
            epoch: 2,
            event_id: 3,
            result_kind: "claimed".into(),
            handed_off: false,
        };
        let complete = "Complete with evidence";
        let event = json!({"kind":"complete","work_id":1,"agent":"a","epoch":2,"event_id":4,"content":complete});
        let lookup = |events: &[Value]| publication_event(events, &claim, "complete", complete, 3);
        assert_eq!(lookup(std::slice::from_ref(&event)).unwrap(), Some(4));
        assert_eq!(lookup(&[]).unwrap(), None);
        assert!(lookup(&[event.clone(), event.clone()]).is_err());
        for (key, value) in [
            ("work_id", json!(2)),
            ("event_id", json!(3)),
            ("epoch", json!(1)),
            ("agent", json!("b")),
            ("content", json!("other")),
        ] {
            let mut changed = event.clone();
            changed[key] = value;
            assert_eq!(lookup(&[changed]).unwrap(), None);
        }
        let order = json!({"work_id":1,"version":7,"node_id":"N"});
        let mut ctx = json!({"target":{"node_id":"N","version":7}});
        validate_target(&ctx, &order, &claim).unwrap();
        for (key, value) in [("node_id", json!("other")), ("version", Value::Null)] {
            let mut changed = ctx.clone();
            changed["target"][key] = value;
            assert!(validate_target(&changed, &order, &claim).is_err());
        }
        ctx["epoch"] = json!(1);
        assert!(validate_target(&ctx, &order, &claim).is_err());
    }

    #[test]
    fn malformed_aux_file_preserves_active_lease() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.json");
        let file = dir.path().join("result.json");
        let mut args = Args {
            command: "aux-create".into(),
            ledger: Some(ledger.clone()),
            aux_id: Some("aux".into()),
            task_id: Some("t".into()),
            aux_kind: Some("reproduce".into()),
            member: Some("a".into()),
            instance_id: "a:worker".into(),
            ..Args::default()
        };
        aux_command(&args).unwrap();
        args.command = "aux-claim".into();
        let lease = aux_command(&args).unwrap();
        let before = std::fs::read(&ledger).unwrap();
        args.event_id = lease["lease"]["epoch"].as_u64();
        args.command = "aux-submit".into();
        args.result_file = Some(file.clone());
        std::fs::write(&file, b"{").unwrap();
        assert!(aux_command(&args)
            .unwrap_err()
            .contains("invalid JSON in --result-file"));
        assert_eq!(std::fs::read(&ledger).unwrap(), before);
        std::fs::write(file, b"{}").unwrap();
        aux_command(&args).unwrap();
    }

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
        assert!(!full_item_call_reserve_ok(0, ITEM_CALLS_INCLUDING_LIST - 1));
        assert!(full_item_call_reserve_ok(0, ITEM_CALLS_INCLUDING_LIST));
        assert!(!full_item_call_reserve_ok(3, ITEM_CALLS_INCLUDING_LIST + 2));
        assert!(full_item_call_reserve_ok(3, ITEM_CALLS_INCLUDING_LIST + 3));
        assert!(!claim_call_reserve_ok(1, ITEM_CALLS_AFTER_CLAIM));
        assert!(claim_call_reserve_ok(1, ITEM_CALLS_AFTER_CLAIM + 1));
        assert!(!claim_call_reserve_ok(4, ITEM_CALLS_AFTER_CLAIM + 3));
        assert!(claim_call_reserve_ok(4, ITEM_CALLS_AFTER_CLAIM + 4));
    }

    #[test]
    fn select_binding_is_fail_closed_on_enabled_and_node_scope() {
        let base = |binding: Value| {
            json!({
                "projects": [{
                    "project_id": "p1",
                    "status": "active",
                    "binding_status": "configured",
                    "version": "v1",
                    "task_bindings": [binding]
                }]
            })
        };
        assert!(select_binding_from_payload(
            &base(
                json!({"task_id": "t1", "allowed_work_types": ["exploration"], "max_concurrent": 1})
            ),
            "p1",
            Some("t1"),
            false,
        )
        .is_err());
        assert!(select_binding_from_payload(
            &base(json!({"task_id": "t1", "enabled": false, "allowed_work_types": ["exploration"], "max_concurrent": 1})),
            "p1",
            Some("t1"),
            false,
        )
        .is_err());
        assert!(select_binding_from_payload(
            &base(json!({"task_id": "t1", "enabled": true, "allowed_work_types": ["exploration"], "node_scope": ["n1"], "max_concurrent": 1})),
            "p1",
            Some("t1"),
            false,
        )
        .is_err());
        assert!(select_binding_from_payload(
            &base(json!({"task_id": "t1", "enabled": true, "allowed_work_types": ["exploration"], "node_scope": "root", "max_concurrent": 1})),
            "p1",
            Some("t1"),
            true,
        )
        .is_err());
        let selected = select_binding_from_payload(
            &json!({
                "projects": [{
                    "project_id": "p1",
                    "status": "active",
                    "binding_status": "configured",
                    "version": "v1",
                    "task_bindings": [
                        {"task_id": "t1", "enabled": true, "allowed_work_types": ["formal"], "node_scope": [], "max_concurrent": 1},
                        {"task_id": "t2", "enabled": true, "allowed_work_types": ["exploration"], "node_scope": null, "max_concurrent": 2}
                    ]
                }]
            }),
            "p1",
            Some("t2"),
            false,
        )
        .unwrap();
        assert_eq!(selected.task_id, "t2");
        assert_eq!(selected.max_concurrent, 2);
        assert_eq!(selected.allowed_work_types, json!(["exploration"]));
    }

    #[test]
    fn submission_content_requires_evidence_or_explicit_drill() {
        let ctx = json!({"target": {"node_id": "n1", "version": 2, "status": "OPEN"}});
        let base = Args::default();
        assert!(load_submission_content(&base, "m", 1, 1, &ctx).is_err());

        let drill = Args {
            drill: true,
            ..Args::default()
        };
        let d = load_submission_content(&drill, "m", 1, 1, &ctx).unwrap();
        assert_eq!(d.mode, "drill");
        assert!(d.observation.starts_with("[DRILL"));
        let mut ctx2 = ctx.clone();
        ctx2["seq"] = json!(2);
        let d2 = load_submission_content_with_evidence(
            &drill,
            "m",
            1,
            1,
            &ctx2,
            Some(&d.evidence_sha256),
        )
        .unwrap();
        assert_eq!(d2.observation, d.observation);
        assert!(is_drill_prefixed("  [DRILL] note"));
        assert!(is_drill_prefixed(&d.observation));
        assert!(!is_drill_prefixed("formal [DRILL] note"));

        let tmp = tempfile::tempdir().unwrap();
        let ev = tmp.path().join("evidence.md");
        std::fs::write(&ev, "Lemma proof sketch\r\nverified locally\r\n").unwrap();
        let mut formal = Args {
            evidence_file: Some(ev),
            ..Args::default()
        };
        let f = load_submission_content(&formal, "m", 1, 1, &ctx).unwrap();
        assert_eq!(f.mode, "formal");
        assert_eq!(f.observation, "Lemma proof sketch\nverified locally");
        assert_eq!(f.evidence_sha256.len(), 64);

        let big = tmp.path().join("big.md");
        std::fs::write(&big, "x".repeat(MAX_EVIDENCE_BYTES + 1)).unwrap();
        formal.evidence_file = Some(big);
        assert!(load_submission_content(&formal, "m", 1, 1, &ctx).is_err());
    }

    #[test]
    fn readonly_state_does_not_create_dir_or_lock_and_rejects_corrupt_json() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_dir = tmp.path().join("never-created");
        let args = Args {
            state_dir: Some(missing_dir.clone()),
            ..Args::default()
        };
        let (state_path, ledger_path) = state_and_ledger_paths(&args, false).unwrap();
        assert!(!missing_dir.exists());
        assert!(read_state_readonly(&state_path, &scope())
            .unwrap()
            .is_none());
        assert!(SharedLedger::load(&ledger_path)
            .unwrap()
            .deliveries
            .is_empty());
        assert!(!missing_dir.exists());

        std::fs::create_dir_all(&missing_dir).unwrap();
        std::fs::write(&state_path, b"{not json").unwrap();
        assert!(read_state_readonly(&state_path, &scope()).is_err());
    }

    #[tokio::test]
    async fn mcp_gzip_429_retry_no_write_retry_and_overflow_guard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // gzip.compress(b'{"ok":true}', mtime=0)
        const GZIP_OK: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 171, 86, 202, 207, 86, 178, 42, 41, 42, 77, 173, 5, 0,
            144, 95, 212, 167, 11, 0, 0, 0,
        ];

        assert!(Mcp::new(
            "http://127.0.0.1:1",
            "tok".into(),
            10,
            u64::MAX,
            Instant::now()
        )
        .is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_gzip = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_gzip_srv = saw_gzip.clone();
        let retry_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let retry_hits_srv = retry_hits.clone();
        let claim_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let claim_hits_srv = claim_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                if buf.is_empty() {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let lower = req.to_ascii_lowercase();
                if lower.contains("accept-encoding:") && lower.contains("gzip") {
                    saw_gzip_srv.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /gzip ") {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        GZIP_OK.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(GZIP_OK).await;
                } else if first_line.starts_with("GET /retry429 ") {
                    let hit = retry_hits_srv.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if hit == 0 {
                        let _ = stream
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow")
                            .await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                            .await;
                    }
                } else if first_line.starts_with("POST /mcp ") && req.contains("claim_exploration")
                {
                    let hit = claim_hits_srv.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if hit == 0 {
                        let _ = stream
                            .write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 14\r\nConnection: close\r\n\r\nalready leased")
                            .await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy")
                            .await;
                    }
                } else if first_line.starts_with("POST /mcp ") && req.contains("tools/list") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom")
                        .await;
                }
            }
        });

        let mcp = Mcp::new(
            &format!("http://{addr}"),
            "tok".into(),
            20,
            1,
            Instant::now(),
        )
        .unwrap();
        let (st, val) = mcp.get_json("/gzip").await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(val, json!({"ok": true}));
        assert!(saw_gzip.load(std::sync::atomic::Ordering::Relaxed));

        let (st2, val2) = mcp.get_json("/retry429").await.unwrap();
        assert_eq!(st2, 200);
        assert_eq!(val2, json!({"ok": true}));
        assert_eq!(retry_hits.load(std::sync::atomic::Ordering::Relaxed), 2);

        let err_409 = mcp
            .call_mcp("claim_exploration", json!({"work_id": 1}))
            .await
            .unwrap_err();
        assert!(err_409.is_deterministic_rejection());

        let err_429 = mcp
            .call_mcp("claim_exploration", json!({"work_id": 1}))
            .await
            .unwrap_err();
        assert!(err_429.is_deterministic_rejection());
        assert!(McpError::Http {
            status: 408,
            retry_after: None,
            detail: "timeout".into(),
        }
        .is_deterministic_rejection());
        assert!(McpError::Http {
            status: 503,
            retry_after: None,
            detail: "unavailable".into(),
        }
        .is_deterministic_rejection());
        assert!(McpError::Budget("exhausted".into()).is_deterministic_rejection());
        assert!(!McpError::Transport("eof".into()).is_deterministic_rejection());
        assert!(!McpError::Other("bad json".into()).is_deterministic_rejection());
        assert_eq!(claim_hits.load(std::sync::atomic::Ordering::Relaxed), 2);

        assert!(mcp.tools().await.is_err());
        server.abort();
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
