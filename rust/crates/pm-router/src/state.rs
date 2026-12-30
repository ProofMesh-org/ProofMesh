use super::*;

/// Shared router state holding the service boundaries and proxy configuration.
#[derive(Clone)]
pub struct AppState {
    pub(super) service: Arc<dyn ReadService>,
    pub(super) projects: Option<Arc<dyn pm_service::projects::ProjectApi>>,
    pub(super) account_service: Arc<dyn AccountControlService>,
    pub(super) trust_proxy_hops: usize,
    pub(super) invite_attempts: Arc<std::sync::Mutex<routes::account::InviteAttempts>>,
    pub(super) metrics: Option<Arc<dyn MetricsService>>,
    pub(super) mcp: Option<Arc<dyn McpControlService>>,
    pub(super) planner: Option<Arc<dyn PlannerControlService>>,
    pub(super) points: Option<Arc<pm_service::points::PointsRuntime>>,
    pub(super) settings: Option<Arc<dyn SettingsControlService>>,
    pub(super) traffic: Arc<traffic::Traffic>,
    pub(super) telemetry: Arc<RouterTelemetry>,
    pub(super) routes: BTreeSet<RouteGroup>,
    pub(super) timeout: Duration,
    pub(super) flags: RuntimeFlags,
    pub(super) host_started_at: Option<f64>,
    pub(super) online_window_seconds: f64,
    pub(super) web: Option<Arc<dyn pm_service::account::web::WebFlow>>,
    /// Short-TTL cache for the emergency `host_maintenance` switch (#806).
    pub(super) maintenance_gate: Arc<middleware::MaintenanceGate>,
    /// Serializes admin maintenance writes with their cache update so two
    /// concurrent toggles cannot leave the cache disagreeing with the
    /// database in this process (#806 review).
    pub(super) maintenance_admin_lock: Arc<tokio::sync::Mutex<()>>,
    /// Shared secret authenticating loopback `POST /internal/verifiers/quarantine`
    /// notifications from the unified `pm-verifier-server`.
    pub(super) verifier_quarantine_token: Option<String>,
    pub(super) formal_compute: Option<Arc<dyn pm_service::formal_compute::FormalComputeApi>>,
    /// Multi-file Lean 4 Lake merge export and receipt-settlement service.
    pub(super) multi_merge: Option<pm_service::verifier::MultiMergeService>,
}

impl AppState {
    pub fn with_points(mut self, points: Option<Arc<pm_service::points::PointsRuntime>>) -> Self {
        self.points = points;
        self
    }

    pub fn points(&self) -> Option<&Arc<pm_service::points::PointsRuntime>> {
        self.points.as_ref()
    }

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
            invite_attempts: Default::default(),
            trust_proxy_hops: 0,
            metrics: None,
            mcp: None,
            planner: None,
            settings: None,
            points: None,
            traffic: Arc::new(traffic::Traffic::new(TrafficConfig::default())),
            telemetry: Arc::new(RouterTelemetry::new()),
            routes: RouteGroup::PHASE_ONE.into_iter().collect(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            flags: RuntimeFlags::default(),
            host_started_at: None,
            online_window_seconds: DEFAULT_ONLINE_WINDOW_SECONDS,
            web: None,
            maintenance_gate: Arc::new(middleware::MaintenanceGate::new()),
            maintenance_admin_lock: Arc::new(tokio::sync::Mutex::new(())),
            verifier_quarantine_token: None,
            formal_compute: None,
            multi_merge: None,
        }
    }

    pub fn with_verifier_quarantine_token(mut self, token: Option<String>) -> Self {
        self.verifier_quarantine_token = token;
        self
    }

    pub fn verifier_quarantine_token(&self) -> Option<&str> {
        self.verifier_quarantine_token.as_deref()
    }

    pub fn with_formal_compute(
        mut self,
        service: Option<Arc<dyn pm_service::formal_compute::FormalComputeApi>>,
    ) -> Self {
        self.formal_compute = service;
        self
    }

    pub fn with_multi_merge(
        mut self,
        multi_merge: Option<pm_service::verifier::MultiMergeService>,
    ) -> Self {
        self.multi_merge = multi_merge;
        self
    }

    pub fn multi_merge(&self) -> Option<&pm_service::verifier::MultiMergeService> {
        self.multi_merge.as_ref()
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

    /// Wires the Phase 3 MCP JSON-RPC 2.0 and verification-job service.
    pub fn with_mcp_service(mut self, mcp: Option<Arc<dyn McpControlService>>) -> Self {
        self.mcp = mcp;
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

    /// Supplies runtime feature flags configured on the Host.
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

    pub fn metrics(&self) -> Option<&dyn MetricsService> {
        self.metrics.as_deref()
    }

    pub fn mcp(&self) -> Option<&dyn McpControlService> {
        self.mcp.as_deref()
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

    pub fn routes(&self) -> &BTreeSet<RouteGroup> {
        &self.routes
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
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
