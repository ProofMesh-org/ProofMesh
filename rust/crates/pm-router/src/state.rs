use super::*;

/// Shared router state holding the service boundaries and proxy configuration.
#[derive(Clone)]
pub struct AppState {
    pub(super) service: Arc<dyn ReadService>,
    pub(super) projects: Option<Arc<dyn pm_service::projects::ProjectApi>>,
    pub(super) account_service: Arc<dyn AccountControlService>,
    pub(super) device_flow: Arc<dyn DeviceFlowControlService>,
    pub(super) trust_proxy_hops: usize,
    pub(super) invite_attempts: Arc<std::sync::Mutex<routes::account::InviteAttempts>>,
    pub(super) metrics: Option<Arc<dyn MetricsService>>,
    pub(super) verifier: Option<Arc<dyn VerifierControlService>>,
    pub(super) mcp: Option<Arc<dyn McpControlService>>,
    pub(super) planner: Option<Arc<dyn PlannerControlService>>,
    pub(super) settings: Option<Arc<dyn SettingsControlService>>,
    pub(super) traffic: Arc<traffic::Traffic>,
    pub(super) telemetry: Arc<RouterTelemetry>,
    pub(super) fallback: Option<Arc<dyn FallbackHandler>>,
    pub(super) routes: BTreeSet<RouteGroup>,
    pub(super) timeout: Duration,
    pub(super) fallback_timeout: Option<Duration>,
    pub(super) flags: RuntimeFlags,
    pub(super) host_started_at: Option<f64>,
    pub(super) online_window_seconds: f64,
    pub(super) web: Option<Arc<dyn pm_service::account::web::WebFlow>>,
    pub(super) oauth: Arc<OAuthManager>,
    /// Single-flight flag for `POST /api/patrol/run`, scoped to this state
    /// (#687 review: never a process-global static).
    pub(super) patrol_run_in_flight: Arc<AtomicBool>,
    /// Short-TTL cache for the emergency `host_maintenance` switch (#806).
    pub(super) maintenance_gate: Arc<middleware::MaintenanceGate>,
    /// Serializes admin maintenance writes with their cache update so two
    /// concurrent toggles cannot leave the cache disagreeing with the
    /// database in this process (#806 review).
    pub(super) maintenance_admin_lock: Arc<tokio::sync::Mutex<()>>,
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
            projects: None,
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
            maintenance_gate: Arc::new(middleware::MaintenanceGate::new()),
            maintenance_admin_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn with_projects(
        mut self,
        projects: Option<Arc<dyn pm_service::projects::ProjectApi>>,
    ) -> Self {
        self.projects = projects;
        self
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

    /// Refresh the maintenance gate immediately after an admin toggle (#806).
    pub(crate) fn remember_maintenance(&self, enabled: bool) {
        self.maintenance_gate.store(enabled);
    }

    /// Serializes an admin maintenance write with its cache update; held from
    /// before the database call until after `remember_maintenance`.
    pub(crate) async fn lock_maintenance_admin(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.maintenance_admin_lock.lock().await
    }

    /// Effective `host_maintenance` state for a request whose deadline is
    /// `deadline` (captured at request start). A cache-miss probe shares the
    /// request's remaining budget and coalesces concurrent refreshes; a probe
    /// timeout or error keeps a previously confirmed `enabled=true` in force.
    pub(crate) async fn host_maintenance_enabled(&self, deadline: std::time::Instant) -> bool {
        if let Some(enabled) = self.maintenance_gate.cached() {
            return enabled;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return self.maintenance_gate.fallback_value();
        }
        // Coalesce concurrent misses: one probe per refresh; waiters re-check
        // the cache after the holder releases the refresh guard.
        let _refresh = match tokio::time::timeout(remaining, self.maintenance_gate.refresh_guard())
            .await
        {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!(target: "proofmesh.api", "host_maintenance refresh wait timed out");
                return self.maintenance_gate.fallback_value();
            }
        };
        if let Some(enabled) = self.maintenance_gate.cached() {
            return enabled;
        }
        // Capture the generation after acquiring the refresh guard: a slow
        // probe must not overwrite an admin toggle that lands while it awaits.
        let generation = self.maintenance_gate.generation();
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return self.maintenance_gate.fallback_value();
        }
        match tokio::time::timeout(remaining, self.account_service.maintenance_enabled()).await {
            Ok(Ok(enabled)) => self.maintenance_gate.store_probe(generation, enabled),
            Ok(Err(err)) => {
                tracing::warn!(target: "proofmesh.api", error = %err, "host_maintenance probe failed");
                // A confirmed emergency stop stays in force through DB
                // outages; only a successful read of `false` or an admin
                // toggle may reopen the station.
                self.maintenance_gate
                    .probe_failed(generation)
                    .unwrap_or(false)
            }
            Err(_) => {
                tracing::warn!(target: "proofmesh.api", "host_maintenance probe timed out");
                self.maintenance_gate
                    .probe_failed(generation)
                    .unwrap_or(false)
            }
        }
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
    /// Mirrors [`build_router`]. Reserved project paths use a local handler
    /// even when disabled so project requests never reach the legacy proxy.
    pub fn serves_natively(&self, method: &axum::http::Method, path: &str) -> bool {
        if path == RouteGroup::Projects.path() || path.starts_with("/api/v4/projects/") {
            return true;
        }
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
