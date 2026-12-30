//! Query-only egress policy. Charge the serialized Host body, before Caddy.
//! A single critical section commits both member and shared buckets or neither.

mod ledger;
mod metrics;

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::http::{header, Extensions, HeaderMap, Method, StatusCode};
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
    pub const TREE_PAGE: Self = Self::new("task_tree_page", 2);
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
            ("inspect_task", Some("overview")) => Self::new("mcp_get_task_overview", 8),
            ("list_work", Some("dispatch_queue")) => Self::new("mcp_get_dispatch_queue", 2),
            ("list_work", Some("tasks")) => Self::new("mcp_list_tasks", 2),
            ("inspect_task", Some("summary")) => Self::new("mcp_get_task_summary", 1),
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
}

const MAX_PUBLIC_IPS: usize = 4096;
const MAX_MEMBERS: usize = 4096;
const PUBLIC_IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
pub(crate) enum Principal {
    PublicIp(IpAddr),
    PublicOverflow,
    Loopback,
    Host,
    Member(String),
    Overflow,
}

impl From<&AuthContext> for Principal {
    fn from(auth: &AuthContext) -> Self {
        match &auth.member_id {
            Some(id) => Self::Member(id.clone()),
            None if auth.authenticated() => Self::Host,
            None => Self::PublicOverflow,
        }
    }
}

impl Principal {
    /// Routes accepting anonymous reads resolve the principal once for both
    /// preflight and charging. A forwarded loopback IP is still public.
    pub(crate) fn for_request(
        auth: &AuthContext,
        extensions: &Extensions,
        headers: &HeaderMap,
        trust_proxy_hops: usize,
    ) -> Self {
        if auth.authenticated() || auth.member_id.is_some() {
            return Self::from(auth);
        }
        if crate::extract::direct_loopback(extensions, headers) {
            return Self::Loopback;
        }
        crate::extract::client_ip(extensions, headers, trust_proxy_hops)
            .map(Self::PublicIp)
            .unwrap_or(Self::PublicOverflow)
    }

    fn labels(&self) -> (&'static str, String) {
        match self {
            Self::PublicIp(_) | Self::PublicOverflow | Self::Loopback => ("public", String::new()),
            Self::Host => ("host", String::new()),
            Self::Overflow => ("overflow", String::new()),
            Self::Member(id) => ("member", id.clone()),
        }
    }
}

type RouteTotals = BTreeMap<&'static str, Totals>;

struct Ledger {
    config: TrafficConfig,
    members: BTreeMap<Principal, Member>,
    public_count: usize,
    member_count: usize,
    last_sweep: Instant,
    // Aggregate on write so eviction never resets a Prometheus counter.
    totals: BTreeMap<(&'static str, String), RouteTotals>,
    global: Bucket,
    day: u64,
    used: u64,
}

pub(crate) struct Traffic {
    mode: TrafficMode,
    ledger: Mutex<Ledger>,
}

impl Traffic {
    pub fn new(config: TrafficConfig) -> Self {
        Self {
            mode: config.mode,
            ledger: Mutex::new(Ledger {
                config,
                public_count: 0,
                member_count: 0,
                last_sweep: Instant::now(),
                totals: BTreeMap::new(),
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
        principal: impl Into<Principal>,
        query: Query,
        response: Response,
    ) -> Response {
        if self.mode == TrafficMode::Off
            || !(response.status() == StatusCode::OK
                || response.status() == StatusCode::NOT_MODIFIED)
        {
            return response;
        }
        // Axum strips HEAD bodies after the handler returns. A forwarded
        // 304 can have an unknown size hint but never carries a body.
        let size = if method == Method::HEAD || response.status() == StatusCode::NOT_MODIFIED {
            Some(0)
        } else {
            response.body().size_hint().exact()
        };
        let (principal, wait, admitted) = self.ledger.lock().unwrap().charge(
            principal.into(),
            query,
            size,
            Instant::now(),
            crate::now_seconds() as u64,
        );
        if !admitted && self.mode == TrafficMode::Enforce {
            return rate_limit_response(wait);
        }

        // Never buffer or truncate an unknown-length stream. Account data
        // frames as they pass.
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
    pub fn preflight(
        &self,
        method: &Method,
        principal: impl Into<Principal>,
        query: Query,
    ) -> Option<Response> {
        if self.mode != TrafficMode::Enforce || method == Method::HEAD {
            return None;
        }
        let wait = self.ledger.lock().unwrap().preflight(
            principal.into(),
            query,
            Instant::now(),
            crate::now_seconds() as u64,
        );
        (wait > 0).then(|| rate_limit_response(wait))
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

#[cfg(test)]
mod preflight_tests;
#[cfg(test)]
mod router_tests;
#[cfg(test)]
mod tests;
