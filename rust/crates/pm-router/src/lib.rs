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
    /// #725 B-batch E1 (#826, #833): server-side closeout delivery ledger
    /// (`/api/research/closeout/*`).
    ResearchCloseout,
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
    pub const ALL: [Self; 19] = [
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
        Self::ResearchCloseout,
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
            Self::ResearchCloseout => "/api/research/closeout/deliveries",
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
            Self::ResearchCloseout => "research-closeout",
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
            "research-closeout" | "closeout" => Ok(Self::ResearchCloseout),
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
pub const WIRED_GROUPS: [RouteGroup; 19] = RouteGroup::ALL;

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
    research_projects: Arc<pm_service::research_projects::ResearchProjectCatalog>,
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
            research_projects: Arc::new(
                pm_service::research_projects::ResearchProjectCatalog::default_725(),
            ),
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

    /// Wires the versioned read-only research project catalogue (#725 1B).
    pub fn with_research_projects(
        mut self,
        catalog: Arc<pm_service::research_projects::ResearchProjectCatalog>,
    ) -> Self {
        self.research_projects = catalog;
        self
    }

    pub(crate) fn research_projects(
        &self,
    ) -> &pm_service::research_projects::ResearchProjectCatalog {
        &self.research_projects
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
            if self.routes.contains(&RouteGroup::ResearchCloseout)
                && matches!(
                    path,
                    "/api/research/closeout/delivery-blocker"
                        | "/api/research/closeout/reviews/queue"
                        | "/api/research/closeout/receipts"
                        | "/api/research/closeout/aux"
                        | "/api/research/closeout/subscriptions"
                        | "/api/research/closeout/inbox"
                        | "/api/research/closeout/reactivations"
                        | "/api/research/closeout/summary"
                )
            {
                return true;
            }
            if self.routes.contains(&RouteGroup::Tasks) {
                if path == "/api/research/projects" {
                    return true;
                }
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
        if self.routes.contains(&RouteGroup::ResearchCloseout)
            && *method == axum::http::Method::POST
            && matches!(
                path,
                "/api/research/closeout/deliveries"
                    | "/api/research/closeout/deliveries/decision"
                    | "/api/research/closeout/delivery-blocker"
                    | "/api/research/closeout/reviews/assign"
                    | "/api/research/closeout/reviews/release"
                    | "/api/research/closeout/receipts"
                    | "/api/research/closeout/receipts/reverse"
                    | "/api/research/closeout/aux"
                    | "/api/research/closeout/aux/claim"
                    | "/api/research/closeout/aux/renew"
                    | "/api/research/closeout/aux/handoff"
                    | "/api/research/closeout/aux/submit"
                    | "/api/research/closeout/aux/cancel"
                    | "/api/research/closeout/aux/accept"
                    | "/api/research/closeout/subscriptions"
                    | "/api/research/closeout/subscriptions/unsubscribe"
                    | "/api/research/closeout/inbox/ingest"
                    | "/api/research/closeout/inbox/ack"
                    | "/api/research/closeout/inbox/escalate"
                    | "/api/research/closeout/reactivations"
            )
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

/// Builds the router for the configured route set.
pub fn build_router(state: AppState) -> Router {
    let routes = state.routes().clone();
    let mut app = Router::new()
        .route(
            "/auth/github/start",
            axum::routing::get(routes::github::start),
        )
        .route(
            "/auth/github/callback",
            axum::routing::get(routes::github::callback),
        )
        .route(
            "/auth/github/session",
            axum::routing::get(routes::github::session),
        )
        .route(
            "/auth/github/logout",
            axum::routing::post(routes::github::logout),
        );
    app = app.route(
        "/auth/github/account",
        axum::routing::get(routes::github::session).post(routes::auth::account),
    );
    if state.flags.open_registration.is_some() {
        app = app.route(
            "/api/github/join",
            axum::routing::get(routes::account::join_policy).post(routes::account::join_github),
        );
    }
    if routes.contains(&RouteGroup::Health) {
        app = app.route(
            RouteGroup::Health.path(),
            read_route!(routes::health::handler),
        );
    }
    if routes.contains(&RouteGroup::Runtime) {
        app = app.route(
            RouteGroup::Runtime.path(),
            read_route!(routes::runtime::handler),
        );
    }
    if routes.contains(&RouteGroup::ClusterLive) {
        app = app
            .route(
                RouteGroup::ClusterLive.path(),
                read_route!(routes::live::cluster_live),
            )
            .route("/api/leaderboard", read_route!(routes::live::leaderboard))
            .route("/api/dispatch/queue", read_route!(routes::dispatch::queue));
    }
    if routes.contains(&RouteGroup::Patrol) {
        app = app
            .route(
                "/api/patrol/candidates",
                read_route!(routes::patrol::candidates),
            )
            .route("/api/patrol/digest", read_route!(routes::patrol::digest))
            .route(
                "/api/patrol/candidates/review",
                post_route!(routes::patrol::review),
            )
            .route("/api/patrol/run", post_route!(routes::patrol::run));
    }
    if routes.contains(&RouteGroup::ResearchCloseout) {
        use routes::research_closeout_ext as ext;
        app = app
            .route(
                "/api/research/closeout/deliveries",
                axum::routing::get(routes::research_closeout::list_deliveries)
                    .post(routes::research_closeout::record_delivery),
            )
            .route(
                "/api/research/closeout/deliveries/decision",
                axum::routing::post(routes::research_closeout::decide_delivery),
            )
            .route(
                "/api/research/closeout/delivery-blocker",
                axum::routing::get(routes::research_closeout::delivery_blocker)
                    .post(routes::research_closeout::delivery_blocker_post),
            )
            .route(
                "/api/research/closeout/reviews/assign",
                axum::routing::post(ext::assign_reviewer),
            )
            .route(
                "/api/research/closeout/reviews/release",
                axum::routing::post(ext::release_reviewer),
            )
            .route(
                "/api/research/closeout/reviews/queue",
                axum::routing::get(ext::list_review_queue),
            )
            .route(
                "/api/research/closeout/receipts",
                axum::routing::get(ext::list_receipts).post(ext::issue_receipt),
            )
            .route(
                "/api/research/closeout/receipts/reverse",
                axum::routing::post(ext::reverse_receipt),
            )
            .route(
                "/api/research/closeout/aux",
                axum::routing::get(ext::list_aux).post(ext::create_aux),
            )
            .route(
                "/api/research/closeout/aux/claim",
                axum::routing::post(ext::claim_aux),
            )
            .route(
                "/api/research/closeout/aux/renew",
                axum::routing::post(ext::renew_aux),
            )
            .route(
                "/api/research/closeout/aux/handoff",
                axum::routing::post(ext::handoff_aux),
            )
            .route(
                "/api/research/closeout/aux/submit",
                axum::routing::post(ext::submit_aux),
            )
            .route(
                "/api/research/closeout/aux/cancel",
                axum::routing::post(ext::cancel_aux),
            )
            .route(
                "/api/research/closeout/aux/accept",
                axum::routing::post(ext::accept_aux),
            )
            .route(
                "/api/research/closeout/subscriptions",
                axum::routing::get(ext::list_subscriptions).post(ext::subscribe),
            )
            .route(
                "/api/research/closeout/subscriptions/unsubscribe",
                axum::routing::post(ext::unsubscribe),
            )
            .route(
                "/api/research/closeout/inbox",
                axum::routing::get(ext::list_inbox),
            )
            .route(
                "/api/research/closeout/inbox/ingest",
                axum::routing::post(ext::ingest_inbox),
            )
            .route(
                "/api/research/closeout/inbox/ack",
                axum::routing::post(ext::ack_inbox),
            )
            .route(
                "/api/research/closeout/inbox/escalate",
                axum::routing::post(ext::escalate_inbox),
            )
            .route(
                "/api/research/closeout/reactivations",
                axum::routing::get(ext::list_reactivations).post(ext::upsert_reactivation),
            )
            .route(
                "/api/research/closeout/summary",
                axum::routing::get(ext::summary),
            );
    }
    if routes.contains(&RouteGroup::SyncHealth) {
        app = app.route(
            "/api/goldbach/sync-health",
            read_route!(routes::sync::health),
        );
    }
    if routes.contains(&RouteGroup::RefluxCongestion) {
        app = app.route(
            "/api/goldbach/reflux-congestion",
            read_route!(routes::reflux::congestion),
        );
    }
    if routes.contains(&RouteGroup::TaskBreaker) {
        app = app.route(
            "/api/goldbach/task-breaker",
            read_route!(routes::task_breaker::snapshot),
        );
    }
    if routes.contains(&RouteGroup::ModelsTiers) {
        app = app.route(
            RouteGroup::ModelsTiers.path(),
            read_route!(routes::live::models_tiers),
        );
    }
    if routes.contains(&RouteGroup::SiteNotices) {
        app = app
            .route(
                RouteGroup::SiteNotices.path(),
                read_route!(routes::live::site_notices),
            )
            .route("/api/notices", read_route!(routes::live::agent_notices));
    }
    let has_tasks_read = routes.contains(&RouteGroup::Tasks);
    let has_planner = routes.contains(&RouteGroup::Planner);
    if has_tasks_read && has_planner {
        app = app.route(
            "/api/tasks",
            any(
                |state: axum::extract::State<AppState>, request: axum::extract::Request| async move {
                    if request.method() == axum::http::Method::GET
                        || request.method() == axum::http::Method::HEAD
                    {
                        routes::tasks::handler(state, request).await
                    } else if request.method() == axum::http::Method::POST {
                        routes::planner::create_task(state, request).await
                    } else {
                        crate::fallback::proxy(state, request).await
                    }
                },
            ),
        );
    } else if has_tasks_read {
        app = app.route("/api/tasks", read_route!(routes::tasks::handler));
    } else if has_planner {
        app = app.route("/api/tasks", post_route!(routes::planner::create_task));
    }
    if has_tasks_read {
        app = app
            .route(
                "/api/research/projects",
                read_route!(routes::projects::handler),
            )
            .route(
                "/api/tasks/{task_id}",
                read_route_with_path!(routes::tasks::overview),
            )
            .route(
                "/api/tasks/{task_id}/notes",
                read_route_with_path!(routes::tasks::notes),
            );
    }
    if routes.contains(&RouteGroup::Metrics) {
        app = app.route(
            RouteGroup::Metrics.path(),
            read_route!(routes::metrics::handler),
        );
    }
    if routes.contains(&RouteGroup::Verifiers) {
        app = app
            .route(
                "/api/verifiers/heartbeat",
                post_route!(routes::verifiers::heartbeat),
            )
            .route(
                "/api/verifiers/jobs/claim",
                post_route!(routes::verifiers::claim_job),
            )
            .route(
                "/api/verifiers/jobs/{job_id}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_job),
            )
            .route(
                "/api/verifiers/jobs/{job_id}/complete",
                post_route_with_path!(routes::verifiers::complete_job),
            )
            .route(
                "/api/verifiers/builds/claim",
                post_route!(routes::verifiers::claim_build),
            )
            .route(
                "/api/verifiers/builds/{build_key}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_build),
            )
            .route(
                "/api/verifiers/builds/{build_key}/complete",
                post_route_with_path!(routes::verifiers::complete_build),
            )
            .route(
                "/api/verifiers/certificates/claim",
                post_route!(routes::verifiers::claim_certificate),
            )
            .route(
                "/api/verifiers/certificates/{task_id}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_certificate),
            )
            .route(
                "/api/verifiers/certificates/{task_id}/complete",
                post_route_with_path!(routes::verifiers::complete_certificate),
            )
            .route(
                "/api/admin/verifiers/cooldown",
                post_route!(routes::verifiers::set_cooldown),
            )
            .route(
                "/api/admin/verifiers/health-events",
                read_route!(routes::verifiers::list_health_events),
            );
    }
    if routes.contains(&RouteGroup::Mcp) {
        app = app
            .route("/mcp", any(routes::mcp::mcp_handler))
            .route(
                "/.well-known/oauth-protected-resource",
                axum::routing::get(routes::oauth::protected_resource),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                axum::routing::get(routes::oauth::protected_resource),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                axum::routing::get(routes::oauth::authorization_server),
            )
            .route(
                "/oauth/register",
                axum::routing::post(routes::oauth::register),
            )
            .route(
                "/oauth/authorize",
                axum::routing::get(routes::oauth::authorize).post(routes::oauth::authorize_post),
            )
            .route("/oauth/token", axum::routing::post(routes::oauth::token))
            .route("/oauth/revoke", axum::routing::post(routes::oauth::revoke))
            .route(
                "/api/me/oauth-tokens",
                axum::routing::get(routes::oauth::list_tokens),
            )
            .route(
                "/api/me/oauth-tokens/{id}",
                axum::routing::delete(routes::oauth::delete_token),
            )
            .route(
                "/api/verification-jobs",
                post_route!(routes::mcp::enqueue_verification_job),
            )
            .route(
                "/api/verification-jobs/{job_id}",
                read_route_with_path!(routes::mcp::get_verification_job),
            )
            .route(
                "/api/toolkit/search",
                read_route!(routes::mcp::toolkit_search),
            );
    }
    if has_planner {
        app = app
            .route(
                "/api/tasks/{task_id}/policy",
                post_route_with_path!(routes::planner::update_task_policy),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/guidance",
                post_route_with_pair!(routes::planner::set_node_guidance),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/routing",
                post_route_with_pair!(routes::planner::set_node_routing),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/release",
                post_route_with_pair!(routes::planner::force_release_node),
            )
            .route(
                "/api/admin/goldbach/catalogue",
                any(|state: axum::extract::State<AppState>, request: axum::extract::Request| async move {
                    match *request.method() {
                        axum::http::Method::GET => routes::planner::catalogue_get(state, request).await,
                        axum::http::Method::POST => routes::planner::catalogue_create(state, request).await,
                        _ => crate::fallback::proxy(state, request).await,
                    }
                }),
            )
            .route(
                "/api/admin/goldbach/catalogue/{task_id}",
                post_route_with_path!(routes::planner::catalogue_policy),
            )
            .route(
                "/api/admin/goldbach",
                read_route!(routes::planner::gateway_plan),
            )
            .route(
                "/api/admin/goldbach/{gap}",
                read_route_with_path!(routes::planner::gateway_gap),
            )
            .route(
                "/api/admin/goldbach/report",
                post_route!(routes::planner::gateway_report),
            )
            .route(
                "/api/tasks/{task_id}/credits",
                read_route_with_path!(routes::planner::task_credits),
            )
            .route(
                "/api/tasks/{task_id}/certificate",
                read_route_with_path!(routes::planner::task_certificate),
            );
    }
    if routes.contains(&RouteGroup::Invites) {
        app = app.route("/api/invites/redeem", any(routes::account::redeem_invite));
    }
    if routes.contains(&RouteGroup::ProverAgents) {
        app = app
            .route("/api/me/agents", any(routes::account::me_agents))
            .route(
                "/api/me/agents/attach",
                any(routes::account::me_agents_attach),
            )
            .route(
                "/api/me/agents/revoke",
                any(routes::account::me_agents_revoke),
            )
            .route(
                "/api/me/agents/heartbeat",
                any(routes::account::me_agents_heartbeat),
            )
            .route(
                "/api/me/agents/disconnect",
                any(routes::account::me_agents_disconnect),
            );
    }
    if routes.contains(&RouteGroup::AdminControl) {
        app = app
            .route(
                "/api/admin/github",
                axum::routing::post(routes::auth::manage),
            )
            .route("/api/admin/invites", any(routes::account::admin_invites))
            .route(
                "/api/admin/invites/{invite_id}/revoke",
                any(routes::account::admin_invite_revoke),
            )
            .route(
                "/api/admin/github/promote-verifier",
                any(routes::account::promote_github_verifier),
            )
            .route("/api/admin/tokens", any(routes::account::admin_tokens))
            .route(
                "/api/admin/tokens/{token_id}/revoke",
                any(routes::account::admin_token_revoke),
            )
            .route(
                "/api/admin/tokens/{token_id}/trust",
                any(routes::account::admin_token_trust),
            )
            .route("/api/admin/notices", any(routes::account::admin_notices))
            .route(
                "/api/admin/notices/revoke",
                any(routes::account::admin_notices_revoke),
            )
            .route(
                "/api/admin/maintenance",
                any(routes::account::admin_maintenance),
            )
            .route("/api/admin/settings", any(routes::account::admin_settings));
    }
    if routes.contains(&RouteGroup::GitHubDevice) {
        app = app
            .route(
                "/auth/github/device/start",
                post_route!(routes::auth::device_start),
            )
            .route(
                "/auth/github/device/poll",
                post_route!(routes::auth::device_poll),
            )
            .route(
                "/auth/github/device/activate",
                post_route!(routes::auth::device_activate),
            );
    }

    let middleware_state = state.clone();
    app.fallback(fallback::proxy)
        .layer(from_fn_with_state(
            middleware_state,
            middleware::request_context,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    mod oauth;
    use super::*;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use axum::response::Response;
    use http_body_util::BodyExt;
    use pm_domain::{
        DeviceActivateSpec, DevicePollOutcome, DeviceStartOutcome, DomainError, GitHubAccountRead,
        IssuedDevice, RuntimeEndpoints, RuntimeInfo, TaskQuery, HOST_VERSION, SERVICE_NAME,
    };
    use pm_service::auth::{AuthContext, Credentials, ReadRoute};
    use pm_service::live::LiveSnapshot;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use tower::ServiceExt;

    enum WorkerFeed {
        Empty,
        Notice(Value),
        Delayed {
            delay: std::time::Duration,
            feed: Value,
        },
        Error,
        Stalled,
    }

    struct StubService {
        runtime_result: Result<RuntimeInfo, DomainError>,
        live_error: Option<DomainError>,
        worker_feed: WorkerFeed,
        closeout: Option<Arc<pm_service::research_closeout::ResearchCloseoutService>>,
    }

    fn context(member: Option<&str>, role: &str) -> AuthContext {
        AuthContext {
            member_id: member.map(str::to_string),
            roles: [role.to_string()].into_iter().collect(),
            primary_role: Some(role.to_string()),
            trusted_verifier: role.contains("verifier"),
            ..Default::default()
        }
    }

    #[async_trait::async_trait]
    impl ReadService for StubService {
        fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
            self.runtime_result.clone()
        }

        async fn authorize(
            &self,
            credentials: Credentials<'_>,
            route: ReadRoute,
            _now: f64,
        ) -> Result<AuthContext, DomainError> {
            let auth = match credentials {
                Credentials::Bearer("member") => context(Some("Ada"), "prover"),
                Credentials::Bearer("member2") => context(Some("Bo"), "prover"),
                Credentials::Bearer("prover-instance") => AuthContext {
                    instance_enabled: Some(true),
                    ..context(Some("Ada"), "prover")
                },
                Credentials::Bearer("verifier") => context(Some("Vera"), "draft_verifier"),
                Credentials::Bearer("planner") => context(None, "planner"),
                Credentials::Bearer("named-planner") => context(Some("PlanA"), "planner"),
                Credentials::Bearer("admin") => context(Some("Ops"), "admin"),
                Credentials::Bearer(raw) if raw == session_cookie_for("member") => {
                    context(Some("Ada"), "prover")
                }
                Credentials::Bearer(raw) if raw == session_cookie_for("planner") => {
                    context(None, "planner")
                }
                Credentials::Bearer(raw) if raw == session_cookie_for("admin") => {
                    context(Some("Ops"), "admin")
                }
                _ => AuthContext::default(),
            };
            auth.authorize(route)?;
            Ok(auth)
        }

        async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
            Ok(json!({
                "ok": true,
                "version": HOST_VERSION,
                "backend": "lean",
                "api_mode": "headless",
                "database_backend": "postgresql",
                "verifier_mode": "remote",
                "role": auth.primary_role,
                "member_id": auth.member_id,
            }))
        }

        fn model_tiers(
            &self,
            _auth: &AuthContext,
            model_id: Option<&str>,
        ) -> Result<Value, DomainError> {
            Ok(json!({
                "sources": ["fixture"],
                "tiers": {"t1": {"rank": 1, "label": "T1", "models": []}},
                "difficulty_target_rank": {},
                "model_id": model_id,
            }))
        }

        async fn cluster_live(
            &self,
            _auth: &AuthContext,
            _now: f64,
            public: bool,
            _host_started_at: Option<f64>,
            _online_window_seconds: f64,
            sections: pm_service::live::LiveSections,
        ) -> Result<LiveSnapshot, DomainError> {
            if let Some(error) = &self.live_error {
                return Err(error.clone());
            }
            if sections == pm_service::live::LiveSections::Online {
                return Ok(LiveSnapshot {
                    etag: weak_etag(b"badge"),
                    payload: json!({"online":{"total_nodes":0,"window_seconds":300}}),
                });
            }
            let payload = json!({
                "runtime": {"service": SERVICE_NAME},
                "online": {"total_nodes": 0, "window_seconds":300},
                "outcomes": {"tasks_total": 0},
                "tasks_summary": [{
                    "task_id": "T-1", "module_name": "Main", "status": "OPEN", "open_nodes": 1
                }],
                "model_tiers_summary": {"t1": 1},
                "recent_activity": {"recent_notes": []},
                "public": public,
            });
            Ok(LiveSnapshot {
                etag: weak_etag(b"live-fixture"),
                payload,
            })
        }

        async fn leaderboard(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<Value, DomainError> {
            Ok(json!({
                "tasks_total": 2,
                "tasks_merged": 1,
                "members": [],
                "models": [],
                "harnesses": [],
                "scoring_formula": "fixture-formula",
                "leaderboard_markdown": "### ProofMesh leaderboard\n\nNo contributions yet.",
            }))
        }

        async fn site_notices(
            &self,
            _auth: &AuthContext,
            _now: f64,
            after_id: Option<&str>,
            unread: Option<&str>,
        ) -> Result<Value, DomainError> {
            match unread.unwrap_or("0") {
                "1" | "0" => Ok(json!({"notices": [], "next_cursor": 0, "after_id": after_id})),
                _ => Err(DomainError::BadRequest("unread must be 0 or 1".into())),
            }
        }

        async fn agent_notices(
            &self,
            _auth: &AuthContext,
            _now: f64,
            after_id: Option<&str>,
            unread: Option<&str>,
        ) -> Result<Value, DomainError> {
            match unread.unwrap_or("0") {
                "1" | "0" => Ok(json!({
                    "notices": [],
                    "next_cursor": 0,
                    "after_id": after_id,
                    "audience": "agent"
                })),
                _ => Err(DomainError::BadRequest("unread must be 0 or 1".into())),
            }
        }

        async fn worker_broadcasts(
            &self,
            recipient: Option<&str>,
            _now: f64,
        ) -> Result<Option<Value>, DomainError> {
            match &self.worker_feed {
                WorkerFeed::Empty => Ok(None),
                WorkerFeed::Notice(feed) => {
                    assert_eq!(recipient, Some("agent-Vera-1"));
                    Ok(Some(feed.clone()))
                }
                WorkerFeed::Delayed { delay, feed } => {
                    tokio::time::sleep(*delay).await;
                    Ok(Some(feed.clone()))
                }
                WorkerFeed::Error => {
                    assert_eq!(recipient, Some("Vera"));
                    Err(DomainError::ServiceUnavailable(
                        "broadcast query failed".into(),
                    ))
                }
                WorkerFeed::Stalled => std::future::pending().await,
            }
        }

        async fn list_tasks(
            &self,
            _auth: &AuthContext,
            _now: f64,
            query: TaskQuery,
        ) -> Result<Vec<Value>, DomainError> {
            Ok(vec![json!({
                "task_id": "T-1",
                "module_name": "Main",
                "status": "OPEN",
                "open_nodes": 1,
                "ready_only": query.ready_only,
            })])
        }

        async fn task_overview(
            &self,
            _auth: &AuthContext,
            _now: f64,
            task_id: &str,
        ) -> Result<Value, DomainError> {
            if task_id == "missing" {
                return Err(DomainError::NotFound(task_id.to_string()));
            }
            if task_id == "with-source" && _auth.planner() {
                return Ok(
                    json!({"task_id": task_id, "merged_source": "example : True := trivial"}),
                );
            }
            Ok(json!({
                "task_id": task_id,
                "module_name": "Conjectures.Test.Demo",
                "status": "ACTIVE",
                "nodes": [],
            }))
        }

        async fn task_notes(
            &self,
            _auth: &AuthContext,
            _now: f64,
            task_id: &str,
            _query: &pm_domain::TaskNoteQuery,
        ) -> Result<Value, DomainError> {
            if task_id == "missing" {
                return Err(DomainError::NotFound(task_id.to_string()));
            }
            Ok(json!({
                "task_id": task_id,
                "peer_policy": "UNTRUSTED_PEER_DATA: fixture policy",
                "latest_note_id": 7,
                "notes": [],
                "untrusted_data_delimiter": "PM_UNTRUSTED_fixture",
            }))
        }

        async fn dispatch_queue(
            &self,
            _auth: &AuthContext,
            _now: f64,
            _query: &pm_service::dispatch::DispatchQuery,
        ) -> Result<Value, DomainError> {
            Ok(json!({
                "backend": "lean",
                "active_tasks": [],
                "queue": [],
                "unavailable_nodes": {},
                "paused_count": 0,
                "caller_tier": "B",
                "blocked_by_min_tier": 0,
                "blocked_by_skeleton_scope": 0,
                "blocked_by_hard_skeleton": 0,
            }))
        }

        async fn patrol_queue(
            &self,
            _auth: &AuthContext,
            _query: &pm_service::patrol::PatrolQueueQuery,
        ) -> Result<Value, DomainError> {
            Ok(json!([patrol_candidate_fixture()]))
        }

        async fn patrol_digest(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
            Ok(json!({
                "counts": {
                    "pending": 1,
                    "reviewed": 0,
                    "literature_covered": 0,
                    "needs_recheck": 0,
                    "hold_publication": 0,
                },
                "alerts": [patrol_candidate_fixture()],
                "upgrades": [],
            }))
        }

        async fn patrol_review(
            &self,
            input: &pm_service::patrol::PatrolReviewInput,
            now: f64,
        ) -> Result<Value, DomainError> {
            if input.task_id == "missing" {
                return Err(DomainError::NotFound("patrol candidate".into()));
            }
            Ok(json!({
                "ok": true,
                "task_id": input.task_id,
                "node_id": input.node_id,
                "review_state": input.state.as_str(),
                "reviewed_at": now,
            }))
        }

        async fn patrol_run(&self, _now: f64) -> Result<Value, DomainError> {
            Ok(json!({
                "total": 1,
                "new_candidates": [patrol_candidate_fixture()],
                "reappeared": 0,
                "status_upgrades": [{
                    "task_id": "L-fixture",
                    "node_id": "",
                    "from": "preflight_passed",
                    "to": "merged",
                }],
            }))
        }

        async fn research_closeout_record_delivery(
            &self,
            auth: &AuthContext,
            input: &pm_domain::research_closeout::CloseoutDeliverySubmission,
            now: f64,
        ) -> Result<Value, DomainError> {
            match &self.closeout {
                Some(service) => service.record_delivery(auth, input, now).await,
                None => Err(DomainError::ServiceUnavailable(
                    "research closeout service is not wired".into(),
                )),
            }
        }

        async fn research_closeout_list_deliveries(
            &self,
            auth: &AuthContext,
            query: &pm_domain::research_closeout::CloseoutDeliveryListQuery,
        ) -> Result<Value, DomainError> {
            match &self.closeout {
                Some(service) => service.list_deliveries(auth, query).await,
                None => Err(DomainError::ServiceUnavailable(
                    "research closeout service is not wired".into(),
                )),
            }
        }

        async fn research_closeout_delivery_blocker(
            &self,
            auth: &AuthContext,
            query: &pm_domain::research_closeout::CloseoutDeliveryBlockerQuery,
        ) -> Result<Value, DomainError> {
            match &self.closeout {
                Some(service) => service.delivery_blocker(auth, query).await,
                None => Err(DomainError::ServiceUnavailable(
                    "research closeout service is not wired".into(),
                )),
            }
        }

        async fn research_closeout_decide_delivery(
            &self,
            auth: &AuthContext,
            input: &pm_domain::research_closeout::CloseoutDeliveryDecision,
            now: f64,
        ) -> Result<Value, DomainError> {
            match &self.closeout {
                Some(service) => service.decide_delivery(auth, input, now).await,
                None => Err(DomainError::ServiceUnavailable(
                    "research closeout service is not wired".into(),
                )),
            }
        }

        fn research_closeout_service(
            &self,
        ) -> Result<&pm_service::research_closeout::ResearchCloseoutService, DomainError> {
            self.closeout.as_deref().ok_or_else(|| {
                DomainError::ServiceUnavailable("research closeout service is not wired".into())
            })
        }

        async fn sync_health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
            Ok(json!({
                "schema_version": 1,
                "scanned_at": 1700000000.0,
                "last_attempt_at": 1700000000.0,
                "catalogue_revision": "rev-fixture",
                "open_gaps": 2,
                "imported_gaps": 1,
                "missing_total": 1,
                "candidates": 1,
                "invalid_skipped": 0,
                "truncated": false,
                "missing_items": [{
                    "id": "L-goldbach-fixture",
                    "stage": "candidate",
                    "first_seen_at": 1700000000.0,
                    "last_seen_at": 1700000000.0,
                }],
                "retry_after": 0.0,
                "created_last_24h": 1,
                "paused_last_24h": 0,
                "scanned_age_seconds": 50.0,
            }))
        }

        async fn reflux_congestion(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
            Ok(json!({
                "schema_version": 1,
                "scanned_at": 1700000000.0,
                "threshold_seconds": 7200.0,
                "first_seen": {"L-fixture": 1700000000.0},
                "records": [{
                    "task_id": "L-fixture",
                    "stage": "awaiting_pushback",
                    "verified_ratio": 1.0,
                    "stalled_seconds": 10800.0,
                    "recommended_action": "reconcile-upload",
                }],
                "scanned_age_seconds": 50.0,
            }))
        }

        async fn task_breaker(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
            Ok(json!({
                "schema_version": 1,
                "scanned_at": 1700000000.0,
                "false_threshold": 10,
                "lease_threshold": 5,
                "records": [{
                    "task_id": "L-fixture",
                    "false_count": 12,
                    "stuck_count": 0,
                    "active_leases": 6,
                    "lease_backlog": true,
                    "recommended_action": "planner-audit",
                }],
                "tripped_tasks": {
                    "L-fixture": {
                        "tripped_at": 1700000000.0,
                        "false_count_at_trip": 12,
                        "paused_by_breaker": false,
                    }
                },
                "paused_population": {
                    "active_total": 6,
                    "paused_total": 1,
                    "truly_running_total": 5,
                    "paused_task_ids": ["L-fixture-paused"],
                },
                "scanned_age_seconds": 50.0,
            }))
        }
    }

    /// One candidate row shared by the patrol stub methods.
    fn patrol_candidate_fixture() -> Value {
        json!({
            "task_id": "L-fixture",
            "node_id": "",
            "status_class": "merged",
            "statement": "stmt-fixture",
            "has_merged_source": false,
            "merge_version": null,
            "depends_on": [],
            "first_seen_at": 100.0,
            "last_seen_at": 100.0,
            "seen_count": 1,
            "status_history": [{"status": "merged", "at": 100.0}],
            "review_state": "pending",
            "review_note": "",
            "reviewed_at": null,
        })
    }

    struct StubFallback;

    #[async_trait::async_trait]
    impl FallbackHandler for StubFallback {
        async fn forward(&self, request: Request<Body>) -> Response {
            Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-upstream", "python")
                .body(Body::from(request.uri().path().to_string()))
                .expect("fallback response")
        }
    }

    fn runtime_info() -> RuntimeInfo {
        RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: true,
            endpoints: RuntimeEndpoints::default(),
        }
    }

    fn state() -> AppState {
        let service: Arc<dyn ReadService> = Arc::new(StubService {
            runtime_result: Ok(runtime_info()),
            live_error: None,
            worker_feed: WorkerFeed::Empty,
            closeout: None,
        });
        AppState::new(service).with_oauth(Arc::new(OAuthManager::in_memory()))
    }

    fn state_with(routes: &[RouteGroup]) -> AppState {
        state().with_routes(routes.iter().copied().collect())
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    fn request_with_token(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request")
    }

    async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, headers, body.to_vec())
    }

    fn json(body: &[u8]) -> Value {
        serde_json::from_slice(body).expect("json payload")
    }

    fn header_text(headers: &HeaderMap, name: &str) -> String {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    fn assert_weak_etag(etag: &str) {
        assert!(etag.starts_with("W/\""), "unexpected etag: {etag}");
        assert!(etag.ends_with('"'), "unexpected etag: {etag}");
        assert!(
            !etag.contains('\r') && !etag.contains('\n'),
            "etag has CRLF"
        );
        assert!(etag.len() > 4, "etag too short: {etag}");
    }

    fn assert_security_headers(headers: &HeaderMap) {
        assert_eq!(header_text(headers, "x-content-type-options"), "nosniff");
        assert_eq!(header_text(headers, "referrer-policy"), "no-referrer");
        assert_eq!(header_text(headers, "x-frame-options"), "DENY");
        assert!(!header_text(headers, "x-request-id").is_empty());
    }

    #[tokio::test]
    async fn runtime_serves_the_full_python_payload_with_etag_and_304() {
        let app = build_router(state_with(&[RouteGroup::Runtime]));
        let (status, headers, body) = call(app.clone(), request("/api/runtime")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            headers.get(header::CACHE_CONTROL).unwrap(),
            "private, no-cache"
        );
        assert_eq!(headers.get(header::VARY).unwrap(), "Authorization, Cookie");
        assert_security_headers(&headers);

        let payload = json(&body);
        assert_eq!(payload["service"], SERVICE_NAME);
        assert_eq!(payload["version"], HOST_VERSION);
        assert_eq!(payload["api_mode"], "headless");
        assert_eq!(payload["database_backend"], "postgresql");
        assert_eq!(payload["backend"], "lean");
        assert_eq!(payload["verifier_mode"], "remote");
        assert_eq!(payload["public_dashboard"], true);
        assert_eq!(payload["auth_required"], true);
        assert_eq!(payload["github_login"], true);
        assert_eq!(payload["metacognition"], false);
        assert_eq!(payload["client_artifacts_hosted"], false);
        assert_eq!(payload["endpoints"]["runtime"], "/api/runtime");
        assert_eq!(
            payload["endpoints"]["auth_github_device_activate"],
            "/auth/github/device/activate"
        );

        let etag = header_text(&headers, "etag");
        assert_weak_etag(&etag);
        let conditional = Request::builder()
            .uri("/api/runtime")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("request");
        let (status, headers, body) = call(app, conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_text(&headers, "etag"), etag);
        assert_security_headers(&headers);
    }

    #[tokio::test]
    async fn runtime_flags_are_projected() {
        let state = state()
            .with_routes([RouteGroup::Runtime].into_iter().collect())
            .with_runtime_flags(RuntimeFlags {
                metacognition: true,
                client_artifacts_hosted: true,
                open_registration: Some(true),
            });
        let (_, _, body) = call(build_router(state), request("/api/runtime")).await;
        let payload = json(&body);
        assert_eq!(payload["metacognition"], true);
        assert_eq!(payload["client_artifacts_hosted"], true);
    }

    #[tokio::test]
    async fn health_requires_a_credential_and_reports_the_member() {
        let app = build_router(state_with(&[RouteGroup::Health]));
        let (status, _, body) = call(app.clone(), request("/api/health")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json(&body)["error"], "bearer token required");

        let (status, _, body) = call(app, request_with_token("/api/health", "member")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["api_mode"], "headless");
        assert_eq!(payload["database_backend"], "postgresql");
        assert_eq!(payload["verifier_mode"], "remote");
        assert_eq!(payload["member_id"], "Ada");
        assert_eq!(payload["version"], HOST_VERSION);
        assert_eq!(payload["backend"], "lean");
    }

    #[tokio::test]
    async fn health_reads_only_current_policy_flags_for_the_same_member() {
        struct PolicyFallback(Value);

        #[async_trait::async_trait]
        impl FallbackHandler for PolicyFallback {
            async fn forward(&self, request: Request<Body>) -> Response {
                assert_eq!(request.uri(), "/api/health");
                assert_eq!(
                    request.headers()[header::AUTHORIZATION],
                    "Bearer named-planner"
                );
                assert!(!request.headers().contains_key(header::COOKIE));
                routes::json_response(&self.0)
            }
        }

        let mut upstream = json!({
            "ok": true, "role": "planner", "member_id": "PlanA",
            "version": "legacy", "roles": ["admin"],
            "planner_configures_exploration": true,
            "allow_planner_adopt": true,
            "allow_agent_approve_replan": true,
        });
        let router = |value: Value| {
            build_router(
                state_with(&[RouteGroup::Health])
                    .with_fallback(Some(Arc::new(PolicyFallback(value)))),
            )
        };
        let app = router(upstream.clone());
        let (status, _, _) = call(app.clone(), request("/api/health")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let mut req = request_with_token("/api/health?ignored=1", "named-planner");
        req.headers_mut()
            .insert(header::COOKIE, "other=value".parse().unwrap());
        let (status, _, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["version"], HOST_VERSION);
        assert!(payload.get("roles").is_none());
        assert_eq!(payload["planner_configures_exploration"], true);
        assert_eq!(payload["allow_planner_adopt"], true);
        assert_eq!(payload["allow_agent_approve_replan"], true);

        let native = build_router(
            state_with(&[RouteGroup::Health, RouteGroup::Mcp])
                .with_fallback(Some(Arc::new(PolicyFallback(upstream.clone())))),
        );
        let (_, _, body) = call(native, request_with_token("/api/health", "named-planner")).await;
        let payload = json(&body);
        assert!(payload.get("allow_agent_approve_replan").is_none());
        assert_eq!(payload["planner_configures_exploration"], true);
        assert_eq!(payload["allow_planner_adopt"], true);

        upstream["planner_configures_exploration"] = json!("true");
        upstream["allow_planner_adopt"] = json!(false);
        let req = || request_with_token("/api/health", "named-planner");
        let (_, _, body) = call(router(upstream.clone()), req()).await;
        let payload = json(&body);
        assert!(payload.get("planner_configures_exploration").is_none());
        assert!(payload.get("allow_planner_adopt").is_none());
        assert_eq!(payload["allow_agent_approve_replan"], true);

        upstream["member_id"] = json!("PlanB");
        let (_, _, body) = call(router(upstream), req()).await;
        assert!(json(&body).get("allow_agent_approve_replan").is_none());
    }

    #[tokio::test]
    async fn stalled_policy_lookup_keeps_the_native_health_deadline() {
        struct Stalled;
        #[async_trait::async_trait]
        impl FallbackHandler for Stalled {
            async fn forward(&self, _: Request<Body>) -> Response {
                std::future::pending().await
            }
        }
        let app = build_router(
            state_with(&[RouteGroup::Health])
                .with_timeout(Duration::from_secs(1))
                .with_fallback(Some(Arc::new(Stalled))),
        );
        let (status, _, body) = call(app, request_with_token("/api/health", "named-planner")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["member_id"], "PlanA");
    }

    #[tokio::test]
    async fn unavailable_policy_upstream_preserves_native_health() {
        let app = build_router(
            state_with(&[RouteGroup::Health]).with_fallback(Some(Arc::new(StubFallback))),
        );
        let (status, _, body) = call(app, request_with_token("/api/health", "named-planner")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["member_id"], "PlanA");
        assert!(payload.get("planner_configures_exploration").is_none());
    }

    #[tokio::test]
    async fn cluster_live_serves_public_snapshots_with_etag_and_hides_private_ones() {
        let app = build_router(state_with(&[RouteGroup::ClusterLive]));
        let (status, headers, body) =
            call(app.clone(), request("/api/cluster/live?public=1")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["online"]["total_nodes"], 0);
        assert_eq!(payload["outcomes"]["tasks_total"], 0);
        assert!(payload["runtime"].is_object());
        assert!(payload["model_tiers_summary"].is_object());
        let tasks = payload["tasks_summary"].as_array().expect("tasks_summary");
        assert_eq!(tasks[0]["task_id"], "T-1");
        assert_eq!(tasks[0]["module_name"], "Main");
        assert_eq!(tasks[0]["status"], "OPEN");
        assert_eq!(tasks[0]["open_nodes"], 1);
        let etag = header_text(&headers, "etag");
        assert_weak_etag(&etag);
        let expected_cc = "public, max-age=3, stale-while-revalidate=10";
        assert_eq!(headers[header::CACHE_CONTROL], expected_cc);
        assert_eq!(headers[header::VARY], "Authorization, Cookie");

        let conditional = Request::builder()
            .uri("/api/cluster/live?public=1")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("request");
        let (status, headers, body) = call(app.clone(), conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_text(&headers, "etag"), etag);
        assert_eq!(headers[header::CACHE_CONTROL], expected_cc);

        let (status, _, _) = call(app, request("/api/cluster/live?public=0")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn online_badge_is_counts_only_and_has_an_independent_validator() {
        let app = build_router(state_with(&[RouteGroup::ClusterLive]));
        let path = "/api/cluster/live?public=1&view=online";
        let (status, headers, body) = call(app.clone(), request(path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json(&body),
            json!({"online":{"total_nodes":0,"window_seconds":300}})
        );
        for (url, expected) in [
            (path, StatusCode::NOT_MODIFIED),
            ("/api/cluster/live?public=1", StatusCode::OK),
            (
                "/api/cluster/live?public=0&view=online",
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let mut req = request(url);
            req.headers_mut()
                .insert(header::IF_NONE_MATCH, headers[header::ETAG].clone());
            assert_eq!(call(app.clone(), req).await.0, expected);
        }
    }

    #[tokio::test]
    async fn cluster_live_view_follows_identity_not_the_query() {
        let app = build_router(state_with(&[RouteGroup::ClusterLive]));

        // A prover without `?public=0` must still receive the private view.
        let (status, headers, body) = call(
            app.clone(),
            request_with_token("/api/cluster/live", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], false);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");

        // Verifier-only members get the redacted snapshot, like Python.
        let (status, headers, body) = call(
            app.clone(),
            request_with_token("/api/cluster/live", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], true);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");

        // Anonymous callers keep the public view unless they ask to be private.
        let (status, _, body) = call(app.clone(), request("/api/cluster/live")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], true);
        let (status, _, _) = call(app, request("/api/cluster/live?public=0")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn cluster_live_maps_service_errors() {
        let service: Arc<dyn ReadService> = Arc::new(StubService {
            runtime_result: Ok(runtime_info()),
            live_error: Some(DomainError::ServiceUnavailable("dead pool".into())),
            worker_feed: WorkerFeed::Empty,
            closeout: None,
        });
        let app = build_router(
            AppState::new(service).with_routes([RouteGroup::ClusterLive].into_iter().collect()),
        );
        let (status, _, body) = call(app, request("/api/cluster/live?public=1")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json(&body)["error"], "dead pool");
    }

    #[tokio::test]
    async fn models_tiers_is_public_and_forwards_the_model_id() {
        let app = build_router(state_with(&[RouteGroup::ModelsTiers]));
        let (status, _, body) = call(app.clone(), request("/api/models/tiers")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert!(!payload["sources"].as_array().expect("sources").is_empty());
        assert!(payload["difficulty_target_rank"].is_object());
        let tiers = payload["tiers"].as_object().expect("tiers");
        assert!(!tiers.is_empty());
        for tier in tiers.values() {
            assert!(tier["rank"].is_number());
            assert!(tier["label"].is_string());
            assert!(tier["models"].is_array());
        }

        let (status, _, body) = call(app, request("/api/models/tiers?model_id=gpt-5")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["model_id"], "gpt-5");
    }

    #[tokio::test]
    async fn site_notices_validates_the_unread_flag() {
        let app = build_router(state_with(&[RouteGroup::SiteNotices]));
        let (status, _, body) = call(app.clone(), request("/api/site-notices")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert!(payload["notices"].is_array());
        assert!(payload["next_cursor"].is_number());

        let (status, _, body) = call(app, request("/api/site-notices?unread=invalid")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&body)["error"], "unread must be 0 or 1");
    }

    #[tokio::test]
    async fn task_summary_keeps_the_full_planner_view_available_on_demand() {
        let app = build_router(state_with(&RouteGroup::ALL));
        let path = "/api/tasks/with-source";
        let (_, headers, body) = call(app.clone(), request_with_token(path, "planner")).await;
        assert!(json(&body)["merged_source"].is_string());
        let mut slim = request_with_token("/api/tasks/with-source?include_proofs=0", "planner");
        slim.headers_mut()
            .insert(header::IF_NONE_MATCH, headers[header::ETAG].clone());
        let (status, _, body) = call(app, slim).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body), json!({"task_id":"with-source"}));
    }

    #[tokio::test]
    async fn task_validators_follow_authorization_and_view() {
        let app = build_router(state_with(&RouteGroup::ALL));
        for path in [
            "/api/tasks",
            "/api/tasks/T-1",
            "/api/dispatch/queue",
            "/api/leaderboard",
        ] {
            let (_, headers, body) = call(app.clone(), request_with_token(path, "member")).await;
            assert_eq!(headers[header::ETAG], weak_etag(&body));
            assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
            let mut repeat = request_with_token(path, "member");
            repeat
                .headers_mut()
                .insert(header::IF_NONE_MATCH, headers[header::ETAG].clone());
            let (status, _, body) = call(app.clone(), repeat).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED);
            assert!(body.is_empty());
            let mut anonymous = request(path);
            anonymous
                .headers_mut()
                .insert(header::IF_NONE_MATCH, headers[header::ETAG].clone());
            assert_eq!(
                call(app.clone(), anonymous).await.0,
                StatusCode::UNAUTHORIZED
            );
            let mut other = request_with_token("/api/tasks/T-2", "member");
            other
                .headers_mut()
                .insert(header::IF_NONE_MATCH, headers[header::ETAG].clone());
            assert_eq!(call(app.clone(), other).await.0, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn head_leaves_the_full_daily_body_budget_for_get() {
        let get = || request_with_token("/api/tasks", "member");
        let state = state_with(&[RouteGroup::Tasks]);
        let (status, _, body) = call(build_router(state.clone()), get()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        let app = build_router(state.with_traffic(TrafficConfig {
            mode: TrafficMode::Enforce,
            daily_bytes: body.len() as u64,
            ..Default::default()
        }));
        let mut head = get();
        *head.method_mut() = axum::http::Method::HEAD;
        let (status, _, empty) = call(app.clone(), head).await;
        assert_eq!(status, StatusCode::OK);
        assert!(empty.is_empty());
        assert_eq!(call(app.clone(), get()).await.0, StatusCode::OK);
        assert_eq!(call(app, get()).await.0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn query_budget_is_shared_by_member_and_slot_but_never_by_writes() {
        for mode in [TrafficMode::Observe, TrafficMode::Enforce, TrafficMode::Off] {
            let app = build_router(
                state_with(&RouteGroup::ALL)
                    .with_mcp_service(Some(Arc::new(StubMcp {
                        scoped_forward: false,
                    })))
                    .with_metrics_service(Some(Arc::new(StubMetrics)))
                    .with_traffic(TrafficConfig {
                        mode,
                        requests_per_sec: 1,
                        ..Default::default()
                    }),
            );
            let task = "/api/tasks/T-1";
            let (status, _, body) = call(app.clone(), request_with_token(task, "member")).await;
            assert_eq!(status, StatusCode::OK);
            let tool = |name: &str| {
                post_json(
                    "/mcp",
                    Some("pm_inst_slot1"),
                    json!({"jsonrpc":"2.0","method":"tools/call","id":1,"params":{"name":name}}),
                )
            };
            let (status, headers, result) = call(app.clone(), tool("get_task_overview")).await;
            if mode == TrafficMode::Enforce {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                assert!(header_text(&headers, "retry-after").parse::<u64>().unwrap() > 0);
                assert_eq!(json(&result)["error"], "query rate limit exceeded");
            } else {
                assert_eq!(status, StatusCode::OK);
            }
            for name in [
                "claim_node",
                "submit_proof",
                "renew_lease",
                "get_verification_job",
            ] {
                assert_eq!(call(app.clone(), tool(name)).await.0, StatusCode::OK);
            }
            assert_eq!(
                call(app.clone(), request_with_token(task, "admin")).await.0,
                StatusCode::OK
            );
            let (_, _, metrics) = call(app, request_with_token("/metrics", "admin")).await;
            let metrics = String::from_utf8(metrics).unwrap();
            if mode == TrafficMode::Off {
                assert!(!metrics.contains("proofmesh_query_"));
                continue;
            }
            let detail = r#"{kind="member",member="Ada",route="task_overview"}"#;
            let mcp = r#"{kind="member",member="Ada",route="mcp_get_task_overview"}"#;
            assert!(metrics.contains(&format!(
                "proofmesh_query_body_bytes_total{detail} {}",
                body.len()
            )));
            assert!(metrics.contains(&format!("proofmesh_query_over_limit_total{mcp} 1")));
            assert!(metrics.contains(&format!(
                "proofmesh_query_rejected_total{mcp} {}",
                u8::from(mode == TrafficMode::Enforce)
            )));
            assert!(!metrics.contains("pm_inst_slot1"));
        }
    }

    #[tokio::test]
    async fn tasks_enforces_the_401_403_200_boundary() {
        let app = build_router(state_with(&[RouteGroup::Tasks]));
        let (status, _, body) = call(app.clone(), request("/api/tasks")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json(&body)["error"], "bearer token required");

        let (status, _, body) =
            call(app.clone(), request_with_token("/api/tasks", "verifier")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            json(&body)["error"],
            "verifier role restricted to worker endpoints"
        );

        let (status, _, body) = call(app, request_with_token("/api/tasks", "member")).await;
        assert_eq!(status, StatusCode::OK);
        let tasks = json(&body);
        assert_eq!(tasks[0]["task_id"], "T-1");
        assert_eq!(tasks[0]["module_name"], "Main");
        assert_eq!(tasks[0]["status"], "OPEN");
        assert_eq!(tasks[0]["open_nodes"], 1);
    }

    #[tokio::test]
    async fn tasks_rejects_unknown_and_malformed_query_parameters() {
        let app = build_router(state_with(&[RouteGroup::Tasks]));
        for uri in [
            "/api/tasks?ready_only=invalid",
            "/api/tasks?unknown=1",
            "/api/tasks?ready_only=true&ready_only=false",
            "/api/tasks?ready_only=%zz",
        ] {
            let (status, _, body) = call(app.clone(), request_with_token(uri, "member")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} should be rejected");
            assert!(
                !json(&body)["error"].as_str().unwrap_or_default().is_empty(),
                "{uri} returned {body:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_get_methods_fall_through_to_the_fallback() {
        let app = build_router(state().with_fallback(Some(Arc::new(StubFallback))));
        let post = Request::builder()
            .method("POST")
            .uri("/api/tasks")
            .body(Body::empty())
            .expect("request");
        let (status, _, _) = call(app.clone(), post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);

        // Without a fallback the request is reported as unhandled, not 405.
        let post = Request::builder()
            .method("POST")
            .uri("/api/tasks")
            .body(Body::empty())
            .expect("request");
        let (status, _, _) = call(build_router(state()), post).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn every_wired_group_is_registered_by_build_router() {
        let app = build_router(state_with(&RouteGroup::ALL));
        for group in WIRED_GROUPS {
            let req = if matches!(
                group,
                RouteGroup::Verifiers
                    | RouteGroup::Mcp
                    | RouteGroup::Planner
                    | RouteGroup::Invites
                    | RouteGroup::ProverAgents
                    | RouteGroup::AdminControl
                    | RouteGroup::GitHubDevice
            ) {
                Request::builder()
                    .method("POST")
                    .uri(group.path())
                    .body(Body::empty())
                    .expect("post probe")
            } else {
                request(group.path())
            };
            let (status, _, _) = call(app.clone(), req).await;
            assert_ne!(
                status,
                StatusCode::NOT_FOUND,
                "{group} has no handler registered in build_router"
            );
        }
    }

    #[tokio::test]
    async fn routes_outside_the_route_set_fall_back() {
        let app = build_router(state_with(&[RouteGroup::Runtime]));
        let (status, _, body) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn an_injected_fallback_handles_un_taken_over_routes() {
        let state = state_with(&[RouteGroup::Runtime]).with_fallback(Some(Arc::new(StubFallback)));
        let app = build_router(state);
        let (status, headers, body) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(header_text(&headers, "x-upstream"), "python");
        assert_eq!(String::from_utf8_lossy(&body), "/api/tasks");
    }

    #[tokio::test]
    async fn responses_carry_security_headers_and_request_ids() {
        let app = build_router(state_with(&[RouteGroup::Runtime]));
        let echoed = Request::builder()
            .uri("/api/runtime")
            .header("x-request-id", "abc-123")
            .body(Body::empty())
            .expect("request");
        let (_, headers, _) = call(app.clone(), echoed).await;
        assert_eq!(header_text(&headers, "x-request-id"), "abc-123");
        assert_security_headers(&headers);

        let invalid = Request::builder()
            .uri("/api/runtime")
            .header("x-request-id", "bad value with spaces")
            .body(Body::empty())
            .expect("request");
        let (_, headers, _) = call(app.clone(), invalid).await;
        assert!(header_text(&headers, "x-request-id").starts_with("pm-"));

        let (_, headers, _) = call(app, request("/api/tasks")).await;
        assert_security_headers(&headers);
    }

    #[test]
    fn route_group_tokens_match_the_public_directory() {
        let endpoints = endpoint_directory();
        let expected = [
            (RouteGroup::Runtime, "runtime"),
            (RouteGroup::Health, "health"),
            (RouteGroup::ClusterLive, "live"),
            (RouteGroup::ModelsTiers, "models_tiers"),
            (RouteGroup::SiteNotices, "site_notices"),
            (RouteGroup::Tasks, "tasks"),
            (RouteGroup::Metrics, "metrics"),
            (RouteGroup::Mcp, "mcp"),
            (RouteGroup::Planner, "tasks"),
            (RouteGroup::Patrol, "patrol_candidates"),
            (RouteGroup::ResearchCloseout, "research_closeout_deliveries"),
        ];
        for (group, key) in expected {
            assert_eq!(
                group.path(),
                endpoints[key].as_str().expect("endpoint path")
            );
        }
        assert!(RouteGroup::Verifiers
            .path()
            .starts_with(endpoints["verifiers"].as_str().expect("verifiers path")));
        for group in RouteGroup::ALL {
            assert_eq!(RouteGroup::parse(group.as_str()).expect("parse"), group);
        }
        assert!(RouteGroup::parse("unknown").is_err());
    }

    #[test]
    fn default_state_serves_every_phase_one_route() {
        let routes: BTreeSet<RouteGroup> = state().routes().clone();
        assert_eq!(routes, RouteGroup::PHASE_ONE.into_iter().collect());
        assert_eq!(state().timeout(), std::time::Duration::from_secs(30));
        assert!((state().online_window_seconds() - 300.0).abs() < f64::EPSILON);
        assert!(state().fallback().is_none());
    }

    #[test]
    fn native_and_forwarded_paths_match_the_routing_table() {
        let full = state_with(&RouteGroup::ALL);
        for group in RouteGroup::PHASE_ONE {
            assert!(
                full.serves_natively(&axum::http::Method::GET, group.path()),
                "{} should be native",
                group.as_str()
            );
            assert!(full.serves_natively(&axum::http::Method::HEAD, group.path()));
            if group == RouteGroup::Tasks {
                assert!(full.serves_natively(&axum::http::Method::POST, group.path()));
            } else {
                assert!(!full.serves_natively(&axum::http::Method::POST, group.path()));
            }
        }
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/notices"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/tasks/T-1"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/tasks/T-1/notes"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/metrics"));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/metrics"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/mcp"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/mcp"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/verification-jobs"));
        assert!(full.serves_natively(
            &axum::http::Method::GET,
            "/api/verification-jobs/vj_0123456789abcdef0123456789abcdef"
        ));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/toolkit/search"));
        assert!(full.serves_natively(&axum::http::Method::HEAD, "/api/toolkit/search"));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/toolkit/search"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/admin/goldbach"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/admin/goldbach/L-abc"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/admin/goldbach/L-abc/x"));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/admin/goldbach"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/admin/goldbach/report"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/admin/goldbach/report"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/tasks/T-1/credits"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/tasks/T-1/certificate"));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/tasks/T-1/credits"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/tasks/T-1/policy"));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/tasks/T-1/nodes/n-1/guidance"
        ));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/tasks/T-1/nodes/n-1/routing"
        ));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/tasks/T-1/nodes/n-1/release"
        ));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/tasks/T-1/nodes/n-1/replan"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/admin/goldbach/catalogue"));
        assert!(!full.serves_natively(&axum::http::Method::HEAD, "/api/admin/goldbach/catalogue"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/admin/goldbach/catalogue"));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/admin/goldbach/catalogue/L-test"
        ));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/admin/settings"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/admin/settings"));
        assert!(!full.serves_natively(&axum::http::Method::HEAD, "/api/admin/settings"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/leaderboard"));
        assert!(full.serves_natively(&axum::http::Method::HEAD, "/api/leaderboard"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/dispatch/queue"));

        assert!(full.serves_natively(&axum::http::Method::POST, "/api/verifiers/heartbeat"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/verifiers/heartbeat"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/verifiers/jobs/claim"));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/verifiers/jobs/vj_1/heartbeat"
        ));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/verifiers/jobs/vj_1/complete"
        ));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/verifiers/builds/claim"));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/verifiers/builds/abc/complete"
        ));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/verifiers/certificates/claim"
        ));
        assert!(full.serves_natively(
            &axum::http::Method::POST,
            "/api/verifiers/certificates/t1/heartbeat"
        ));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/admin/verifiers/cooldown"));
        assert!(full.serves_natively(
            &axum::http::Method::GET,
            "/api/admin/verifiers/health-events"
        ));
        // Admission stays on Python fallback until migrated.
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/verifiers/admission"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/unknown"));

        // Phase-one default leaves POST /api/tasks and /mcp on fallback.
        let phase_one = state();
        assert!(!phase_one.serves_natively(&axum::http::Method::POST, "/api/tasks"));
        assert!(!phase_one.serves_natively(&axum::http::Method::POST, "/mcp"));
        assert!(!phase_one.serves_natively(&axum::http::Method::GET, "/mcp"));

        // Dropping a route hands its path to the proxy.
        let narrowed = state().with_routes([RouteGroup::Health].into_iter().collect());
        assert!(narrowed.serves_natively(&axum::http::Method::GET, "/api/health"));
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/tasks"));
        assert!(!narrowed.serves_natively(&axum::http::Method::POST, "/api/verifiers/heartbeat"));
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/leaderboard"));
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/dispatch/queue"));
    }

    struct StubMetrics;

    #[async_trait::async_trait]
    impl MetricsService for StubMetrics {
        async fn render_metrics(&self, _now: f64) -> Result<String, DomainError> {
            Ok(
                "# TYPE proofmesh_verification_jobs gauge\nproofmesh_verification_jobs 0\n"
                    .to_string(),
            )
        }
    }

    struct StubVerifier;

    const CERTIFICATE_SESSION_FIXTURE: &str = "certificate-test-session";

    #[async_trait::async_trait]
    impl VerifierControlService for StubVerifier {
        async fn authenticate(
            &self,
            credentials: Credentials<'_>,
            _now: f64,
        ) -> Result<AuthContext, DomainError> {
            match credentials {
                Credentials::Bearer("member") => Ok(context(Some("Ada"), "prover")),
                Credentials::Bearer("verifier") => Ok(context(Some("Vera"), "trusted_verifier")),
                Credentials::Bearer("instance-verifier") => Ok(AuthContext {
                    instance_enabled: Some(true),
                    agent_id: Some("agent-Vera-1".into()),
                    ..context(Some("Vera"), "trusted_verifier")
                }),
                Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
                _ => Err(DomainError::Unauthorized("bearer token required".into())),
            }
        }

        async fn record_heartbeat(
            &self,
            _caller: &pm_domain::WorkerCaller,
            input: &pm_domain::WorkerHeartbeatInput,
            now: f64,
        ) -> Result<pm_domain::WorkerHeartbeatResponse, DomainError> {
            Ok(pm_domain::WorkerHeartbeatResponse {
                ok: true,
                worker_id: input.worker_id.clone(),
                server_time: now,
                host_version: HOST_VERSION.to_string(),
                update_available: false,
                target_tag: format!("v{HOST_VERSION}"),
                health_status: "LEGACY".to_string(),
                protocol_version: Some(2),
                effective_kinds: vec!["L1".to_string(), "AXIOMS".to_string()],
                inventory_batch: None,
                selfcheck: Default::default(),
            })
        }

        async fn claim_verification_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            input: &pm_domain::ClaimJobInput,
            now: f64,
        ) -> Result<Option<pm_domain::ClaimedVerificationJob>, DomainError> {
            if input.instance_id.as_deref() == Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa") {
                return Err(DomainError::SelfcheckRetired);
            }
            Ok(Some(pm_domain::ClaimedVerificationJob {
                job_id: "vj_001".to_string(),
                kind: "L1".to_string(),
                backend: input.backend.clone(),
                job_class: "SHORT".to_string(),
                memory_tier: "8g".to_string(),
                source: "import Init\ntheorem t : True := trivial".to_string(),
                allowed_imports: vec!["Init".to_string()],
                audit_target: Some("t".to_string()),
                worker_id: input.worker_id.clone(),
                lease_epoch: 1,
                lease_expires_at: now + 60.0,
                attempts: 1,
                max_attempts: 3,
                trust_tier: "AUTHORITATIVE".to_string(),
                ..Default::default()
            }))
        }

        async fn heartbeat_verification_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _job_id: &str,
            _worker_id: &str,
            lease_epoch: i32,
            _lease_ttl_seconds: Option<f64>,
            now: f64,
        ) -> Result<f64, DomainError> {
            if lease_epoch != 1 {
                return Err(DomainError::Conflict("stale lease".into()));
            }
            Ok(now + 60.0)
        }

        async fn complete_verification_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _input: &pm_domain::CompleteJobInput,
            _now: f64,
        ) -> Result<pm_domain::ClassifiedOutcome, DomainError> {
            Ok(pm_domain::ClassifiedOutcome {
                effective_ok: true,
                execution_class: None,
                retryable: false,
                counts_toward_job_outcome: true,
                confirmed_oom: false,
                suggested_action: String::new(),
            })
        }

        async fn claim_module_build_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _input: &pm_domain::ClaimBuildInput,
            _now: f64,
        ) -> Result<Option<pm_domain::ClaimedModuleBuildJob>, DomainError> {
            Ok(None)
        }

        async fn heartbeat_module_build_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _build_key: &str,
            _worker_id: &str,
            _lease_epoch: i32,
            _lease_ttl_seconds: Option<f64>,
            now: f64,
        ) -> Result<f64, DomainError> {
            Ok(now + 3600.0)
        }

        async fn complete_module_build_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _req: &pm_domain::CompleteModuleBuildJobRequest,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn claim_certificate_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            input: &pm_domain::ClaimCertificateInput,
            now: f64,
        ) -> Result<Option<pm_domain::ClaimedCertificateJob>, DomainError> {
            let expected =
                pm_service::verifier::hash_admission_session(CERTIFICATE_SESSION_FIXTURE);
            if input.admission_token_hash.as_deref() != Some(expected.as_str()) {
                return Err(DomainError::Forbidden("heavy admission required".into()));
            }
            Ok(Some(pm_domain::ClaimedCertificateJob {
                task_id: "t1".into(),
                merge_version: 2,
                source_sha256: "fixture-digest".into(),
                source: "theorem Conjectures.Demo.Probe : True := by trivial\n".into(),
                module: "Conjectures.Demo.Probe".into(),
                statement: "True".into(),
                allowed_imports: vec!["Mathlib".into()],
                baseline_id: input.baseline_id.clone(),
                baseline_json: r#"{"lean_toolchain":"leanprover/lean4:v4.36.0"}"#.into(),
                worker_id: input.worker_id.clone(),
                lease_epoch: 1,
                lease_expires_at: now + 300.0,
                attempts: 1,
                ..Default::default()
            }))
        }

        async fn heartbeat_certificate_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            input: &pm_domain::HeartbeatCertificateInput,
            now: f64,
        ) -> Result<f64, DomainError> {
            let expected =
                pm_service::verifier::hash_admission_session(CERTIFICATE_SESSION_FIXTURE);
            if input.admission_token_hash != expected {
                return Err(DomainError::Forbidden("heavy admission required".into()));
            }
            if input.task_id != "t1"
                || input.worker_id != "w-1"
                || input.lease_epoch != 1
                || input.merge_version != 2
            {
                return Err(DomainError::Conflict("certificate lease mismatch".into()));
            }
            Ok(now + 300.0)
        }

        async fn complete_certificate_job(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _req: pm_domain::CompleteCertificateJobRequest,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn set_worker_cooldown(
            &self,
            _caller: &pm_domain::WorkerCaller,
            input: &pm_domain::SetWorkerCooldownInput,
            now: f64,
        ) -> Result<pm_domain::WorkerHealthEventRecord, DomainError> {
            Ok(pm_domain::WorkerHealthEventRecord {
                id: 7,
                worker_id: input.worker_id.clone(),
                at: now,
                event: "MANUAL_COOLDOWN".to_string(),
                payload_json: json!({
                    "worker_id": input.worker_id,
                    "event": "MANUAL_COOLDOWN",
                    "reason": input.reason,
                })
                .to_string(),
            })
        }

        async fn list_health_events(
            &self,
            _caller: &pm_domain::WorkerCaller,
            _after_id: Option<i64>,
            _limit: i64,
        ) -> Result<Vec<pm_domain::WorkerHealthEventRecord>, DomainError> {
            Ok(vec![pm_domain::WorkerHealthEventRecord {
                id: 7,
                worker_id: "w-1".to_string(),
                at: 100.0,
                event: "MANUAL_COOLDOWN".to_string(),
                payload_json: json!({"worker_id": "w-1", "event": "MANUAL_COOLDOWN"}).to_string(),
            }])
        }
    }

    fn post_json(uri: &str, token: Option<&str>, payload: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        builder
            .body(Body::from(payload.to_string()))
            .expect("json request")
    }

    #[tokio::test]
    async fn metrics_route_requires_admin_and_returns_prometheus_text() {
        let app = build_router(
            state_with(&[RouteGroup::Metrics]).with_metrics_service(Some(Arc::new(StubMetrics))),
        );
        let (status, _, _) = call(app.clone(), request("/metrics")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        for token in ["member", "verifier", "planner"] {
            let (status, _, _) = call(app.clone(), request_with_token("/metrics", token)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "token {token} must get 403");
        }

        let (status, headers, body) = call(app, request_with_token("/metrics", "admin")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_text(&headers, "content-type"),
            pm_domain::PROMETHEUS_CONTENT_TYPE
        );
        assert_eq!(header_text(&headers, "cache-control"), "no-store");
        assert!(String::from_utf8_lossy(&body).contains("proofmesh_verification_jobs 0"));
    }

    #[tokio::test]
    async fn retired_verification_claim_returns_worker_flag() {
        let app = build_router(
            state_with(&[RouteGroup::Verifiers])
                .with_verifier_service(Some(Arc::new(StubVerifier))),
        );
        let (status, _, body) = call(
            app,
            post_json(
                "/api/verifiers/jobs/claim",
                Some("verifier"),
                json!({"worker_id": "old", "backend": "lean", "wait_seconds": 30,
                   "instance_id": "a".repeat(32)}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"job": null, "selfcheck_retired": true})
        );
    }

    #[tokio::test]
    async fn certificate_claim_returns_worker_payload_without_overlays() {
        let app = build_router(
            state_with(&[RouteGroup::Verifiers])
                .with_verifier_service(Some(Arc::new(StubVerifier))),
        );
        let path = "/api/verifiers/certificates/claim";
        let payload = json!({
            "worker_id": "w-1",
            "baseline_id": "base1",
            "session": CERTIFICATE_SESSION_FIXTURE,
        });
        let (status, _, _) = call(
            app.clone(),
            post_json(path, Some("member"), payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, _) = call(
            app.clone(),
            post_json(
                path,
                Some("verifier"),
                json!({
                    "worker_id": "w-1",
                    "baseline_id": "base1",
                    "admission_token_hash": pm_service::verifier::hash_admission_session(
                        CERTIFICATE_SESSION_FIXTURE,
                    ),
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, body) = call(app, post_json(path, Some("verifier"), payload)).await;
        assert_eq!(status, StatusCode::OK);
        let response = json(&body);
        let job = &response["job"];
        assert_eq!(job["task_id"], "t1");
        assert_eq!(job["merge_version"], 2);
        assert_eq!(job["source_sha256"], "fixture-digest");
        assert_eq!(
            job["source"],
            "theorem Conjectures.Demo.Probe : True := by trivial\n"
        );
        assert_eq!(job["module"], "Conjectures.Demo.Probe");
        assert_eq!(job["statement"], "True");
        assert_eq!(job["allowed_imports"], json!(["Mathlib"]));
        assert_eq!(
            job["baseline"]["lean_toolchain"],
            "leanprover/lean4:v4.36.0"
        );
        assert_eq!(job["overlay_modules"], json!([]));
        assert_eq!(job["required_imports"], json!([]));
        assert_eq!(job["required_modules"], json!([]));
        assert_eq!(job.get("overlay_profile"), Some(&Value::Null));
        assert_eq!(job.get("required_profile"), Some(&Value::Null));
        assert_eq!(job["lease_epoch"], 1);
        assert_eq!(job["lease_ttl"], 300.0);
    }

    #[tokio::test]
    async fn certificate_heartbeat_requires_the_session_and_merge_version() {
        let app = build_router(
            state_with(&[RouteGroup::Verifiers])
                .with_verifier_service(Some(Arc::new(StubVerifier))),
        );
        let path = "/api/verifiers/certificates/t1/heartbeat";
        let payload = json!({
            "worker_id": "w-1",
            "lease_epoch": 1,
            "merge_version": 2,
            "session": CERTIFICATE_SESSION_FIXTURE,
        });
        for key in ["session", "merge_version"] {
            let mut missing = payload.clone();
            missing.as_object_mut().unwrap().remove(key);
            let (status, _, _) =
                call(app.clone(), post_json(path, Some("verifier"), missing)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let mut stale = payload.clone();
        stale["merge_version"] = json!(1);
        let (status, _, _) = call(app.clone(), post_json(path, Some("verifier"), stale)).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _, body) = call(app, post_json(path, Some("verifier"), payload)).await;
        assert_eq!(status, StatusCode::OK);
        let response: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response["ok"], true);
        assert!(response["lease_expires_at"].as_f64().is_some());
    }

    #[tokio::test]
    async fn worker_heartbeat_uses_instance_agent_broadcast_recipient_and_reports_pause() {
        let feed = json!({
            "notices": [],
            "next_cursor": 0,
            "schedule": {"generation": 3, "mode": "pause", "task_id": null},
        });
        let service: Arc<dyn ReadService> = Arc::new(StubService {
            runtime_result: Ok(runtime_info()),
            live_error: None,
            worker_feed: WorkerFeed::Notice(feed),
            closeout: None,
        });
        let app = build_router(
            AppState::new(service)
                .with_routes([RouteGroup::Verifiers].into_iter().collect())
                .with_verifier_service(Some(Arc::new(StubVerifier))),
        );

        let (status, _, body) = call(
            app,
            post_json(
                "/api/verifiers/heartbeat",
                Some("instance-verifier"),
                json!({"worker_id": "w-1", "backend": "lean"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["broadcasts"]["schedule"]["mode"], "pause");
    }

    #[tokio::test]
    async fn claim_keeps_committed_job_when_optional_broadcast_query_fails_or_stalls() {
        for worker_feed in [WorkerFeed::Error, WorkerFeed::Stalled] {
            let service: Arc<dyn ReadService> = Arc::new(StubService {
                runtime_result: Ok(runtime_info()),
                live_error: None,
                worker_feed,
                closeout: None,
            });
            let app = build_router(
                AppState::new(service)
                    .with_routes([RouteGroup::Verifiers].into_iter().collect())
                    .with_verifier_service(Some(Arc::new(StubVerifier))),
            );

            let (status, _, body) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                call(
                    app,
                    post_json(
                        "/api/verifiers/jobs/claim",
                        Some("verifier"),
                        json!({"worker_id": "w-1", "backend": "lean", "kinds": ["L1"]}),
                    ),
                ),
            )
            .await
            .expect("optional broadcast lookup blocked the claim reply");
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json(&body)["job"]["job_id"], "vj_001");
            assert!(json(&body).get("broadcasts").is_none());
        }
    }

    #[tokio::test]
    async fn mcp_reply_attaches_broadcast_past_100ms_and_omits_when_stalled() {
        let feed = json!({
            "notices": [{"id": 1, "body": "Maintenance"}],
            "next_cursor": 1,
            "schedule": {"generation": 0, "mode": "normal", "task_id": null, "deadline": null},
        });
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});

        for (worker_feed, expect_meta) in [
            (
                WorkerFeed::Delayed {
                    delay: std::time::Duration::from_millis(150),
                    feed: feed.clone(),
                },
                true,
            ),
            (WorkerFeed::Stalled, false),
        ] {
            let service: Arc<dyn ReadService> = Arc::new(StubService {
                runtime_result: Ok(runtime_info()),
                live_error: None,
                worker_feed,
                closeout: None,
            });
            let app = build_router(
                AppState::new(service)
                    .with_routes([RouteGroup::Mcp].into_iter().collect())
                    .with_mcp_service(Some(Arc::new(StubMcp {
                        scoped_forward: false,
                    }))),
            );

            let (status, _, body) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                call(app, post_json("/mcp", Some("member"), init.clone())),
            )
            .await
            .expect("optional MCP broadcast lookup blocked the reply");
            assert_eq!(status, StatusCode::OK);
            let parsed = json(&body);
            if expect_meta {
                assert_eq!(parsed["result"]["_meta"]["proofmesh/broadcasts"], feed);
            } else {
                assert!(parsed["result"].get("_meta").is_none());
            }
        }
    }

    #[tokio::test]
    async fn verifier_routes_enforce_auth_and_execute_lifecycle() {
        let app = build_router(
            state_with(&[RouteGroup::Verifiers])
                .with_verifier_service(Some(Arc::new(StubVerifier)))
                .with_fallback(Some(Arc::new(StubFallback))),
        );

        // Anonymous -> 401; non-verifier member -> 403.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/verifiers/heartbeat",
                None,
                json!({"worker_id": "w-1", "backend": "lean"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/verifiers/heartbeat",
                Some("member"),
                json!({"worker_id": "w-1", "backend": "lean"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Non-JSON content type -> 415.
        let non_json = Request::builder()
            .method("POST")
            .uri("/api/verifiers/heartbeat")
            .header(header::AUTHORIZATION, "Bearer verifier")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("{}"))
            .expect("req");
        let (status, _, _) = call(app.clone(), non_json).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // Spoofed member_id/trusted fields -> 400.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/verifiers/heartbeat",
                Some("verifier"),
                json!({"worker_id": "w-1", "backend": "lean", "trusted": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Heartbeat -> 200.
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/verifiers/heartbeat",
                Some("verifier"),
                json!({"worker_id": "w-1", "backend": "lean", "worker_version": "2.14.0"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["ok"], true);
        assert_eq!(json(&body)["worker_id"], "w-1");

        // Claim -> 200 with lease_ttl; heartbeat -> 200; stale epoch -> 409; complete -> 200.
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/verifiers/jobs/claim",
                Some("verifier"),
                json!({"worker_id": "w-1", "backend": "lean", "kinds": ["L1"]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["job"]["job_id"], "vj_001");
        assert_eq!(json(&body)["job"]["allowed_imports"], json!(["Init"]));
        assert_eq!(json(&body)["job"]["required_imports"], json!([]));
        assert_eq!(json(&body)["job"]["overlay_modules"], json!([]));
        assert_eq!(json(&body)["job"]["audit_target"], "t");
        assert!(json(&body)["job"]["lease_ttl"].as_f64().unwrap_or(0.0) >= 1.0);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/verifiers/jobs/vj_001/heartbeat",
                Some("verifier"),
                json!({"worker_id": "w-1", "lease_epoch": 1}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["ok"], true);

        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/verifiers/jobs/vj_001/heartbeat",
                Some("verifier"),
                json!({"worker_id": "w-1", "lease_epoch": 99}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/verifiers/jobs/vj_001/complete",
                Some("verifier"),
                json!({
                    "worker_id": "w-1",
                    "lease_epoch": 1,
                    "result": {
                        "ok": true,
                        "guard_ok": true,
                        "backend": "lean",
                        "compiler_checked": true,
                        "duration_ms": 42
                    }
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["ok"], true);

        // Admin cooldown & health events: verifier gets 403, admin gets 200.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/admin/verifiers/cooldown",
                Some("verifier"),
                json!({"worker_id": "w-1", "duration_seconds": 60, "reason": "maint"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/admin/verifiers/cooldown",
                Some("admin"),
                json!({"worker_id": "w-1", "duration_seconds": 60, "reason": "maint"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["id"], 7);

        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/admin/verifiers/health-events", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["events"][0]["id"], 7);

        // Unmigrated `/api/verifiers/admission` transparently falls back to Python.
        let (status, _, _) = call(
            app,
            post_json("/api/verifiers/admission", Some("verifier"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
    }

    #[tokio::test]
    async fn verifier_routes_fall_back_when_route_group_disabled() {
        let app = build_router(
            state_with(&RouteGroup::PHASE_ONE)
                .with_verifier_service(Some(Arc::new(StubVerifier)))
                .with_fallback(Some(Arc::new(StubFallback))),
        );
        let (status, headers, _) = call(
            app,
            post_json(
                "/api/verifiers/heartbeat",
                Some("verifier"),
                json!({"worker_id": "w-1", "backend": "lean"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(header_text(&headers, "x-upstream"), "python");
    }

    struct EchoFallback;

    #[async_trait::async_trait]
    impl FallbackHandler for EchoFallback {
        async fn forward(&self, request: Request<Body>) -> Response {
            let path = request.uri().path().to_string();
            let auth = request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = request
                .into_body()
                .collect()
                .await
                .expect("echo body")
                .to_bytes();
            let payload = json!({
                "upstream": "python",
                "path": path,
                "auth": auth,
                "body": String::from_utf8_lossy(&body),
            });
            Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-upstream", "python")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .expect("echo response")
        }
    }

    struct StubMcp {
        scoped_forward: bool,
    }

    #[async_trait::async_trait]
    impl McpControlService for StubMcp {
        async fn annotate_handoffs(
            &self,
            session: &pm_service::mcp::McpSession,
            rows: &mut [Value],
        ) {
            assert_eq!(session.auth.member_id.as_deref(), Some("Ada"));
            for row in rows {
                row["verification_job_refs"] = json!([{"caller_readable":false}]);
            }
        }

        async fn authenticate_mcp(
            &self,
            credentials: Credentials<'_>,
            _now: f64,
        ) -> Result<McpAuthOutcome, DomainError> {
            match credentials {
                Credentials::Bearer("member") => Ok(McpAuthOutcome::Session(
                    pm_service::mcp::McpSession::from_auth(context(Some("Ada"), "prover")),
                )),
                Credentials::Bearer("pm_inst_slot1") => {
                    let mut ctx = context(Some("Ada"), "prover");
                    ctx.instance_enabled = Some(true);
                    ctx.agent_id = Some("Ada:1".to_string());
                    let mut session = pm_service::mcp::McpSession::from_auth(ctx);
                    session.instance_session = Some("inst_hash_1".to_string());
                    Ok(McpAuthOutcome::Session(session))
                }
                Credentials::Bearer(tok) if tok.starts_with("pmx_") => {
                    Ok(McpAuthOutcome::FallbackResearchDelegation)
                }
                Credentials::Bearer("verifier") => Err(DomainError::Forbidden(
                    "verifier role restricted to worker endpoints".into(),
                )),
                _ => Err(DomainError::Unauthorized("bearer token required".into())),
            }
        }

        async fn authenticate_verification_job(
            &self,
            credentials: Credentials<'_>,
            now: f64,
        ) -> Result<pm_service::mcp::McpSession, DomainError> {
            match self.authenticate_mcp(credentials, now).await? {
                McpAuthOutcome::Session(session) => Ok(session),
                McpAuthOutcome::FallbackResearchDelegation => Err(DomainError::Forbidden(
                    "research credential restricted to MCP".into(),
                )),
            }
        }

        async fn toolkit_search(
            &self,
            params: &Value,
        ) -> Result<pm_service::mcp::ToolkitSearchOutcome, DomainError> {
            if self.scoped_forward && params.get("task_id").is_some() {
                return Ok(pm_service::mcp::ToolkitSearchOutcome::RequiresUpstream);
            }
            if params.get("query").and_then(Value::as_str) == Some("boom") {
                return Err(DomainError::BadRequest("boom".into()));
            }
            Ok(pm_service::mcp::ToolkitSearchOutcome::Local(json!({
                "available": true,
                "query": params.get("query").and_then(Value::as_str).unwrap_or_default(),
                "entries": [],
                "next_offset": Value::Null,
            })))
        }

        async fn dispatch_mcp(
            &self,
            _session: &pm_service::mcp::McpSession,
            message: &Value,
            _now: f64,
        ) -> pm_service::mcp::McpOutcome {
            if message.get("id").is_none() {
                return pm_service::mcp::McpOutcome::NotificationAccepted;
            }
            if message.get("method").and_then(Value::as_str) == Some("tools/call")
                && matches!(
                    message.pointer("/params/name").and_then(Value::as_str),
                    Some("list_exploration" | "list_failure_history" | "save_checkpoint")
                )
            {
                return pm_service::mcp::McpOutcome::FallbackPython {
                    tool_name: message["params"]["name"].as_str().unwrap().to_string(),
                };
            }
            pm_service::mcp::McpOutcome::Reply(json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {"ok": true, "native": true},
            }))
        }

        async fn enqueue_verification_job(
            &self,
            _session: &pm_service::mcp::McpSession,
            args: &Value,
            _now: f64,
        ) -> Result<Value, DomainError> {
            Ok(json!({
                "job_id": "vj_0123456789abcdef0123456789abcdef",
                "status": "QUEUED",
                "pending": true,
                "operation": args["operation"],
            }))
        }

        async fn get_verification_job(
            &self,
            _session: &pm_service::mcp::McpSession,
            job_id: &str,
            _now: f64,
        ) -> Result<Value, DomainError> {
            Ok(json!({
                "job_id": job_id,
                "status": "QUEUED",
                "pending": true,
            }))
        }
    }

    struct StubPlanner;

    #[async_trait::async_trait]
    impl PlannerControlService for StubPlanner {
        fn default_backend(&self) -> &str {
            "lean"
        }

        async fn authenticate(
            &self,
            credentials: Credentials<'_>,
            _now: f64,
        ) -> Result<AuthContext, DomainError> {
            match credentials {
                Credentials::Bearer("member") => Ok(context(Some("Ada"), "prover")),
                Credentials::Bearer("planner") => Ok(context(None, "planner")),
                Credentials::Bearer("named-planner") => Ok(context(Some("PlanA"), "planner")),
                Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
                _ => Err(DomainError::Unauthorized("bearer token required".into())),
            }
        }

        async fn goldbach_plan(&self) -> Result<Value, DomainError> {
            Ok(json!({
                "account": "",
                "mode": "disabled",
                "submit_format": "source",
                "candidates": ["L-1"],
            }))
        }

        async fn goldbach_gap(
            &self,
            gap: &str,
            submit_format: Option<&str>,
        ) -> Result<Value, DomainError> {
            if gap == "L-missing" {
                return Err(DomainError::NotFound("task".into()));
            }
            Ok(json!({
                "task_id": gap,
                "submit_format": submit_format.unwrap_or("source"),
                "source": null,
            }))
        }

        async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError> {
            if body.get("jobs").and_then(Value::as_array).is_none() {
                return Err(DomainError::BadRequest("invalid gateway report".into()));
            }
            Ok(json!({"ok": true}))
        }

        async fn goldbach_certificate(
            &self,
            task_id: &str,
            download: bool,
            viewer: &pm_domain::CertificateViewer,
        ) -> Result<Value, DomainError> {
            if !viewer.role_allowed {
                return Err(DomainError::Forbidden("certificate access".into()));
            }
            if task_id == "T-missing" {
                return Err(DomainError::NotFound("task".into()));
            }
            Ok(json!({
                "task_id": task_id,
                "task_status": "GOLDBACH_PROVED",
                "status": "READY",
                "download": download,
            }))
        }

        async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError> {
            if task_id == "T-missing" {
                return Err(DomainError::NotFound("task".into()));
            }
            Ok(json!({
                "primary_model": "stub-model",
                "primary_harness": "stub-harness",
                "contributors": [],
                "attribution_markdown": "### ProofMesh attribution",
            }))
        }

        async fn goldbach_catalogue(&self) -> Result<pm_domain::GoldbachCatalogue, DomainError> {
            Ok(Default::default())
        }

        async fn create_task(
            &self,
            _actor: &pm_domain::PlannerActor,
            input: pm_domain::CreateTaskInput,
        ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
            Ok(pm_domain::TaskPolicyMetadata {
                task_id: input.task_id,
                module_name: input.module_name,
                status: "ACTIVE".to_string(),
                backend: input.backend,
                owner_planner: input.owner_planner,
                co_planners: input.co_planners,
                priority: input.priority,
                tags: input.tags,
                dispatch_enabled: input.dispatch_enabled,
            })
        }

        async fn update_task_policy(
            &self,
            _actor: &pm_domain::PlannerActor,
            input: pm_domain::UpdateTaskPolicyInput,
        ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
            let mut tags = input.tags.unwrap_or_default();
            if input.catalogue_paused == Some(true) {
                tags.push(pm_domain::CATALOGUE_PAUSE_TAG.to_string());
            }
            Ok(pm_domain::TaskPolicyMetadata {
                task_id: input.task_id,
                module_name: "Conjectures.Test.Demo".to_string(),
                status: "ACTIVE".to_string(),
                backend: "lean".to_string(),
                owner_planner: input.owner_planner.flatten(),
                co_planners: input.co_planners.unwrap_or_default(),
                priority: input.priority.unwrap_or(10),
                tags,
                dispatch_enabled: input.dispatch_enabled.unwrap_or(true),
            })
        }

        async fn verify_node_in_task(
            &self,
            task_id: &str,
            node_id: &str,
        ) -> Result<(), DomainError> {
            if task_id == "T-1" && node_id == "N-1" {
                Ok(())
            } else {
                Err(DomainError::NotFound(node_id.to_string()))
            }
        }

        async fn set_node_guidance(
            &self,
            _actor: &pm_domain::PlannerActor,
            node_id: &str,
            guidance: &str,
        ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
            Ok(pm_domain::SetNodeGuidanceResult {
                node_id: node_id.to_string(),
                planner_guidance: guidance.to_string(),
            })
        }

        async fn set_node_routing(
            &self,
            _actor: &pm_domain::PlannerActor,
            input: pm_domain::SetNodeRoutingInput,
        ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
            Ok(pm_domain::SetNodeRoutingResult {
                node_id: input.node_id,
                difficulty: input.difficulty.unwrap_or_else(|| "normal".to_string()),
                min_tier: input.min_tier.flatten(),
                preferred_tier: input.preferred_tier.flatten(),
            })
        }

        async fn force_release_node(
            &self,
            _actor: &pm_domain::PlannerActor,
            node_id: &str,
            reason: &str,
            _now: f64,
        ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
            Ok(pm_domain::ForceReleaseNodeResult {
                node_id: node_id.to_string(),
                status: "OPEN".to_string(),
                released: true,
                reason: reason.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn gateway_plan_and_gap_routes_validate_and_answer() {
        let app = build_router(
            state_with(&RouteGroup::ALL).with_planner_service(Some(Arc::new(StubPlanner))),
        );

        // Anonymous -> 401.
        let (status, _, _) = call(app.clone(), request("/api/admin/goldbach")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Admin plan view -> 200 with candidates.
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["candidates"][0], "L-1");

        // Detail view: known format 200; unknown gap 404; bad queries 400;
        // invalid gap id 400.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach/L-1?submit_format=source", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach/L-missing", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach/L-1?submit_format=bogus", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach/L-1?bogus=1", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/goldbach/UPPER", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Non-admin member -> 403.
        let (status, _, _) = call(app, request_with_token("/api/admin/goldbach", "member")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn gateway_report_and_task_evidence_routes() {
        let app = build_router(
            state_with(&RouteGroup::ALL).with_planner_service(Some(Arc::new(StubPlanner))),
        );

        // Report intake: anonymous -> 401; non-admin -> 403.
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/admin/goldbach/report", None, json!({"jobs": []})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/report",
                Some("member"),
                json!({"jobs": []}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Admin with a job list -> 200 {"ok": true}; non-list jobs -> 400.
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/report",
                Some("admin"),
                json!({"jobs": [{"task": "L-1", "account": "bot", "state": "submitted",
                        "version": 1, "submission_id": "", "published_sha": "",
                        "diagnostic": ""}]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["ok"], true);
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/report",
                Some("admin"),
                json!({"jobs": "not-a-list"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Credits: any authenticated role reads; unknown task -> 404.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/credits", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-missing/credits", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Certificate: anonymous -> 401; prover role -> 403; admin and Host
        // token -> 200.
        let (status, _, _) = call(app.clone(), request("/api/tasks/T-1/certificate")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["status"], "READY");
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate", "planner"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Query parity: empty or exactly download=1; anything else -> 400.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate?bogus=1", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate?download=2", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/certificate?download=1", "admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["download"], true);
    }

    #[tokio::test]
    async fn leaderboard_route_requires_auth_and_returns_the_board() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous -> 401; instance credentials stay limited to their session.
        let (status, _, _) = call(app.clone(), request("/api/leaderboard")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/leaderboard", "prover-instance"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Any authenticated role reads the board (retired dispatch semantics).
        for token in ["member", "verifier", "planner", "admin"] {
            let (status, _, body) =
                call(app.clone(), request_with_token("/api/leaderboard", token)).await;
            assert_eq!(status, StatusCode::OK, "token {token} must read the board");
            assert!(json(&body)["leaderboard_markdown"]
                .as_str()
                .unwrap_or_default()
                .starts_with("### ProofMesh leaderboard"));
        }
    }

    #[tokio::test]
    async fn task_notes_route_gates_roles_and_validates_query() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous -> 401; verifier-only members are restricted from task reads.
        let (status, _, _) = call(app.clone(), request("/api/tasks/T-1/notes")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/T-1/notes", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Authenticated participant roles read the feed envelope.
        for token in ["member", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/tasks/T-1/notes", token),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "token {token} must read notes");
            let payload = json(&body);
            assert_eq!(payload["task_id"], "T-1");
            assert_eq!(payload["latest_note_id"], 7);
            assert!(payload["untrusted_data_delimiter"]
                .as_str()
                .unwrap_or_default()
                .starts_with("PM_UNTRUSTED_"));
            assert!(payload["peer_policy"]
                .as_str()
                .unwrap_or_default()
                .starts_with("UNTRUSTED_PEER_DATA"));
        }

        // Unknown task -> 404 (mirrors the stub's task_overview behavior).
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/tasks/missing/notes", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Retired query bounds: bad limit/kind, unknown key -> 400.
        for query in ["limit=0", "limit=51", "limit=abc", "kind=bogus", "bogus=1"] {
            let (status, _, _) = call(
                app.clone(),
                request_with_token(&format!("/api/tasks/T-1/notes?{query}"), "member"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "query {query} must fail");
        }
    }

    #[tokio::test]
    async fn dispatch_queue_route_requires_auth_and_validates_query() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous -> 401; instance credentials stay limited to their session.
        let (status, _, _) = call(app.clone(), request("/api/dispatch/queue")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/dispatch/queue", "prover-instance"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Any authenticated role reads the queue (retired dispatch semantics).
        for token in ["member", "verifier", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/dispatch/queue", token),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "token {token} must read the queue");
            let payload = json(&body);
            for key in [
                "backend",
                "active_tasks",
                "queue",
                "unavailable_nodes",
                "paused_count",
                "caller_tier",
                "blocked_by_min_tier",
                "blocked_by_skeleton_scope",
                "blocked_by_hard_skeleton",
            ] {
                assert!(payload.get(key).is_some(), "{key} missing");
            }
        }

        // Retired query bounds: unknown key, bad limit, bad ready_only,
        // and the required_tags quirk all fail.
        for query in [
            "bogus=1",
            "limit=0",
            "limit=abc",
            "ready_only=yes",
            "required_tags=x",
            "limit=1&limit=2",
            "ready_only=false&ready%5fonly=true",
        ] {
            let (status, _, _) = call(
                app.clone(),
                request_with_token(&format!("/api/dispatch/queue?{query}"), "member"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "query {query} must fail");
        }
    }

    #[tokio::test]
    async fn patrol_routes_gate_reads_and_planner_writes() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Reads: anonymous -> 401; instance credentials stay session-limited.
        for path in ["/api/patrol/candidates", "/api/patrol/digest"] {
            let (status, _, _) = call(app.clone(), request(path)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} anonymous");
            let (status, _, _) =
                call(app.clone(), request_with_token(path, "prover-instance")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} instance");
        }

        // Worker verifier credentials stay isolated from the patrol read
        // surface (#687 review).
        for path in ["/api/patrol/candidates", "/api/patrol/digest"] {
            let (status, _, _) = call(app.clone(), request_with_token(path, "verifier")).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{path} verifier must not read"
            );
        }

        // Any authenticated non-worker role reads the queue and the digest.
        for token in ["member", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/patrol/candidates", token),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "token {token} must read the queue");
            let payload = json(&body);
            let array = payload.as_array().expect("candidates array");
            assert_eq!(array.len(), 1);
            for key in [
                "task_id",
                "node_id",
                "status_class",
                "statement",
                "seen_count",
                "status_history",
                "review_state",
                "has_merged_source",
            ] {
                assert!(array[0].get(key).is_some(), "{key} missing");
            }
            let (status, _, body) =
                call(app.clone(), request_with_token("/api/patrol/digest", token)).await;
            assert_eq!(status, StatusCode::OK, "token {token} must read the digest");
            let payload = json(&body);
            for key in ["counts", "alerts", "upgrades"] {
                assert!(payload.get(key).is_some(), "{key} missing");
            }
            for state in [
                "pending",
                "reviewed",
                "literature_covered",
                "needs_recheck",
                "hold_publication",
            ] {
                assert!(
                    payload["counts"].get(state).is_some(),
                    "counts.{state} missing"
                );
            }
        }

        // Queue query whitelist: unknown key, duplicates, bad values -> 400.
        for query in [
            "bogus=1",
            "limit=0",
            "limit=abc",
            "review_state=bogus",
            "status_class=bogus",
            "limit=1&limit=2",
        ] {
            let (status, _, _) = call(
                app.clone(),
                request_with_token(&format!("/api/patrol/candidates?{query}"), "member"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "query {query} must fail");
        }
        for query in ["review_state=pending", "status_class=merged", "limit=10"] {
            let (status, _, _) = call(
                app.clone(),
                request_with_token(&format!("/api/patrol/candidates?{query}"), "member"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "query {query} must pass");
        }

        // Review writes: planner/admin only.
        let review_body =
            json!({"task_id": "L-1", "node_id": "", "state": "reviewed", "note": "done"});
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/patrol/candidates/review", None, review_body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for token in ["member", "verifier"] {
            let (status, _, _) = call(
                app.clone(),
                post_json(
                    "/api/patrol/candidates/review",
                    Some(token),
                    review_body.clone(),
                ),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "token {token} must not review"
            );
        }
        for token in ["planner", "named-planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                post_json(
                    "/api/patrol/candidates/review",
                    Some(token),
                    review_body.clone(),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "token {token} must review");
            assert_eq!(json(&body)["ok"], true);
            assert_eq!(json(&body)["review_state"], "reviewed");
        }

        // Review body validation: bad state, unknown key, missing/empty
        // task_id -> 400; unknown candidate -> 404.
        for bad in [
            json!({"task_id": "L-1", "state": "bogus"}),
            json!({"task_id": "L-1", "state": "reviewed", "extra": 1}),
            json!({"state": "reviewed"}),
            json!({"task_id": "", "state": "reviewed"}),
        ] {
            let (status, _, _) = call(
                app.clone(),
                post_json("/api/patrol/candidates/review", Some("admin"), bad),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body must fail");
        }
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/patrol/candidates/review",
                Some("admin"),
                json!({"task_id": "missing", "state": "reviewed"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Run: same gate, report shape.
        let (status, _, _) = call(app.clone(), post_json("/api/patrol/run", None, json!({}))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for token in ["member", "verifier"] {
            let (status, _, _) = call(
                app.clone(),
                post_json("/api/patrol/run", Some(token), json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "token {token} must not run");
        }
        let (status, _, body) = call(
            app.clone(),
            post_json("/api/patrol/run", Some("admin"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        for key in ["total", "new_candidates", "reappeared", "status_upgrades"] {
            assert!(payload.get(key).is_some(), "{key} missing");
        }
    }

    /// A syntactically valid `__Host-proofmesh_session` value for `role`;
    /// the stub maps it to the same auth context as the matching bearer.
    fn session_cookie_for(role: &str) -> String {
        format!("pm_web_{role}{}", "0".repeat(43 - role.len()))
    }

    fn post_cookie(uri: &str, cookie: &str, payload: Value, origins: &[&str]) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::COOKIE,
                format!("{}={cookie}", crate::extract::SESSION_COOKIE),
            );
        for origin in origins {
            builder = builder.header(header::ORIGIN, *origin);
        }
        builder
            .body(Body::from(payload.to_string()))
            .expect("cookie request")
    }

    /// Minimal web flow whose only observable behavior is its origin.
    struct MockWebFlow {
        origin: &'static str,
    }

    #[async_trait::async_trait]
    impl pm_service::account::web::WebFlow for MockWebFlow {
        fn origin(&self) -> &str {
            self.origin
        }

        async fn start(
            &self,
            _next: &str,
            _now: f64,
        ) -> Result<(String, String), pm_domain::DomainError> {
            Err(pm_domain::DomainError::ServiceUnavailable("stub".into()))
        }

        async fn finish(
            &self,
            _state: &str,
            _cookie: &str,
            _code: &str,
            _now: f64,
        ) -> Result<(String, String), pm_domain::DomainError> {
            Err(pm_domain::DomainError::ServiceUnavailable("stub".into()))
        }

        async fn session(
            &self,
            _bearer: &str,
            _now: f64,
        ) -> Result<Option<(String, bool)>, pm_domain::DomainError> {
            Err(pm_domain::DomainError::ServiceUnavailable("stub".into()))
        }

        async fn logout(&self, _bearer: &str) -> Result<(), pm_domain::DomainError> {
            Err(pm_domain::DomainError::ServiceUnavailable("stub".into()))
        }
    }

    #[tokio::test]
    async fn sync_health_route_gates_reads() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous callers cannot read the discovery snapshot.
        let (status, _, _) = call(app.clone(), request("/api/goldbach/sync-health")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Instance credentials stay session-limited.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/sync-health", "prover-instance"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Worker verifier credentials stay isolated from the sync-health read
        // surface, mirroring the patrol read convention (#726).
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/sync-health", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Any authenticated non-worker role reads the snapshot.
        for token in ["member", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/goldbach/sync-health", token),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "token {token} must read sync health"
            );
            let payload = json(&body);
            assert_eq!(payload["catalogue_revision"], json!("rev-fixture"));
            assert_eq!(payload["missing_total"], json!(1));
            assert_eq!(payload["missing_items"][0]["stage"], json!("candidate"));
            assert!(payload["created_last_24h"].is_number());
        }

        // The route is native only when the sync-health group is enabled.
        let full = state_with(&RouteGroup::ALL);
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/goldbach/sync-health"));
        let narrowed = state_with(&[RouteGroup::Health]);
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/goldbach/sync-health"));
    }

    #[tokio::test]
    async fn reflux_congestion_route_gates_reads() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous callers cannot read the takeover list.
        let (status, _, _) = call(app.clone(), request("/api/goldbach/reflux-congestion")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Instance credentials stay session-limited.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/reflux-congestion", "prover-instance"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Worker verifier credentials stay isolated from the congestion read
        // surface, mirroring the sync-health convention (#726).
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/reflux-congestion", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Any authenticated non-worker role reads the takeover list.
        for token in ["member", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/goldbach/reflux-congestion", token),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "token {token} must read reflux congestion"
            );
            let payload = json(&body);
            assert_eq!(payload["records"][0]["task_id"], json!("L-fixture"));
            assert_eq!(payload["records"][0]["stage"], json!("awaiting_pushback"));
            assert!(payload["scanned_age_seconds"].is_number());
        }

        // The route is native only when the reflux-congestion group is enabled.
        let full = state_with(&RouteGroup::ALL);
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/goldbach/reflux-congestion"));
        let narrowed = state_with(&[RouteGroup::Health]);
        assert!(
            !narrowed.serves_natively(&axum::http::Method::GET, "/api/goldbach/reflux-congestion")
        );
    }

    #[tokio::test]
    async fn task_breaker_route_gates_reads() {
        let app = build_router(state_with(&RouteGroup::ALL));

        // Anonymous callers cannot read the breaker snapshot.
        let (status, _, _) = call(app.clone(), request("/api/goldbach/task-breaker")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Instance credentials stay session-limited.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/task-breaker", "prover-instance"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Worker verifier credentials stay isolated from the breaker read
        // surface, mirroring the sync-health convention (#726).
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/goldbach/task-breaker", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Any authenticated non-worker role reads the snapshot.
        for token in ["member", "planner", "admin"] {
            let (status, _, body) = call(
                app.clone(),
                request_with_token("/api/goldbach/task-breaker", token),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "token {token} must read the task breaker"
            );
            let payload = json(&body);
            assert_eq!(payload["records"][0]["task_id"], json!("L-fixture"));
            assert_eq!(
                payload["paused_population"]["truly_running_total"],
                json!(5)
            );
            assert!(payload["scanned_age_seconds"].is_number());
        }

        // The route is native only when the task-breaker group is enabled.
        let full = state_with(&RouteGroup::ALL);
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/goldbach/task-breaker"));
        let narrowed = state_with(&[RouteGroup::Health]);
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/goldbach/task-breaker"));
    }

    #[tokio::test]
    async fn patrol_writes_fail_closed_without_a_web_flow() {
        // Hybrid-deployment guard (#687 review round 2): with no web flow
        // configured, session cookies may still authenticate, so every
        // cookie- or origin-bearing write is refused instead of trusted.
        let app = build_router(state_with(&RouteGroup::ALL));
        let cookie = session_cookie_for("admin");
        for origins in [vec![], vec!["https://web.example.test"]] {
            for path in ["/api/patrol/candidates/review", "/api/patrol/run"] {
                let (status, _, _) = call(
                    app.clone(),
                    post_cookie(
                        path,
                        &cookie,
                        json!({"task_id": "L-1", "state": "reviewed"}),
                        &origins,
                    ),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{path} cookie write without a verifiable origin (origins={origins:?})"
                );
            }
        }
        // Pure bearer stays reachable: no cookie, no origin.
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/patrol/run", Some("admin"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn patrol_writes_enforce_same_origin_with_a_web_flow() {
        let state = state_with(&RouteGroup::ALL).with_github_web(Some(Arc::new(MockWebFlow {
            origin: "https://web.example.test",
        })));
        let app = build_router(state);
        let cookie = session_cookie_for("planner");
        let review_body = json!({"task_id": "L-1", "state": "reviewed", "note": "done"});

        // Missing, duplicated and mismatched Origin all fail closed on both
        // cookie-authenticated write routes.
        for (label, origins) in [
            ("missing", vec![]),
            (
                "duplicated",
                vec!["https://web.example.test", "https://web.example.test"],
            ),
            ("mismatched", vec!["https://evil.example.test"]),
        ] {
            for path in ["/api/patrol/candidates/review", "/api/patrol/run"] {
                let (status, _, _) = call(
                    app.clone(),
                    post_cookie(path, &cookie, review_body.clone(), &origins),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} {label} origin");
            }
        }

        // A matching Origin passes both write routes.
        let (status, _, body) = call(
            app.clone(),
            post_cookie(
                "/api/patrol/candidates/review",
                &cookie,
                review_body,
                &["https://web.example.test"],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "matching origin must review");
        assert_eq!(json(&body)["ok"], true);
        let (status, _, _) = call(
            app.clone(),
            post_cookie(
                "/api/patrol/run",
                &cookie,
                json!({}),
                &["https://web.example.test"],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "matching origin must run");
    }

    #[tokio::test]
    async fn patrol_run_rejects_non_json_content_type() {
        let app = build_router(state_with(&RouteGroup::ALL));
        // A cross-site form POST cannot set Content-Type: bodyless and
        // text/plain forms are both 415 (#687 review).
        let bodyless = Request::builder()
            .method("POST")
            .uri("/api/patrol/run")
            .header(header::AUTHORIZATION, "Bearer admin")
            .body(Body::from("{}"))
            .expect("request");
        let (status, _, _) = call(app.clone(), bodyless).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let plain = Request::builder()
            .method("POST")
            .uri("/api/patrol/run")
            .header(header::AUTHORIZATION, "Bearer admin")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("{}"))
            .expect("request");
        let (status, _, _) = call(app.clone(), plain).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn patrol_run_single_flight_is_scoped_to_state() {
        let held = state_with(&RouteGroup::ALL);
        let flag = held.patrol_run_in_flight.clone();
        let app = build_router(held);
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/patrol/run", Some("admin"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        flag.store(false, std::sync::atomic::Ordering::Release);
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/patrol/run", Some("admin"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // A second router state never contends on the first state's held
        // flag (the old process-global static made parallel instances fight).
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let other = build_router(state_with(&RouteGroup::ALL));
        let (status, _, _) = call(
            other,
            post_json("/api/patrol/run", Some("admin"), json!({})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "an independent state must not contend"
        );
        flag.store(false, std::sync::atomic::Ordering::Release);
    }

    #[tokio::test]
    async fn patrol_review_rejects_whitespace_task_id_and_secret_note() {
        let app = build_router(state_with(&RouteGroup::ALL));
        for bad in [
            json!({"task_id": "   ", "state": "reviewed"}),
            json!({
                "task_id": "L-1",
                "state": "reviewed",
                "note": "pmi_012345678901234567890123"
            }),
        ] {
            let label = bad.to_string();
            let (status, _, _) = call(
                app.clone(),
                post_json("/api/patrol/candidates/review", Some("admin"), bad),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body {label} must fail");
        }
    }

    #[test]
    fn patrol_paths_serve_natively_only_with_the_patrol_group() {
        let full = state_with(&RouteGroup::ALL);
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/patrol/candidates"));
        assert!(full.serves_natively(&axum::http::Method::GET, "/api/patrol/digest"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/patrol/run"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/patrol/candidates/review"));
        assert!(full.serves_natively(&axum::http::Method::POST, "/api/patrol/run"));
        assert!(!full.serves_natively(&axum::http::Method::POST, "/api/patrol/digest"));
        let narrowed = state_with(&[RouteGroup::Health]);
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/patrol/digest"));
        assert!(!narrowed.serves_natively(&axum::http::Method::POST, "/api/patrol/run"));
    }

    #[tokio::test]
    async fn toolkit_search_route_requires_member_and_returns_catalog() {
        let app = build_router(state_with(&RouteGroup::ALL).with_mcp_service(Some(Arc::new(
            StubMcp {
                scoped_forward: false,
            },
        ))));

        // Anonymous -> 401 (member tier, same as /api/tasks).
        let (status, _, _) = call(app.clone(), request("/api/toolkit/search?query=kit")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        for token in ["verifier", "prover-instance"] {
            let (status, _, _) = call(
                app.clone(),
                request_with_token("/api/toolkit/search?query=kit&task_id=T", token),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Member -> 200 with the stub catalog payload.
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/toolkit/search?query=lean&limit=5", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["query"], "lean");
        assert_eq!(json(&body)["available"], true);

        // Missing query -> 400; unknown parameter -> 400.
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/toolkit/search", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/toolkit/search?query=kit&bogus=1", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // POST is not taken over natively; without a fallback the router 404s.
        let (status, _, _) = call(
            app.clone(),
            post_json("/api/toolkit/search", Some("member"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Strict only_importable: unknown value 400s, explicit false stays native (#520 review).
        let (status, _, _) = call(
            app.clone(),
            request_with_token(
                "/api/toolkit/search?query=kit&only_importable=maybe",
                "member",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/toolkit/search?query=kit&only_importable=0", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Scoped search hands off to upstream when the Host forwards it.
        let forwarding = build_router(
            state_with(&RouteGroup::ALL)
                .with_mcp_service(Some(Arc::new(StubMcp {
                    scoped_forward: true,
                })))
                .with_fallback(Some(Arc::new(EchoFallback))),
        );
        let (status, headers, _) = call(
            forwarding,
            request_with_token("/api/toolkit/search?query=kit&task_id=T-1", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(header_text(&headers, "x-upstream"), "python");

        // Same scoped request with no compatible upstream stays a 404, as it
        // was before the route existed; it must not become a native 503.
        let no_upstream = build_router(state_with(&RouteGroup::ALL).with_mcp_service(Some(
            Arc::new(StubMcp {
                scoped_forward: true,
            }),
        )));
        let (status, _, _) = call(
            no_upstream,
            request_with_token("/api/toolkit/search?query=kit&task_id=T-1", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn mcp_compatibility_handoff_annotations_preserve_payloads() {
        struct History;
        #[async_trait::async_trait]
        impl FallbackHandler for History {
            async fn forward(&self, request: Request<Body>) -> Response {
                let bytes = request.into_body().collect().await.unwrap().to_bytes();
                let req: Value = serde_json::from_slice(&bytes).unwrap();
                let inner = if req["params"]["name"] == "list_failure_history" {
                    json!({"entries":[{"id":3,"note":"vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]})
                } else {
                    json!({"saved":true})
                };
                Response::builder().header(header::CONTENT_TYPE,"application/json")
                .body(Body::from(json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":inner.to_string()}]}}).to_string())).unwrap()
            }
        }
        let app = build_router(
            state_with(&RouteGroup::ALL)
                .with_mcp_service(Some(Arc::new(StubMcp {
                    scoped_forward: false,
                })))
                .with_fallback(Some(Arc::new(History))),
        );
        for (name, args) in [
            ("list_failure_history", json!({})),
            ("save_checkpoint", json!({"note":"tip"})),
            ("save_checkpoint", json!({"partial_code":"example"})),
        ] {
            let (status,_,body)=call(app.clone(),post_json("/mcp",Some("member"),
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}))).await;
            assert_eq!(status, StatusCode::OK);
            let result: Value = serde_json::from_str(
                json(&body)["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            if name == "list_failure_history" {
                assert_eq!(result["entries"][0]["id"], 3);
                assert_eq!(
                    result["entries"][0]["verification_job_refs"][0]["caller_readable"],
                    false
                );
            } else {
                assert_eq!(result["saved"], true);
                assert_eq!(
                    result["checkpoint_warning"].is_string(),
                    args.get("note").is_some()
                );
            }
        }
    }

    #[tokio::test]
    async fn mcp_route_serves_native_replays_fallback_and_handles_verification_jobs() {
        let app = build_router(
            state_with(&RouteGroup::ALL)
                .with_mcp_service(Some(Arc::new(StubMcp {
                    scoped_forward: false,
                })))
                .with_fallback(Some(Arc::new(EchoFallback))),
        );

        // GET /mcp -> 405 Method Not Allowed with Allow: POST.
        let (status, headers, _) = call(app.clone(), request("/mcp")).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(header_text(&headers, "allow"), "POST");

        // Anonymous POST /mcp -> 401; verifier -> 403.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/mcp",
                None,
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/mcp",
                Some("verifier"),
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Native JSON-RPC reply & notification acceptance.
        let (status, headers, body) = call(
            app.clone(),
            post_json(
                "/mcp",
                Some("pm_inst_slot1"),
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "x-proofmesh-version"), HOST_VERSION);
        assert_eq!(json(&body)["result"]["native"], true);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/mcp",
                Some("member"),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(body.is_empty());

        // Per-tool FallbackPython replays the exact buffered JSON body to Python.
        let cold_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "list_exploration", "arguments": {"task_id": "T-1"}}
        });
        let (status, _, body) = call(
            app.clone(),
            post_json("/mcp", Some("member"), cold_req.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed = json(&body);
        assert_eq!(echoed["path"], "/mcp");
        assert_eq!(echoed["auth"], "Bearer member");
        assert_eq!(
            serde_json::from_str::<Value>(echoed["body"].as_str().expect("body")).expect("json"),
            cold_req
        );

        // `pmx_*` research delegation bypasses straight to Python fallback with body intact.
        let (status, _, body) = call(
            app.clone(),
            post_json("/mcp", Some("pmx_secret_scope"), cold_req.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(json(&body)["auth"], "Bearer pmx_secret_scope");

        // Invalid JSON on POST /mcp returns JSON-RPC -32700 Parse error.
        let bad_json = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::AUTHORIZATION, "Bearer member")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{not-json"))
            .expect("req");
        let (status, _, body) = call(app.clone(), bad_json).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&body)["error"]["code"], -32700);

        // REST verification-jobs enqueue (202 + Location) & poll (200), invalid id (404).
        let (status, headers, body) = call(
            app.clone(),
            post_json(
                "/api/verification-jobs",
                Some("pm_inst_slot1"),
                json!({"operation": "verify_draft", "node_id": "N-1", "proof_body": "trivial"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            header_text(&headers, "location"),
            "/api/verification-jobs/vj_0123456789abcdef0123456789abcdef"
        );
        assert_eq!(json(&body)["status"], "QUEUED");

        let (status, _, body) = call(
            app.clone(),
            request_with_token(
                "/api/verification-jobs/vj_0123456789abcdef0123456789abcdef",
                "pm_inst_slot1",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["job_id"], "vj_0123456789abcdef0123456789abcdef");

        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/verification-jobs/not-a-valid-id", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // `pmx_*` is forbidden on REST verification-jobs.
        let (status, _, _) = call(
            app,
            post_json(
                "/api/verification-jobs",
                Some("pmx_secret_scope"),
                json!({"operation": "verify_draft"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn exploration_policy_requires_fallback_before_any_native_update() {
        let app = build_router(
            state_with(&[RouteGroup::Planner]).with_planner_service(Some(Arc::new(StubPlanner))),
        );
        let path = "/api/tasks/T-1/policy";
        for changes in [
            json!({"exploration_enabled": true}),
            json!({"exploration_enabled": false, "priority": 42}),
            json!({"exploration_active_limit": 8}),
            json!({"exploration_draft_limit": 0}),
        ] {
            let (status, _, body) =
                call(app.clone(), post_json(path, Some("named-planner"), changes)).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
            assert_eq!(json(&body)["error"], "exploration_policy_unsupported");
        }
        let (status, _, _) = call(
            app.clone(),
            post_json(path, Some("member"), json!({"exploration_enabled":true})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, body) = call(
            app,
            post_json(
                path,
                Some("named-planner"),
                json!({"priority":42, "exploration_enabled":null}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["priority"], 42);
    }

    #[tokio::test]
    async fn planner_and_extended_read_routes_coexist_with_tasks_and_fallback() {
        let app = build_router(
            state_with(&RouteGroup::ALL)
                .with_planner_service(Some(Arc::new(StubPlanner)))
                .with_fallback(Some(Arc::new(EchoFallback))),
        );

        // GET /api/notices & GET /api/tasks/{task_id} served natively.
        let (status, _, body) =
            call(app.clone(), request_with_token("/api/notices", "member")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["audience"], "agent");

        let (status, _, body) =
            call(app.clone(), request_with_token("/api/tasks/T-1", "member")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["task_id"], "T-1");

        // GET /api/tasks and POST /api/tasks coexist cleanly on the same path.
        let (status, _, _) = call(app.clone(), request_with_token("/api/tasks", "member")).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/tasks",
                Some("member"),
                json!({"module_name": "Conjectures.Test.Demo", "frozen_statement": "theorem t : True"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks",
                Some("planner"),
                json!({
                    "task_id": "T-new",
                    "module_name": "Conjectures.Test.Demo",
                    "frozen_statement": "theorem t : True"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(json(&body)["task_id"], "T-new");

        // Decomposed task creation with `child_specs` replays to Python fallback.
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks",
                Some("planner"),
                json!({
                    "module_name": "Conjectures.Test.Demo",
                    "frozen_statement": "theorem t : True",
                    "child_specs": [{"node_id": "c1", "statement": "theorem c1 : True"}],
                    "glue_proof": "exact c1"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(json(&body)["path"], "/api/tasks");

        // Task policy update strips internal pause tag & sets `catalogue_paused`.
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/policy",
                Some("planner"),
                json!({"priority": 42, "tags": ["goldbach"]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["priority"], 42);
        assert_eq!(json(&body)["catalogue_paused"], false);

        // Mixed policy updates must be forwarded intact, including false and zero.
        let changes =
            json!({"exploration_enabled": false, "exploration_draft_limit": 0, "priority": 42});
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/policy",
                Some("named-planner"),
                changes.clone(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed = json(&body);
        assert_eq!(echoed["auth"], "Bearer named-planner");
        assert_eq!(json(echoed["body"].as_str().unwrap().as_bytes()), changes);

        // Node mutations enforce task ownership (404 on wrong task_id, 200 on match).
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/tasks/WRONG/nodes/N-1/guidance",
                Some("planner"),
                json!({"guidance": "try simp"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/nodes/N-1/guidance",
                Some("planner"),
                json!({"guidance": "try simp"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["planner_guidance"], "try simp");

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/nodes/N-1/routing",
                Some("planner"),
                json!({"difficulty": "hard", "min_tier": "A", "preferred_tier": ""}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["difficulty"], "hard");
        assert_eq!(json(&body)["min_tier"], "A");
        assert!(json(&body)["preferred_tier"].is_null());

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/nodes/N-1/release",
                Some("planner"),
                json!({"reason": "stuck"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["released"], true);

        // Goldbach catalogue endpoints admit admin, Host token, and named planner; reject prover.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/catalogue/L-test",
                Some("member"),
                json!({"catalogue_paused": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/catalogue/L-test",
                Some("named-planner"),
                json!({"catalogue_paused": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["catalogue_paused"], true);

        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/admin/goldbach/catalogue/L-test",
                Some("planner"),
                json!({"catalogue_paused": true, "priority": 5}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["catalogue_paused"], true);
        assert_eq!(json(&body)["tags"], json!([]));

        // Non-Goldbach task ID returns 404 on catalogue policy route.
        let (status, _, _) = call(
            app,
            post_json(
                "/api/admin/goldbach/catalogue/not-a-gap",
                Some("admin"),
                json!({"catalogue_paused": false}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn catalogue_policy_preserves_caller_planner_actor_role() {
        struct RecordingPlanner {
            recorded: Arc<std::sync::Mutex<Vec<pm_domain::PlannerActor>>>,
        }

        #[async_trait::async_trait]
        impl PlannerControlService for RecordingPlanner {
            fn default_backend(&self) -> &str {
                StubPlanner.default_backend()
            }

            async fn authenticate(
                &self,
                credentials: Credentials<'_>,
                now: f64,
            ) -> Result<AuthContext, DomainError> {
                match credentials {
                    Credentials::Bearer("instance-planner") => {
                        let mut auth = context(Some("PlanInst"), "planner");
                        auth.instance_enabled = Some(true);
                        Ok(auth)
                    }
                    _ => StubPlanner.authenticate(credentials, now).await,
                }
            }

            async fn goldbach_catalogue(
                &self,
            ) -> Result<pm_domain::GoldbachCatalogue, DomainError> {
                StubPlanner.goldbach_catalogue().await
            }

            async fn goldbach_plan(&self) -> Result<Value, DomainError> {
                StubPlanner.goldbach_plan().await
            }

            async fn goldbach_gap(
                &self,
                gap: &str,
                submit_format: Option<&str>,
            ) -> Result<Value, DomainError> {
                StubPlanner.goldbach_gap(gap, submit_format).await
            }

            async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError> {
                StubPlanner.goldbach_report(body).await
            }

            async fn goldbach_certificate(
                &self,
                task_id: &str,
                download: bool,
                viewer: &pm_domain::CertificateViewer,
            ) -> Result<Value, DomainError> {
                StubPlanner
                    .goldbach_certificate(task_id, download, viewer)
                    .await
            }

            async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError> {
                StubPlanner.goldbach_credits(task_id).await
            }

            async fn create_task(
                &self,
                actor: &pm_domain::PlannerActor,
                input: pm_domain::CreateTaskInput,
            ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
                StubPlanner.create_task(actor, input).await
            }

            async fn update_task_policy(
                &self,
                actor: &pm_domain::PlannerActor,
                input: pm_domain::UpdateTaskPolicyInput,
            ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
                self.recorded.lock().unwrap().push(actor.clone());
                StubPlanner.update_task_policy(actor, input).await
            }

            async fn verify_node_in_task(
                &self,
                task_id: &str,
                node_id: &str,
            ) -> Result<(), DomainError> {
                StubPlanner.verify_node_in_task(task_id, node_id).await
            }

            async fn set_node_guidance(
                &self,
                actor: &pm_domain::PlannerActor,
                node_id: &str,
                guidance: &str,
            ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
                StubPlanner
                    .set_node_guidance(actor, node_id, guidance)
                    .await
            }

            async fn set_node_routing(
                &self,
                actor: &pm_domain::PlannerActor,
                input: pm_domain::SetNodeRoutingInput,
            ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
                StubPlanner.set_node_routing(actor, input).await
            }

            async fn force_release_node(
                &self,
                actor: &pm_domain::PlannerActor,
                node_id: &str,
                reason: &str,
                now: f64,
            ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
                StubPlanner
                    .force_release_node(actor, node_id, reason, now)
                    .await
            }
        }

        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = build_router(
            state_with(&RouteGroup::ALL).with_planner_service(Some(Arc::new(RecordingPlanner {
                recorded: Arc::clone(&recorded),
            }))),
        );

        for token in ["member", "instance-planner"] {
            let (status, _, _) = call(
                app.clone(),
                post_json(
                    "/api/admin/goldbach/catalogue/L-test",
                    Some(token),
                    json!({"catalogue_paused": true}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert!(recorded.lock().unwrap().is_empty());

        for token in ["named-planner", "planner", "admin"] {
            let (status, _, _) = call(
                app.clone(),
                post_json(
                    "/api/admin/goldbach/catalogue/L-test",
                    Some(token),
                    json!({"catalogue_paused": true}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        let actors = recorded.lock().unwrap().clone();
        assert_eq!(
            actors,
            vec![
                pm_domain::PlannerActor {
                    role: "planner".to_string(),
                    member_id: Some("PlanA".to_string()),
                },
                pm_domain::PlannerActor {
                    role: "planner".to_string(),
                    member_id: None,
                },
                pm_domain::PlannerActor {
                    role: "admin".to_string(),
                    member_id: Some("Ops".to_string()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn invite_rate_limit_is_shared_across_requests_and_scoped_by_peer() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let app = build_router(state_with(&[RouteGroup::Invites]));
        let request = |ip: &str| {
            let mut request = post_json("/api/invites/redeem", None, json!({}));
            request
                .extensions_mut()
                .insert(ConnectInfo(ip.parse::<SocketAddr>().unwrap()));
            request
        };
        for _ in 0..20 {
            let (status, _, _) = call(app.clone(), request("192.0.2.1:1000")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let (status, _, _) = call(app.clone(), request("192.0.2.1:2000")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let (status, _, _) = call(app, request("192.0.2.2:2000")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn phase_four_routes_default_to_fallback_and_enforce_opt_in_and_rbac() {
        // Default Phase 1 route set forwards Phase 4 endpoints to fallback.
        let default_app = build_router(state().with_fallback(Some(Arc::new(StubFallback))));
        let post_redeem = Request::builder()
            .method("POST")
            .uri("/api/invites/redeem")
            .body(Body::from("{}"))
            .unwrap();
        let (status, _, _) = call(default_app, post_redeem).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);

        // Opting in enables Phase 4 routes natively with RBAC & validation.
        let phase4_routes: BTreeSet<RouteGroup> = RouteGroup::PHASE_FOUR.into_iter().collect();
        let phase4_state = state().with_routes(phase4_routes);
        assert!(phase4_state.serves_natively(&axum::http::Method::POST, "/api/invites/redeem"));
        assert!(phase4_state.serves_natively(&axum::http::Method::GET, "/api/me/agents"));
        assert!(phase4_state.serves_natively(&axum::http::Method::POST, "/api/admin/maintenance"));
        assert!(!phase4_state.serves_natively(&axum::http::Method::GET, "/api/invites/redeem"));

        for path in [
            "/api/admin/invites/a/b/revoke",
            "/api/admin/tokens/a/b/trust",
            "/api/admin/tokens//revoke",
        ] {
            assert!(!phase4_state.serves_natively(&axum::http::Method::POST, path));
        }
        assert!(
            phase4_state.serves_natively(&axum::http::Method::POST, "/api/admin/tokens/a/trust")
        );

        let promotion = "/api/admin/github/promote-verifier";
        assert!(phase4_state.serves_natively(&axum::http::Method::POST, promotion));
        assert!(!phase4_state.serves_natively(&axum::http::Method::GET, promotion));
        let app = build_router(phase4_state);
        let (status, _, _) =
            call(app.clone(), post_json(promotion, Some("member"), json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let invalid = json!({
            "github_id": 7,
            "member_id": "test",
            "expected_roles": ["draft_verifier"],
            "roles": ["admin"]
        });
        let (status, _, _) =
            call(app.clone(), post_json(promotion, Some("planner"), invalid)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Malformed JSON on POST /api/invites/redeem -> 400
        let bad_json = Request::builder()
            .method("POST")
            .uri("/api/invites/redeem")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{not-json"))
            .unwrap();
        let (status, _, _) = call(app.clone(), bad_json).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let missing_type = Request::builder()
            .method("POST")
            .uri("/api/invites/redeem")
            .body(Body::from("{}"))
            .unwrap();
        let (status, _, _) = call(app.clone(), missing_type).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let oversized = post_json(
            "/api/invites/redeem",
            None,
            json!({"code": "x".repeat(4096)}),
        );
        let (status, _, _) = call(app.clone(), oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/tokens", "planner"),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE); // Host token reaches the unwired service.
        let (status, _, _) = call(
            app.clone(),
            post_json(
                "/api/me/agents/disconnect",
                Some("member"),
                json!({"unexpected": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Non-admin member calling /api/admin/maintenance -> 403
        let non_admin = Request::builder()
            .method("POST")
            .uri("/api/admin/maintenance")
            .header(header::AUTHORIZATION, "Bearer member")
            .body(Body::from(r#"{"enabled":true}"#))
            .unwrap();
        let (status, _, _) = call(app.clone(), non_admin).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Missing bearer on /api/me/agents/heartbeat -> 401
        let no_auth = Request::builder()
            .method("POST")
            .uri("/api/me/agents/heartbeat")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = call(app, no_auth).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // -------------------------------------------------------------------------
    // GitHub device flow (#416 E)
    // -------------------------------------------------------------------------

    fn device_post(uri: &str, payload: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .expect("request")
    }

    fn device_post_auth(uri: &str, payload: Value, token: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(payload.to_string()))
            .expect("request")
    }

    /// Configurable device-flow stub mirroring the Python wire shapes; the
    /// activate method reproduces the service's setup-prefix gate so the
    /// router-level 403 stays testable without storage.
    struct StubDeviceFlow {
        account_expired: bool,
        activate_calls: Mutex<Vec<(String, usize)>>,
        poll_codes: Mutex<Vec<String>>,
    }

    impl StubDeviceFlow {
        fn ok() -> Self {
            Self {
                account_expired: false,
                activate_calls: Mutex::new(Vec::new()),
                poll_codes: Mutex::new(Vec::new()),
            }
        }
        fn account_expired() -> Self {
            Self {
                account_expired: true,
                ..Self::ok()
            }
        }
    }

    #[async_trait::async_trait]
    impl DeviceFlowControlService for StubDeviceFlow {
        async fn device_start(&self) -> Result<DeviceStartOutcome, DomainError> {
            Ok(DeviceStartOutcome {
                device_code: "dev-code".into(),
                user_code: "ABCD-1234".into(),
                expires_in: 900,
                interval: 5,
            })
        }
        async fn device_poll(
            &self,
            device_code: &str,
            _now: f64,
        ) -> Result<DevicePollOutcome, DomainError> {
            self.poll_codes
                .lock()
                .unwrap()
                .push(device_code.to_string());
            Ok(DevicePollOutcome::Approved {
                setup_token: "pm_setup_test".into(),
                device_token_version: 1,
            })
        }
        async fn device_activate(
            &self,
            bearer: &str,
            devices: Vec<DeviceActivateSpec>,
            _now: f64,
        ) -> Result<BTreeMap<String, IssuedDevice>, DomainError> {
            self.activate_calls
                .lock()
                .unwrap()
                .push((bearer.to_string(), devices.len()));
            if !bearer.starts_with("pm_setup_") {
                return Err(DomainError::Forbidden("device sign-in required".into()));
            }
            let mut issued = BTreeMap::new();
            for spec in &devices {
                issued.insert(
                    spec.role.clone(),
                    IssuedDevice {
                        token: format!("pm_device_{}", spec.role),
                        member_id: "Ada".into(),
                        role: spec.role.clone(),
                    },
                );
            }
            Ok(issued)
        }
        async fn github_account(
            &self,
            _bearer: &str,
            body: Value,
            _now: f64,
        ) -> Result<GitHubAccountRead, DomainError> {
            if self.account_expired {
                return Err(DomainError::Forbidden("GitHub session expired".into()));
            }
            if body != json!({}) {
                return Err(DomainError::BadRequest(
                    "GitHub account already bound".into(),
                ));
            }
            Ok(GitHubAccountRead {
                work: pm_domain::empty_github_work(),
                verifier_history: vec![],
                verifier_mode: "remote".into(),
                github_id: 42,
                login: "octo".into(),
                member_id: Some("Ada".into()),
                roles: vec!["prover".into()],
                pending: None,
                devices: vec![],
            })
        }
    }

    fn device_flow_state(flow: Arc<dyn DeviceFlowControlService>) -> AppState {
        state_with(&[RouteGroup::GitHubDevice]).with_device_flow_service(flow)
    }

    #[tokio::test]
    async fn device_flow_full_chain_matches_the_python_wire() {
        let flow = Arc::new(StubDeviceFlow::ok());
        let app = build_router(device_flow_state(flow.clone()));

        // device/start: anonymous 200 with the four GitHub fields.
        let (status, _, body) = call(
            app.clone(),
            device_post("/auth/github/device/start", json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["device_code"], "dev-code");
        assert_eq!(payload["user_code"], "ABCD-1234");
        assert_eq!(payload["expires_in"], 900);
        assert_eq!(payload["interval"], 5);

        // device/poll: approved with the one-time setup bearer.
        let (status, _, body) = call(
            app.clone(),
            device_post(
                "/auth/github/device/poll",
                json!({"device_code": "dev-code"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["status"], "approved");
        assert_eq!(payload["setup_token"], "pm_setup_test");
        assert_eq!(payload["device_token_version"], 1);
        assert_eq!(
            *flow.poll_codes.lock().unwrap(),
            vec!["dev-code".to_string()]
        );

        // device/activate single form: 201 answering issued[role] directly.
        let (status, _, body) = call(
            app.clone(),
            device_post_auth(
                "/auth/github/device/activate",
                json!({"role": "prover", "name": "laptop"}),
                "pm_setup_test",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let payload = json(&body);
        assert_eq!(payload["token"], "pm_device_prover");
        assert_eq!(payload["member_id"], "Ada");
        assert_eq!(payload["role"], "prover");

        // device/activate batch form: 201 answering the whole issued map.
        let (status, _, body) = call(
            app.clone(),
            device_post_auth(
                "/auth/github/device/activate",
                json!({"devices": [{"role": "prover", "name": "laptop"}]}),
                "pm_setup_test",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let payload = json(&body);
        assert_eq!(payload["prover"]["token"], "pm_device_prover");
        assert_eq!(payload["prover"]["member_id"], "Ada");

        // account read segment: 200 with the session view.
        let (status, _, body) = call(
            app,
            device_post_auth("/auth/github/account", json!({}), "pm_setup_test"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["github_id"], 42);
        assert_eq!(payload["login"], "octo");
        assert_eq!(payload["member_id"], "Ada");
        assert_eq!(payload["roles"], json!(["prover"]));
    }

    #[tokio::test]
    async fn device_routes_share_the_invite_rate_limit() {
        let flow = Arc::new(StubDeviceFlow::ok());
        let app = build_router(device_flow_state(flow));
        // The gate allows 20 attempts per 60s per IP (old server.py:1039);
        // the 21st call must answer 429 with the Python error body.
        let mut status = StatusCode::OK;
        let mut body = Vec::new();
        for _ in 0..21 {
            let (next, _, payload) = call(
                app.clone(),
                device_post("/auth/github/device/start", json!({})),
            )
            .await;
            status = next;
            body = payload;
        }
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            json(&body)["error"],
            "too many invite attempts; try again later"
        );
    }

    #[tokio::test]
    async fn device_activate_without_setup_bearer_is_403() {
        let flow = Arc::new(StubDeviceFlow::ok());
        let app = build_router(device_flow_state(flow));
        let (status, _, body) = call(
            app,
            device_post(
                "/auth/github/device/activate",
                json!({"role": "prover", "name": "laptop"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json(&body)["error"], "device sign-in required");
    }

    #[tokio::test]
    async fn account_read_with_expired_session_is_403() {
        let flow = Arc::new(StubDeviceFlow::account_expired());
        let app = build_router(device_flow_state(flow));
        let (status, _, body) = call(
            app,
            device_post_auth("/auth/github/account", json!({}), "pm_setup_expired"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json(&body)["error"], "GitHub session expired");
    }

    #[tokio::test]
    async fn device_account_never_forwards_registration_or_legacy_binding() {
        let app = build_router(
            device_flow_state(Arc::new(StubDeviceFlow::ok()))
                .with_fallback(Some(Arc::new(EchoFallback))),
        );
        for input in [
            json!({"member_id":"Ada","code":"sample","roles":["prover"]}),
            json!({"token":"test-only"}),
        ] {
            let (status, _, body) = call(
                app.clone(),
                device_post_auth("/auth/github/account", input.clone(), "pm_setup_test"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(json(&body)["error"], "GitHub account already bound");
        }
        let (status, _, body) = call(
            app,
            device_post_auth("/auth/github/account", json!({}), "pm_setup_test"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["member_id"], "Ada");
    }

    #[tokio::test]
    async fn device_account_rejects_unavailable_actions_and_bad_poll_payloads() {
        let flow = Arc::new(StubDeviceFlow::ok());
        let app = build_router(device_flow_state(flow));

        // Setup sessions cannot revoke devices.
        let (status, _, body) = call(
            app.clone(),
            device_post_auth(
                "/auth/github/account",
                json!({"revoke_device": 1}),
                "pm_setup_test",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&body)["error"], "GitHub account already bound");
        // poll without a string device_code fails like the Python string().
        let (status, _, body) = call(
            app.clone(),
            device_post("/auth/github/device/poll", json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            json(&body)["error"],
            "invalid device_code (maximum 512 bytes)"
        );
    }

    #[tokio::test]
    async fn device_flow_group_gates_serves_natively() {
        let on = state_with(&[RouteGroup::GitHubDevice]);
        for path in [
            "/auth/github/device/start",
            "/auth/github/device/poll",
            "/auth/github/device/activate",
            "/auth/github/account",
        ] {
            assert!(
                on.serves_natively(&axum::http::Method::POST, path),
                "{path}"
            );
        }
        assert!(on.serves_natively(&axum::http::Method::GET, "/auth/github/account"));
        let off = state_with(&[RouteGroup::Runtime]);
        assert!(off.serves_natively(&axum::http::Method::POST, "/auth/github/account"));
        assert!(!off.serves_natively(&axum::http::Method::POST, "/auth/github/device/start"));
        // Unwired service answers 503 instead of pretending to work.
        let app = build_router(state_with(&[RouteGroup::GitHubDevice]));
        let (status, _, body) =
            call(app, device_post("/auth/github/device/start", json!({}))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json(&body)["error"], "GitHub device flow is not wired");
    }

    #[tokio::test]
    async fn research_projects_route_is_task_authorized_and_reports_binding_state() {
        let app = build_router(state_with(&[RouteGroup::Tasks]));
        let (status, _, _) = call(app.clone(), request("/api/research/projects")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _, body) =
            call(app, request_with_token("/api/research/projects", "member")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["read_only"], true);
        assert_eq!(payload["projects"][0]["project_id"], "parity-725");
        assert_eq!(payload["projects"][0]["binding_status"], "pending");
        assert!(payload["projects"][0]["claimable_count"].is_null());

        let custom = pm_service::research_projects::ResearchProjectCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "projects": [{
                    "project_id": "pilot",
                    "display_name": "Pilot",
                    "status": "active",
                    "version": "v1",
                    "summary": "two isolated tasks",
                    "directions": [{"id": "A", "label": "A", "description": "d"}],
                    "maintainers": [],
                    "cost_hint": "",
                    "acceptance": [],
                    "recent_results": [],
                    "task_bindings": [
                        {"task_id": "t1", "authorization_source": "internal-approval-secret-42", "allowed_work_types": ["exploration"], "max_concurrent": 1},
                        {"task_id": "t2", "authorization_source": "approved", "allowed_work_types": ["proof"], "max_concurrent": 1}
                    ]
                }]
            })
            .to_string(),
        )
        .expect("valid catalog");
        let app =
            build_router(state_with(&[RouteGroup::Tasks]).with_research_projects(Arc::new(custom)));
        let (status, _, body) =
            call(app, request_with_token("/api/research/projects", "member")).await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["projects"][0]["binding_status"], "configured");
        assert_eq!(
            payload["projects"][0]["task_bindings"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            payload["projects"][0]["task_bindings"][0]["authorization_source"],
            "redacted"
        );
        assert!(!payload.to_string().contains("internal-approval-secret-42"));
    }

    mod closeout_tests;
}
