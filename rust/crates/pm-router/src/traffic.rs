//! Query-only egress policy. Charge the serialized Host body, before Caddy.
//! A single critical section commits both member and shared buckets or neither.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::{Body, HttpBody};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use pm_service::auth::AuthContext;
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrafficMode {
    Off,
    #[default]
    Observe,
    Enforce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrafficConfig {
    pub mode: TrafficMode,
    pub member_bytes_per_sec: u32,
    pub global_bytes_per_sec: u32,
    pub requests_per_sec: u32,
    pub burst_seconds: u32,
    pub daily_bytes: u64,
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            mode: TrafficMode::Observe,
            member_bytes_per_sec: 256 * 1024,
            global_bytes_per_sec: 4 * 1024 * 1024,
            requests_per_sec: 4,
            burst_seconds: 8,
            daily_bytes: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Query {
    name: &'static str,
    cost: u32,
}

impl Query {
    pub const PROJECTS: Self = Self::new("project_read", 2);
    pub const TASK: Self = Self::new("task_overview", 8);
    pub const TASKS: Self = Self::new("tasks", 2);
    pub const QUEUE: Self = Self::new("dispatch_queue", 2);
    pub const LIVE: Self = Self::new("cluster_live", 4);
    pub const BOARD: Self = Self::new("leaderboard", 4);
    pub const VERIFIERS: Self = Self::new("cluster_verifiers", 4);

    const fn new(name: &'static str, cost: u32) -> Self {
        Self { name, cost }
    }

    // Never derive metric labels from user-provided JSON or charge writes.
    pub fn mcp(method: &str, name: Option<&str>, view: Option<&str>) -> Option<Self> {
        if method != "tools/call" {
            return None;
        }
        Some(match (name?, view) {
            ("get_task_overview", _) | ("inspect_task", Some("overview")) => {
                Self::new("mcp_get_task_overview", 8)
            }
            ("get_cluster_verifiers", _) => Self::new("mcp_get_cluster_verifiers", 4),
            ("get_leaderboard", _) => Self::new("mcp_get_leaderboard", 4),
            ("get_dispatch_queue", _) | ("list_work", Some("dispatch_queue")) => {
                Self::new("mcp_get_dispatch_queue", 2)
            }
            ("list_tasks", _) | ("list_work", Some("tasks")) => Self::new("mcp_list_tasks", 2),
            ("get_task_summary", _) | ("inspect_task", Some("summary")) => {
                Self::new("mcp_get_task_summary", 1)
            }
            _ => return None,
        })
    }
}

struct Bucket {
    updated: Instant,
    tokens: f64,
    capacity: f64,
    rate: f64,
}

impl Bucket {
    fn new(now: Instant, rate: u32, seconds: u32) -> Self {
        let rate = f64::from(rate);
        let capacity = rate * f64::from(seconds);
        Self {
            updated: now,
            tokens: capacity,
            capacity,
            rate,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
        self.updated = now;
    }

    fn wait(&mut self, now: Instant, cost: u64) -> f64 {
        self.refill(now);
        // Allow one large response from a full bucket, then repay its entire
        // cost before admitting more. A large task must never be locked out.
        ((cost as f64).min(self.capacity) - self.tokens).max(0.0) / self.rate
    }
}

#[derive(Default, Clone)]
struct Totals {
    queries: u64,
    bytes: u64,
    exceeded: u64,
    rejected: u64,
}

struct Member {
    bytes: Bucket,
    requests: Bucket,
    totals: BTreeMap<&'static str, Totals>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone)]
enum Principal {
    Public,
    Host,
    Member(String),
    Overflow,
}

struct Ledger {
    members: BTreeMap<Principal, Member>,
    global: Bucket,
    day: u64,
    used: u64,
}

pub(crate) struct Traffic {
    config: TrafficConfig,
    ledger: Mutex<Ledger>,
}

impl Traffic {
    pub fn new(config: TrafficConfig) -> Self {
        Self {
            config,
            ledger: Mutex::new(Ledger {
                members: BTreeMap::new(),
                global: Bucket::new(
                    Instant::now(),
                    config.global_bytes_per_sec,
                    config.burst_seconds,
                ),
                day: 0,
                used: 0,
            }),
        }
    }

    pub fn apply(
        self: &Arc<Self>,
        method: &Method,
        auth: &AuthContext,
        query: Query,
        response: Response,
    ) -> Response {
        if self.config.mode == TrafficMode::Off
            || !(response.status() == StatusCode::OK
                || response.status() == StatusCode::NOT_MODIFIED)
        {
            return response;
        }
        let principal = principal(auth);
        // Axum strips HEAD bodies after the handler returns. A forwarded
        // 304 can have an unknown size hint but never carries a body.
        let size = if method == Method::HEAD || response.status() == StatusCode::NOT_MODIFIED {
            Some(0)
        } else {
            response.body().size_hint().exact()
        };
        let (principal, wait, admitted) = self.ledger.lock().unwrap().charge(
            self.config,
            principal,
            query,
            size,
            Instant::now(),
            crate::now_seconds() as u64,
        );
        if !admitted && self.config.mode == TrafficMode::Enforce {
            return rate_limit_response(wait);
        }

        // Python fallback bodies are streamed without a length. Never buffer
        // or truncate a stream. Account data frames as they pass.
        if size.is_none() {
            let traffic = Arc::clone(self);
            return response.map(|body| {
                Body::new(body.map_frame(move |frame| {
                    if let Some(data) = frame.data_ref() {
                        let mut ledger = traffic.ledger.lock().unwrap();
                        ledger.record_frame(
                            &principal,
                            query,
                            data.len() as u64,
                            admitted,
                            Instant::now(),
                            crate::now_seconds() as u64,
                        );
                    }
                    frame
                }))
            });
        }
        response
    }

    /// Reject already-depleted budgets before entering an expensive read service.
    /// Authorization remains the caller's responsibility and must run first.
    pub fn preflight(&self, method: &Method, auth: &AuthContext, query: Query) -> Option<Response> {
        if self.config.mode != TrafficMode::Enforce || method == Method::HEAD {
            return None;
        }
        let wait = self.ledger.lock().unwrap().preflight(
            self.config,
            principal(auth),
            query,
            Instant::now(),
            crate::now_seconds() as u64,
        );
        (wait > 0).then(|| rate_limit_response(wait))
    }

    pub fn append_metrics(&self, output: &mut String) {
        if self.config.mode == TrafficMode::Off {
            return;
        }
        let rows: Vec<_> = self
            .ledger
            .lock()
            .unwrap()
            .members
            .iter()
            .map(|(id, member)| (id.clone(), member.totals.clone()))
            .collect();
        if rows.is_empty() {
            return;
        }
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        let mut counter = |metric: &str, help: &str, value: fn(&Totals) -> u64| {
            let name = format!("proofmesh_query_{metric}_total");
            writeln!(output, "# HELP {name} {help}").unwrap();
            writeln!(output, "# TYPE {name} counter").unwrap();
            for (id, totals) in &rows {
                let (kind, member) = match id {
                    Principal::Public => ("public", String::new()),
                    Principal::Host => ("host", String::new()),
                    Principal::Overflow => ("overflow", String::new()),
                    Principal::Member(id) => ("member", pm_domain::escape_prometheus_label(id)),
                };
                for (route, counts) in totals {
                    writeln!(
                        output,
                        "{name}{{kind=\"{kind}\",member=\"{member}\",route=\"{route}\"}} {}",
                        value(counts)
                    )
                    .unwrap();
                }
            }
        };
        counter(
            "requests",
            "Queries checked against the traffic budget.",
            |t| t.queries,
        );
        counter("body_bytes", "Response body bytes sent for queries.", |t| {
            t.bytes
        });
        counter("over_limit", "Queries exceeding the traffic budget.", |t| {
            t.exceeded
        });
        counter(
            "rejected",
            "Queries rejected by traffic enforcement.",
            |t| t.rejected,
        );
    }
}

fn principal(auth: &AuthContext) -> Principal {
    match &auth.member_id {
        Some(id) => Principal::Member(id.clone()),
        None if auth.authenticated() => Principal::Host,
        None => Principal::Public,
    }
}

fn rate_limit_response(wait: u64) -> Response {
    let mut denied = crate::routes::json_response(&json!({
        "error": "query rate limit exceeded", "retry_after_seconds": wait
    }));
    *denied.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    denied
        .headers_mut()
        .insert(header::RETRY_AFTER, wait.into());
    denied
}

impl Ledger {
    fn bounded_principal(&self, mut id: Principal) -> Principal {
        if self.members.len() >= 4096
            && !self.members.contains_key(&id)
            && matches!(id, Principal::Member(_))
        {
            id = Principal::Overflow;
        }
        id
    }

    fn preflight(
        &mut self,
        config: TrafficConfig,
        id: Principal,
        query: Query,
        now: Instant,
        unix: u64,
    ) -> u64 {
        self.advance_day(unix);
        let id = self.bounded_principal(id);
        let existed = self.members.contains_key(&id);
        let mut member = self.members.remove(&id).unwrap_or_else(|| Member {
            bytes: Bucket::new(now, config.member_bytes_per_sec, config.burst_seconds),
            requests: Bucket::new(now, config.requests_per_sec, config.burst_seconds),
            totals: BTreeMap::new(),
        });
        let req_wait = member.requests.wait(now, u64::from(query.cost));
        member.bytes.refill(now);
        self.global.refill(now);
        let byte_wait = if member.bytes.tokens <= 0.0 {
            (-member.bytes.tokens) / member.bytes.rate
        } else {
            0.0
        };
        let global_wait = if self.global.tokens <= 0.0 {
            (-self.global.tokens) / self.global.rate
        } else {
            0.0
        };
        let daily_wait = if config.daily_bytes > 0 && self.used >= config.daily_bytes {
            86400 - unix % 86400
        } else {
            0
        };
        let wait = req_wait
            .max(byte_wait)
            .max(global_wait)
            .max(daily_wait as f64);
        if wait > 0.0 {
            let totals = member.totals.entry(query.name).or_default();
            totals.queries += 1;
            totals.exceeded += 1;
            totals.rejected += 1;
            self.members.insert(id, member);
            return wait.ceil() as u64;
        } else if existed {
            self.members.insert(id, member);
        }
        0
    }

    fn advance_day(&mut self, unix: u64) {
        if unix / 86400 > self.day {
            self.day = unix / 86400;
            self.used = 0;
        }
    }

    fn record_frame(
        &mut self,
        id: &Principal,
        query: Query,
        bytes: u64,
        admitted: bool,
        now: Instant,
        unix: u64,
    ) {
        // A stream can sit idle or span midnight after its admission.
        self.advance_day(unix);
        self.members.get_mut(id).unwrap().bytes.refill(now);
        self.global.refill(now);
        self.record_bytes(id, query, bytes, admitted);
    }

    fn charge(
        &mut self,
        config: TrafficConfig,
        mut id: Principal,
        query: Query,
        size: Option<u64>,
        now: Instant,
        unix: u64,
    ) -> (Principal, u64, bool) {
        self.advance_day(unix);
        // Bound both in-memory state and Prometheus cardinality. Existing
        // identities keep their balances even when the table is full.
        id = self.bounded_principal(id);
        let member = self.members.entry(id.clone()).or_insert_with(|| Member {
            bytes: Bucket::new(now, config.member_bytes_per_sec, config.burst_seconds),
            requests: Bucket::new(now, config.requests_per_sec, config.burst_seconds),
            totals: BTreeMap::new(),
        });
        // Unknown-length responses still require positive credit to start.
        let bytes = size.unwrap_or(1);
        let mut wait = member.requests.wait(now, query.cost.into());
        // HEAD and 304 still spend request units, even when a previous
        // response left the byte buckets in debt or exceeded the daily cap.
        if bytes > 0 {
            wait = wait
                .max(member.bytes.wait(now, bytes))
                .max(self.global.wait(now, bytes));
            if config.daily_bytes > 0 && self.used.saturating_add(bytes) > config.daily_bytes {
                wait = wait.max((86400 - unix % 86400) as f64);
            }
        }
        let totals = member.totals.entry(query.name).or_default();
        totals.queries += 1;
        let admitted = wait == 0.0;
        if admitted {
            member.requests.tokens -= f64::from(query.cost);
        } else {
            totals.exceeded += 1;
            if config.mode == TrafficMode::Enforce {
                totals.rejected += 1;
                return (id, wait.ceil() as u64, false);
            }
        }
        self.record_bytes(&id, query, size.unwrap_or(0), admitted);
        (id, wait.ceil() as u64, admitted)
    }

    fn record_bytes(&mut self, id: &Principal, query: Query, bytes: u64, admitted: bool) {
        let member = self.members.get_mut(id).unwrap();
        member.totals.get_mut(query.name).unwrap().bytes += bytes;
        // In observe mode count actual traffic but simulate the same balances
        // that enforcement would leave after a rejection.
        if admitted {
            member.bytes.tokens -= bytes as f64;
            self.global.tokens -= bytes as f64;
            self.used = self.used.saturating_add(bytes);
        }
    }
}

#[cfg(test)]
mod preflight_tests;
#[cfg(test)]
mod router_tests;
#[cfg(test)]
mod tests;
