//! HTTP/MCP router layer (`pm-router`) for the ProofMesh Rust Host.
//!
//! Strictly forbidden from depending on `pm-data`, `sqlx`, or `reqwest`; every
//! request flows through `pm_service` (directly or via the [`ReadService`]
//! boundary) and un-taken-over routes are forwarded by the injected
//! [`FallbackHandler`].
//!
//! Phase 1 serves six read routes and forwards the rest to the existing Python
//! Host, so a takeover can be rolled out and rolled back per route by
//! configuration alone.

mod error;
mod extract;
mod fallback;
mod middleware;
mod routes;
mod service;
mod traffic;
pub use traffic::{TrafficConfig, TrafficMode};

pub use error::ApiError;
pub use extract::{
    bearer_token, cookie_value, credentials, etag_matches, if_none_match, now_seconds, parse_pairs,
    query_value, query_value_first, session_cookie, weak_etag,
};
pub use fallback::{proxy, FallbackHandler};
pub use middleware::RouterTelemetry;
pub use pm_service::oauth::OAuthManager;
pub use routes::endpoint_directory;
pub use service::{
    AccountControlService, DeviceFlowControlService, McpAuthOutcome, McpControlService,
    MetricsService, PlannerControlService, ReadService, SettingsControlService,
    UnwiredAccountControlService, UnwiredDeviceFlowService, VerifierControlService,
};

use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use axum::middleware::from_fn_with_state;
use axum::routing::any;
use axum::Router;

/// Deadline applied to every request unless the host overrides it.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default presence window used by the live dashboard.
///
/// Mirrors Python `service.get_cluster_live(online_window_seconds=300)`; the
/// `90s` figure is the worker-stale threshold and must not drive presence.
pub const DEFAULT_ONLINE_WINDOW_SECONDS: f64 = 300.0;

/// Runtime flags the Python Host derives from its own configuration.
///
/// The Rust Host cannot infer these before the service layer exposes them, so
/// they are configured explicitly instead of being hard-coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeFlags {
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    /// None means that GitHub sessions are not supported by this Host.
    pub open_registration: Option<bool>,
}

/// Route groups the Rust Host can take over from the Python Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteGroup {
    Health,
    Runtime,
    ClusterLive,
    ModelsTiers,
    SiteNotices,
    Tasks,
    /// Phase 4 opt-in: `POST /api/invites/redeem`.
    Invites,
    /// Phase 4 opt-in: `/api/me/agents` and sub-routes.
    ProverAgents,
    /// Phase 4 opt-in: `/api/admin/{invites,tokens,notices,maintenance,settings}`.
    AdminControl,
    /// Phase 4 opt-in (#416 E): GitHub device flow — `/auth/github/device/*`.
    GitHubDevice,
    /// Result patrol slice (#642): `/api/patrol/*` queue, digest and the
    /// planner-gated review/run writes.
    Patrol,
    /// Goldbach sync-health slice (#726): `GET /api/goldbach/sync-health`,
    /// the read-only discovery snapshot written by the background loop.
    SyncHealth,
    /// Goldbach reflux congestion slice (#726):
    /// `GET /api/goldbach/reflux-congestion`, the read-only takeover list
    /// written by the background congestion loop.
    RefluxCongestion,
    /// Goldbach task-breaker slice (#726):
    /// `GET /api/goldbach/task-breaker`, the read-only breaker snapshot and
    /// paused-population view.
    TaskBreaker,
    Metrics,
    Verifiers,
    Mcp,
    Planner,
}

impl RouteGroup {
    /// Phase 1 read-only route groups enabled by default when `PROOFMESH_RUST_ROUTES`
    /// is unset. Phase 2-4 write routes stay opt-in for staged cutover.
    pub const PHASE_ONE: [Self; 6] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
    ];

    /// Every route group wired in this build (Phase 1 reads, Phase 2 `/metrics` &
    /// verifiers, Phase 3 `/mcp` & verification jobs, Phase 4 Planner writes,
    /// the #642 patrol slice, and the #726 sync-health slice).
    pub const ALL: [Self; 18] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
        Self::Metrics,
        Self::Verifiers,
        Self::Mcp,
        Self::Planner,
        Self::Invites,
        Self::ProverAgents,
        Self::AdminControl,
        Self::GitHubDevice,
        Self::Patrol,
        Self::SyncHealth,
        Self::RefluxCongestion,
        Self::TaskBreaker,
    ];

    pub const PHASE_FOUR: [Self; 3] = [Self::Invites, Self::ProverAgents, Self::AdminControl];

    /// Primary path owned by this route group.
    pub fn path(self) -> &'static str {
        match self {
            Self::Health => "/api/health",
            Self::Runtime => "/api/runtime",
            Self::ClusterLive => "/api/cluster/live",
            Self::ModelsTiers => "/api/models/tiers",
            Self::SiteNotices => "/api/site-notices",
            Self::Tasks => "/api/tasks",
            Self::Invites => "/api/invites/redeem",
            Self::ProverAgents => "/api/me/agents",
            Self::AdminControl => "/api/admin/invites",
            Self::GitHubDevice => "/auth/github/device/start",
            Self::Patrol => "/api/patrol/candidates",
            Self::SyncHealth => "/api/goldbach/sync-health",
            Self::RefluxCongestion => "/api/goldbach/reflux-congestion",
            Self::TaskBreaker => "/api/goldbach/task-breaker",
            Self::Metrics => "/metrics",
            Self::Verifiers => "/api/verifiers/heartbeat",
            Self::Mcp => "/mcp",
            Self::Planner => "/api/tasks",
        }
    }

    /// Configuration token for this route group, matching
    /// `PROOFMESH_RUST_ROUTES`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Runtime => "runtime",
            Self::ClusterLive => "live",
            Self::ModelsTiers => "tiers",
            Self::SiteNotices => "notices",
            Self::Tasks => "tasks",
            Self::Invites => "invites",
            Self::ProverAgents => "agents",
            Self::AdminControl => "admin-control",
            Self::GitHubDevice => "github-device",
            Self::Patrol => "patrol",
            Self::SyncHealth => "sync-health",
            Self::RefluxCongestion => "reflux-congestion",
            Self::TaskBreaker => "task-breaker",
            Self::Metrics => "metrics",
            Self::Verifiers => "verifiers",
            Self::Mcp => "mcp",
            Self::Planner => "planner",
        }
    }

    /// Parses a configuration token.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "health" => Ok(Self::Health),
            "runtime" => Ok(Self::Runtime),
            "live" => Ok(Self::ClusterLive),
            "tiers" | "models-tiers" => Ok(Self::ModelsTiers),
            "notices" | "site-notices" => Ok(Self::SiteNotices),
            "tasks" => Ok(Self::Tasks),
            "invites" => Ok(Self::Invites),
            "agents" | "me-agents" => Ok(Self::ProverAgents),
            "admin-control" | "admin" => Ok(Self::AdminControl),
            "github-device" | "auth-device" | "device" => Ok(Self::GitHubDevice),
            "patrol" => Ok(Self::Patrol),
            "sync-health" | "goldbach-sync" => Ok(Self::SyncHealth),
            "reflux-congestion" | "goldbach-reflux" => Ok(Self::RefluxCongestion),
            "task-breaker" | "goldbach-breaker" => Ok(Self::TaskBreaker),
            "metrics" => Ok(Self::Metrics),
            "verifiers" => Ok(Self::Verifiers),
            "mcp" => Ok(Self::Mcp),
            "planner" => Ok(Self::Planner),
            other => Err(format!("unknown route group {other:?}")),
        }
    }
}

impl std::str::FromStr for RouteGroup {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl std::fmt::Display for RouteGroup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Route groups that have a real handler in this build.
///
/// Single source of truth shared by `build_router` and the `pm-host`
/// configuration check, so a group cannot be "declared but unwired".
pub const WIRED_GROUPS: [RouteGroup; 18] = RouteGroup::ALL;

/// Shared router state holding the service boundaries and proxy configuration.
#[derive(Clone)]
pub struct AppState {
    service: Arc<dyn ReadService>,
    account_service: Arc<dyn AccountControlService>,
    device_flow: Arc<dyn DeviceFlowControlService>,
    trust_proxy_hops: usize,
    invite_attempts: Arc<std::sync::Mutex<routes::account::InviteAttempts>>,
    metrics: Option<Arc<dyn MetricsService>>,
    verifier: Option<Arc<dyn VerifierControlService>>,
    mcp: Option<Arc<dyn McpControlService>>,
    planner: Option<Arc<dyn PlannerControlService>>,
    settings: Option<Arc<dyn SettingsControlService>>,
    traffic: Arc<traffic::Traffic>,
    telemetry: Arc<RouterTelemetry>,
    fallback: Option<Arc<dyn FallbackHandler>>,
    routes: BTreeSet<RouteGroup>,
    timeout: Duration,
    fallback_timeout: Option<Duration>,
    flags: RuntimeFlags,
    host_started_at: Option<f64>,
    online_window_seconds: f64,
    web: Option<Arc<dyn pm_service::account::web::WebFlow>>,
    oauth: Arc<OAuthManager>,
    /// Single-flight flag for `POST /api/patrol/run`, scoped to this state
    /// (#687 review: never a process-global static).
    patrol_run_in_flight: Arc<AtomicBool>,
}

impl AppState {
    pub fn with_github_web(
        mut self,
        web: Option<Arc<dyn pm_service::account::web::WebFlow>>,
    ) -> Self {
        self.web = web;
        self
    }

    pub fn with_traffic(mut self, config: TrafficConfig) -> Self {
        self.traffic = Arc::new(traffic::Traffic::new(config));
        self
    }

    pub fn new(service: Arc<dyn ReadService>) -> Self {
        Self {
            service,
            account_service: Arc::new(UnwiredAccountControlService),
            device_flow: Arc::new(UnwiredDeviceFlowService),
            invite_attempts: Default::default(),
            trust_proxy_hops: 0,
            metrics: None,
            verifier: None,
            mcp: None,
            planner: None,
            settings: None,
            traffic: Arc::new(traffic::Traffic::new(TrafficConfig::default())),
            telemetry: Arc::new(RouterTelemetry::new()),
            fallback: None,
            routes: RouteGroup::PHASE_ONE.into_iter().collect(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            fallback_timeout: None,
            flags: RuntimeFlags::default(),
            host_started_at: None,
            online_window_seconds: DEFAULT_ONLINE_WINDOW_SECONDS,
            web: None,
            oauth: Arc::new(OAuthManager::new()),
            patrol_run_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Attaches the Phase 4 account/admin service boundary.
    pub fn with_account_service(mut self, account_service: Arc<dyn AccountControlService>) -> Self {
        self.account_service = account_service;
        self
    }

    /// Attaches the Phase 4 GitHub device-flow boundary (`/auth/github/device/*`).
    pub fn with_device_flow_service(
        mut self,
        device_flow: Arc<dyn DeviceFlowControlService>,
    ) -> Self {
        self.device_flow = device_flow;
        self
    }

    /// Trusts the specified number of forwarding hops from a loopback peer.
    pub fn with_trust_proxy_hops(mut self, hops: usize) -> Self {
        self.trust_proxy_hops = hops;
        self
    }

    /// Wires the Prometheus `/metrics` exposition service.
    pub fn with_metrics_service(mut self, metrics: Option<Arc<dyn MetricsService>>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Wires the Phase 2 Verifier control-plane service.
    pub fn with_verifier_service(
        mut self,
        verifier: Option<Arc<dyn VerifierControlService>>,
    ) -> Self {
        self.verifier = verifier;
        self
    }

    /// Wires the Phase 3 MCP JSON-RPC 2.0 and verification-job service.
    pub fn with_mcp_service(mut self, mcp: Option<Arc<dyn McpControlService>>) -> Self {
        self.mcp = mcp;
        self
    }
    pub fn with_oauth(mut self, oauth: Arc<OAuthManager>) -> Self {
        self.oauth = oauth;
        self
    }

    /// Wires the Phase 4 Planner write control-plane service.
    pub fn with_planner_service(mut self, planner: Option<Arc<dyn PlannerControlService>>) -> Self {
        self.planner = planner;
        self
    }

    /// Wires the Phase 4 admin runtime-settings service (`/api/admin/settings`).
    pub fn with_settings_service(
        mut self,
        settings: Option<Arc<dyn SettingsControlService>>,
    ) -> Self {
        self.settings = settings;
        self
    }

    /// Shares a router telemetry collector with the host runtime for `/metrics`.
    pub fn with_telemetry(mut self, telemetry: Arc<RouterTelemetry>) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Routes un-taken-over requests to the upstream Python Host.
    pub fn with_fallback(mut self, fallback: Option<Arc<dyn FallbackHandler>>) -> Self {
        self.fallback = fallback;
        self
    }

    /// Limits the route groups the Rust Host serves itself.
    pub fn with_routes(mut self, routes: BTreeSet<RouteGroup>) -> Self {
        self.routes = routes;
        self
    }

    /// Overrides the per-request deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the deadline applied to requests forwarded to the Python Host.
    ///
    /// `None` leaves the fallback path without a router deadline so long `/mcp`
    /// calls are not cut off mid-flight; the upstream client keeps its own
    /// connect timeout.
    pub fn with_fallback_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.fallback_timeout = timeout;
        self
    }

    /// Supplies the flags the Python Host derives from its configuration.
    pub fn with_runtime_flags(mut self, flags: RuntimeFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Start timestamp reported by the live dashboard.
    pub fn with_host_started_at(mut self, started: Option<f64>) -> Self {
        self.host_started_at = started;
        self
    }

    /// Presence window used when building the live snapshot.
    pub fn with_online_window_seconds(mut self, seconds: f64) -> Self {
        self.online_window_seconds = seconds;
        self
    }

    pub fn service(&self) -> &dyn ReadService {
        self.service.as_ref()
    }

    pub fn account_service(&self) -> &dyn AccountControlService {
        self.account_service.as_ref()
    }

    pub fn device_flow(&self) -> &dyn DeviceFlowControlService {
        self.device_flow.as_ref()
    }

    pub fn metrics(&self) -> Option<&dyn MetricsService> {
        self.metrics.as_deref()
    }

    pub fn verifier(&self) -> Option<&dyn VerifierControlService> {
        self.verifier.as_deref()
    }

    pub fn mcp(&self) -> Option<&dyn McpControlService> {
        self.mcp.as_deref()
    }
    pub fn oauth(&self) -> &OAuthManager {
        self.oauth.as_ref()
    }

    pub fn planner(&self) -> Option<&dyn PlannerControlService> {
        self.planner.as_deref()
    }

    pub fn settings(&self) -> Option<&dyn SettingsControlService> {
        self.settings.as_deref()
    }

    pub fn telemetry(&self) -> &RouterTelemetry {
        self.telemetry.as_ref()
    }

    pub fn fallback(&self) -> Option<&dyn FallbackHandler> {
        self.fallback.as_deref()
    }

    pub fn routes(&self) -> &BTreeSet<RouteGroup> {
        &self.routes
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn fallback_timeout(&self) -> Option<Duration> {
        self.fallback_timeout
    }

    /// True when this request is answered by a Rust handler instead of the
    /// Python upstream proxy.
    ///
    /// Mirrors the routing in [`build_router`]: only registered methods/paths
    /// reach a native Rust handler; every other method or route falls back.
    pub fn serves_natively(&self, method: &axum::http::Method, path: &str) -> bool {
        let is_read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
        if (is_read
            && matches!(
                path,
                "/auth/github/start"
                    | "/auth/github/callback"
                    | "/auth/github/session"
                    | "/auth/github/account"
            ))
            || (method == axum::http::Method::POST
                && matches!(path, "/auth/github/logout" | "/auth/github/account"))
        {
            return true;
        }
        if is_read {
            if self.routes.iter().any(|group| {
                !matches!(
                    group,
                    RouteGroup::Verifiers
                        | RouteGroup::Mcp
                        | RouteGroup::Planner
                        | RouteGroup::Invites
                        | RouteGroup::ProverAgents
                        | RouteGroup::AdminControl
                ) && group.path() == path
            }) {
                return true;
            }
            if self.routes.contains(&RouteGroup::SiteNotices) && path == "/api/notices" {
                return true;
            }
            if self.routes.contains(&RouteGroup::ClusterLive) && path == "/api/leaderboard" {
                return true;
            }
            if self.routes.contains(&RouteGroup::ClusterLive) && path == "/api/dispatch/queue" {
                return true;
            }
            if self.routes.contains(&RouteGroup::Patrol)
                && matches!(path, "/api/patrol/candidates" | "/api/patrol/digest")
            {
                return true;
            }
            if self.routes.contains(&RouteGroup::SyncHealth) && path == "/api/goldbach/sync-health"
            {
                return true;
            }
            if self.routes.contains(&RouteGroup::RefluxCongestion)
                && path == "/api/goldbach/reflux-congestion"
            {
                return true;
            }
            if self.routes.contains(&RouteGroup::TaskBreaker)
                && path == "/api/goldbach/task-breaker"
            {
                return true;
            }
            if self.routes.contains(&RouteGroup::Tasks) {
                if is_single_segment_suffix(path, "/api/tasks/") {
                    return true;
                }
                // Task note feed (#416 E): one action segment under the id.
                if let Some(rest) = path.strip_prefix("/api/tasks/") {
                    if let Some((id, "notes")) = rest.split_once('/') {
                        if !id.is_empty() && !id.contains('/') {
                            return true;
                        }
                    }
                }
            }
        }
        if self.routes.contains(&RouteGroup::Verifiers) && is_verifier_native_route(method, path) {
            return true;
        }
        if self.routes.contains(&RouteGroup::Mcp) && is_mcp_native_route(method, path) {
            return true;
        }
        if self.routes.contains(&RouteGroup::Planner) && is_planner_native_route(method, path) {
            return true;
        }
        if self.routes.contains(&RouteGroup::Patrol)
            && *method == axum::http::Method::POST
            && matches!(path, "/api/patrol/candidates/review" | "/api/patrol/run")
        {
            return true;
        }
        if self.flags.open_registration.is_some()
            && matches!(*method, axum::http::Method::GET | axum::http::Method::POST)
            && path == "/api/github/join"
        {
            return true;
        }
        if self.routes.contains(&RouteGroup::Invites)
            && method == axum::http::Method::POST
            && path == "/api/invites/redeem"
        {
            return true;
        }
        if self.routes.contains(&RouteGroup::GitHubDevice)
            && method == axum::http::Method::POST
            && matches!(
                path,
                "/auth/github/device/start"
                    | "/auth/github/device/poll"
                    | "/auth/github/device/activate"
            )
        {
            return true;
        }
        if self.routes.contains(&RouteGroup::ProverAgents) {
            if path == "/api/me/agents"
                && (method == axum::http::Method::GET || method == axum::http::Method::POST)
            {
                return true;
            }
            if method == axum::http::Method::POST
                && matches!(
                    path,
                    "/api/me/agents/attach"
                        | "/api/me/agents/revoke"
                        | "/api/me/agents/heartbeat"
                        | "/api/me/agents/disconnect"
                )
            {
                return true;
            }
        }
        if self.routes.contains(&RouteGroup::AdminControl) {
            if path == "/api/admin/invites"
                && (method == axum::http::Method::GET || method == axum::http::Method::POST)
            {
                return true;
            }
            if path == "/api/admin/settings"
                && (method == axum::http::Method::GET || method == axum::http::Method::POST)
            {
                return true;
            }
            if path == "/api/admin/tokens" && method == axum::http::Method::GET {
                return true;
            }
            if method == axum::http::Method::POST
                && (matches!(
                    path,
                    "/api/admin/github"
                        | "/api/admin/github/promote-verifier"
                        | "/api/admin/notices"
                        | "/api/admin/notices/revoke"
                        | "/api/admin/maintenance"
                ) || is_single_segment_suffix(
                    path.strip_suffix("/revoke").unwrap_or(""),
                    "/api/admin/invites/",
                ) || is_single_segment_suffix(
                    path.strip_suffix("/revoke")
                        .or_else(|| path.strip_suffix("/trust"))
                        .unwrap_or(""),
                    "/api/admin/tokens/",
                ))
            {
                return true;
            }
        }
        false
    }

    pub fn runtime_flags(&self) -> &RuntimeFlags {
        &self.flags
    }

    pub fn host_started_at(&self) -> Option<f64> {
        self.host_started_at
    }

    pub fn online_window_seconds(&self) -> f64 {
        self.online_window_seconds
    }
}

/// Registered read routes must forward non-`GET` requests to the Python Host:
/// `/api/tasks` has a `POST` counterpart, and Axum answers `405` for
/// unregistered methods without entering the router fallback.
macro_rules! read_route {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::GET
                    || request.method() == axum::http::Method::HEAD
                {
                    $handler(state, request).await
                } else {
                    crate::fallback::proxy(state, request).await
                }
            },
        )
    };
}

fn is_single_segment_suffix(path: &str, prefix: &str) -> bool {
    let Some(seg) = path.strip_prefix(prefix) else {
        return false;
    };
    !seg.is_empty() && !seg.contains('/')
}

fn is_single_segment_action(path: &str, prefix: &str) -> bool {
    let Some(rest) = path.strip_prefix(prefix) else {
        return false;
    };
    let Some((id, action)) = rest.split_once('/') else {
        return false;
    };
    !id.is_empty() && !id.contains('/') && matches!(action, "heartbeat" | "complete")
}

fn is_mcp_native_route(method: &axum::http::Method, path: &str) -> bool {
    let is_read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
    if path == "/mcp" {
        return is_read || method == axum::http::Method::POST;
    }
    if is_read
        && matches!(
            path,
            "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-protected-resource/mcp"
                | "/.well-known/oauth-authorization-server"
        )
    {
        return true;
    }
    if method == axum::http::Method::POST
        && matches!(
            path,
            "/oauth/register" | "/oauth/authorize" | "/oauth/token" | "/oauth/revoke"
        )
    {
        return true;
    }
    if is_read && path == "/oauth/authorize" {
        return true;
    }
    if method == axum::http::Method::POST && path == "/api/verification-jobs" {
        return true;
    }
    if is_read && path == "/api/toolkit/search" {
        return true;
    }
    if is_read && path == "/api/me/oauth-tokens" {
        return true;
    }
    if method == axum::http::Method::DELETE
        && is_single_segment_suffix(path, "/api/me/oauth-tokens/")
    {
        return true;
    }
    is_read && is_single_segment_suffix(path, "/api/verification-jobs/")
}

fn is_planner_native_route(method: &axum::http::Method, path: &str) -> bool {
    if path == "/api/admin/goldbach/catalogue" {
        return matches!(*method, axum::http::Method::GET | axum::http::Method::POST);
    }
    // Submission-gateway read surface (#416 A): the literal catalogue route
    // above wins over the gap parameter, so `catalogue` stays excluded here.
    if matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD) {
        if path == "/api/admin/goldbach" {
            return true;
        }
        if let Some(rest) = path.strip_prefix("/api/admin/goldbach/") {
            if rest != "catalogue" && !rest.contains('/') && pm_domain::is_goldbach_gap_id(rest) {
                return true;
            }
        }
        // Gateway evidence reads (#416 A second cut): credits aggregation and
        // the certificate queue view under the task routes.
        if let Some(rest) = path.strip_prefix("/api/tasks/") {
            if let Some((task_id, action)) = rest.split_once('/') {
                if !task_id.is_empty()
                    && !task_id.contains('/')
                    && matches!(action, "credits" | "certificate")
                {
                    return true;
                }
            }
        }
    }
    if method != axum::http::Method::POST {
        return false;
    }
    // Gateway report intake (#416 A second cut): admin or Host token only.
    if path == "/api/admin/goldbach/report" {
        return true;
    }
    if path == "/api/tasks" || is_single_segment_suffix(path, "/api/admin/goldbach/catalogue/") {
        return true;
    }
    let Some(rest) = path.strip_prefix("/api/tasks/") else {
        return false;
    };
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        [task_id, "policy"] => !task_id.is_empty(),
        [task_id, "nodes", node_id, action] => {
            !task_id.is_empty()
                && !node_id.is_empty()
                && matches!(*action, "guidance" | "routing" | "release")
        }
        _ => false,
    }
}

fn is_verifier_native_route(method: &axum::http::Method, path: &str) -> bool {
    if (method == axum::http::Method::GET || method == axum::http::Method::HEAD)
        && path == "/api/admin/verifiers/health-events"
    {
        return true;
    }
    if method != axum::http::Method::POST {
        return false;
    }
    matches!(
        path,
        "/api/verifiers/heartbeat"
            | "/api/verifiers/jobs/claim"
            | "/api/verifiers/builds/claim"
            | "/api/verifiers/certificates/claim"
            | "/api/admin/verifiers/cooldown"
    ) || is_single_segment_action(path, "/api/verifiers/jobs/")
        || is_single_segment_action(path, "/api/verifiers/builds/")
        || is_single_segment_action(path, "/api/verifiers/certificates/")
}

/// Registered write routes forward non-`POST` requests to the Python Host rather
/// than answering `405` before entering the fallback handler.
macro_rules! post_route {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, request).await
                } else {
                    crate::fallback::proxy(state, request).await
                }
            },
        )
    };
}

macro_rules! post_route_with_path {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<String>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, path, request).await
                } else {
                    crate::fallback::proxy(state, request).await
                }
            },
        )
    };
}

macro_rules! read_route_with_path {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<String>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::GET
                    || request.method() == axum::http::Method::HEAD
                {
                    $handler(state, path, request).await
                } else {
                    crate::fallback::proxy(state, request).await
                }
            },
        )
    };
}

macro_rules! post_route_with_pair {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<(String, String)>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, path, request).await
                } else {
                    crate::fallback::proxy(state, request).await
                }
            },
        )
    };
}

mod registration;
pub use registration::build_router;

#[cfg(test)]
mod tests;
