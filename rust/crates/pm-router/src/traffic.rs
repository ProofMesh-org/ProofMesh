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
    pub const PATROL_CANDIDATES: Self = Self::new("patrol_candidates", 2);
    pub const PATROL_DIGEST: Self = Self::new("patrol_digest", 2);
    pub const SYNC_HEALTH: Self = Self::new("sync_health", 1);
    pub const REFLUX_CONGESTION: Self = Self::new("reflux_congestion", 1);
    pub const TASK_BREAKER: Self = Self::new("task_breaker", 1);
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
        let principal = match &auth.member_id {
            Some(id) => Principal::Member(id.clone()),
            None if auth.authenticated() => Principal::Host,
            None => Principal::Public,
        };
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
            let mut denied = crate::routes::json_response(&json!({
                "error": "query rate limit exceeded", "retry_after_seconds": wait
            }));
            *denied.status_mut() = StatusCode::TOO_MANY_REQUESTS;
            denied
                .headers_mut()
                .insert(header::RETRY_AFTER, wait.into());
            return denied;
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

impl Ledger {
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
        if self.members.len() >= 4096
            && !self.members.contains_key(&id)
            && matches!(id, Principal::Member(_))
        {
            id = Principal::Overflow;
        }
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
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn metrics_group_samples_under_one_counter_type_per_family() {
        let traffic = Arc::new(Traffic::new(TrafficConfig::default()));
        let auth = AuthContext {
            member_id: Some("a\"b\\c\nd".into()),
            ..Default::default()
        };
        for query in [Query::TASKS, Query::QUEUE] {
            traffic.apply(&Method::GET, &auth, query, Response::new(Body::from("abc")));
        }
        let mut output = String::new();
        traffic.append_metrics(&mut output);
        let mut lines = output.lines().filter(|line| !line.starts_with("# HELP "));
        for (metric, value) in [
            ("requests", 1),
            ("body_bytes", 3),
            ("over_limit", 0),
            ("rejected", 0),
        ] {
            let name = format!("proofmesh_query_{metric}_total");
            assert_eq!(lines.next().unwrap(), format!("# TYPE {name} counter"));
            for route in ["dispatch_queue", "tasks"] {
                assert_eq!(
                    lines.next().unwrap(),
                    format!(
                        r#"{name}{{kind="member",member="a\"b\\c\nd",route="{route}"}} {value}"#
                    )
                );
            }
        }
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn empty_responses_spend_request_units_even_while_repaying_byte_debt() {
        let config = TrafficConfig {
            mode: TrafficMode::Enforce,
            member_bytes_per_sec: 10,
            global_bytes_per_sec: 10,
            requests_per_sec: 4,
            burst_seconds: 1,
            daily_bytes: 10,
        };
        let traffic = Traffic::new(config);
        let mut ledger = traffic.ledger.lock().unwrap();
        let now = Instant::now();
        let (id, _, admitted) =
            ledger.charge(config, Principal::Public, Query::TASKS, None, now, 1);
        assert!(admitted);
        ledger.record_frame(&id, Query::TASKS, 20, admitted, now, 1);
        let mut allowed = |bytes| {
            let (_, _, admitted) =
                ledger.charge(config, id.clone(), Query::TASKS, Some(bytes), now, 1);
            admitted
        };
        assert!(!allowed(1));
        assert!(allowed(0));
        assert!(!allowed(0));
        assert_eq!(ledger.used, 20);
    }

    #[test]
    fn failed_global_check_does_not_spend_member_credit_and_daily_resets() {
        let config = TrafficConfig {
            mode: TrafficMode::Enforce,
            member_bytes_per_sec: 10,
            global_bytes_per_sec: 12,
            requests_per_sec: 8,
            burst_seconds: 1,
            daily_bytes: 22,
        };
        let traffic = Traffic::new(config);
        let mut ledger = traffic.ledger.lock().unwrap();
        let start = Instant::now();
        let mut send = |id, bytes, seconds| {
            let (_, wait, _) = ledger.charge(
                config,
                id,
                Query::TASK,
                Some(bytes),
                start + Duration::from_secs(seconds),
                86390 + seconds,
            );
            wait
        };
        assert_eq!(send(Principal::Public, 10, 0), 0);
        assert_eq!(send(Principal::Host, 10, 0), 1);
        assert_eq!(send(Principal::Host, 2, 0), 0);
        assert_eq!(send(Principal::Public, 10, 1), 0);
        assert_eq!(send(Principal::Host, 1, 2), 8);
        assert_eq!(send(Principal::Host, 1, 10), 0);
    }

    #[test]
    fn delayed_frame_spends_credit_on_arrival_after_midnight() {
        let config = TrafficConfig {
            mode: TrafficMode::Enforce,
            member_bytes_per_sec: 10,
            global_bytes_per_sec: 10,
            requests_per_sec: 100,
            burst_seconds: 1,
            daily_bytes: 10,
        };
        let traffic = Traffic::new(config);
        let mut ledger = traffic.ledger.lock().unwrap();
        let start = Instant::now();
        let (id, _, admitted) =
            ledger.charge(config, Principal::Public, Query::TASK, None, start, 86399);
        assert!(admitted);
        let midnight = start + Duration::from_secs(1);
        ledger.record_frame(&id, Query::TASK, 10, admitted, midnight, 86400);
        assert_eq!(ledger.day, 1);
        assert_eq!(ledger.used, 10);
        let (_, wait, allowed) =
            ledger.charge(config, id.clone(), Query::TASK, Some(1), midnight, 86400);
        assert!(!allowed);
        assert_eq!(wait, 86400);
        assert_eq!(ledger.members[&id].bytes.tokens, 0.0);
        assert_eq!(ledger.global.tokens, 0.0);
    }

    #[test]
    fn large_response_debt_is_repaid_and_refill_is_capped() {
        let mut bucket = Bucket::new(Instant::now(), 10, 2);
        let start = Instant::now();
        assert_eq!(bucket.wait(start, 50), 0.0);
        bucket.tokens -= 50.0;
        assert_eq!(bucket.wait(start + Duration::from_secs(1), 10), 3.0);
        assert_eq!(bucket.wait(start + Duration::from_secs(100), 50), 0.0);
        assert_eq!(bucket.tokens, 20.0);
    }

    #[tokio::test]
    async fn streamed_fallback_counts_frames_and_preserves_the_body() {
        let traffic = Arc::new(Traffic::new(TrafficConfig {
            mode: TrafficMode::Enforce,
            daily_bytes: 7,
            ..Default::default()
        }));
        let query = Query::mcp("tools/call", Some("get_task_summary"), None).unwrap();
        assert_eq!(
            Query::mcp("tools/call", Some("inspect_task"), Some("overview"))
                .unwrap()
                .name,
            "mcp_get_task_overview"
        );
        assert_eq!(
            Query::mcp("tools/call", Some("list_work"), Some("dispatch_queue"))
                .unwrap()
                .name,
            "mcp_get_dispatch_queue"
        );
        assert!(Query::mcp("tools/call", Some("list_work"), Some("open_nodes")).is_none());
        let stream = || Response::new(Body::from_stream(Body::from("payload").into_data_stream()));
        let response = traffic.apply(&Method::POST, &AuthContext::default(), query, stream());
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "payload"
        );
        let next = traffic.apply(&Method::POST, &AuthContext::default(), query, stream());
        assert_eq!(next.status(), StatusCode::TOO_MANY_REQUESTS);
        let mut unchanged = Response::new(Body::from_stream(Body::empty().into_data_stream()));
        *unchanged.status_mut() = StatusCode::NOT_MODIFIED;
        let response = traffic.apply(
            &Method::GET,
            &AuthContext::default(),
            Query::TASKS,
            unchanged,
        );
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        let mut metrics = String::new();
        traffic.append_metrics(&mut metrics);
        assert!(metrics.lines().any(
            |line| line.starts_with("proofmesh_query_body_bytes_total") && line.ends_with(" 7")
        ));
    }

    #[test]
    fn concurrent_reads_cannot_overspend_a_shared_budget() {
        let traffic = Arc::new(Traffic::new(TrafficConfig {
            mode: TrafficMode::Enforce,
            daily_bytes: 8,
            ..Default::default()
        }));
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let traffic = Arc::clone(&traffic);
                std::thread::spawn(move || {
                    let response = traffic.apply(
                        &Method::GET,
                        &AuthContext::default(),
                        Query::TASKS,
                        Response::new(Body::from("ab")),
                    );
                    response.status()
                })
            })
            .collect();
        let passed = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|status| *status == StatusCode::OK)
            .count();
        assert_eq!(passed, 4);
    }
}
