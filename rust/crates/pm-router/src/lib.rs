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

pub use error::ApiError;
pub use extract::{
    bearer_token, cookie_value, credentials, etag_matches, if_none_match, now_seconds, parse_pairs,
    query_value, query_value_first, session_cookie, weak_etag,
};
pub use fallback::{proxy, FallbackHandler};
pub use routes::endpoint_directory;
pub use service::{AccountControlService, ReadService, UnwiredAccountControlService};

use std::collections::BTreeSet;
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
    /// Phase 4 opt-in: `/api/admin/{invites,tokens,notices,maintenance}`.
    AdminControl,
}

impl RouteGroup {
    /// Default Phase 1 read route groups enabled when `PROOFMESH_RUST_ROUTES` is unset.
    pub const ALL: [Self; 6] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
    ];

    /// Phase 4 opt-in control-plane route groups (enabled explicitly via `PROOFMESH_RUST_ROUTES`).
    pub const PHASE_FOUR: [Self; 3] = [Self::Invites, Self::ProverAgents, Self::AdminControl];

    /// Path owned by this route group.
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
pub const WIRED_GROUPS: [RouteGroup; 6] = RouteGroup::ALL;

/// Shared router state holding the service boundary and proxy configuration.
#[derive(Clone)]
pub struct AppState {
    service: Arc<dyn ReadService>,
    account_service: Arc<dyn AccountControlService>,
    fallback: Option<Arc<dyn FallbackHandler>>,
    routes: BTreeSet<RouteGroup>,
    timeout: Duration,
    fallback_timeout: Option<Duration>,
    flags: RuntimeFlags,
    host_started_at: Option<f64>,
    online_window_seconds: f64,
}

impl AppState {
    pub fn new(service: Arc<dyn ReadService>) -> Self {
        Self {
            service,
            account_service: Arc::new(UnwiredAccountControlService),
            fallback: None,
            routes: RouteGroup::ALL.into_iter().collect(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            fallback_timeout: None,
            flags: RuntimeFlags::default(),
            host_started_at: None,
            online_window_seconds: DEFAULT_ONLINE_WINDOW_SECONDS,
        }
    }

    /// Attaches the Phase 4 account/admin service boundary.
    pub fn with_account_service(mut self, account_service: Arc<dyn AccountControlService>) -> Self {
        self.account_service = account_service;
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
    pub fn serves_natively(&self, method: &axum::http::Method, path: &str) -> bool {
        if (method == axum::http::Method::GET || method == axum::http::Method::HEAD)
            && RouteGroup::ALL
                .iter()
                .any(|g| self.routes.contains(g) && g.path() == path)
        {
            return true;
        }
        if self.routes.contains(&RouteGroup::Invites)
            && method == axum::http::Method::POST
            && path == "/api/invites/redeem"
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
            if path == "/api/admin/tokens" && method == axum::http::Method::GET {
                return true;
            }
            if method == axum::http::Method::POST
                && (matches!(
                    path,
                    "/api/admin/notices" | "/api/admin/notices/revoke" | "/api/admin/maintenance"
                ) || (path.starts_with("/api/admin/invites/") && path.ends_with("/revoke"))
                    || (path.starts_with("/api/admin/tokens/")
                        && (path.ends_with("/revoke") || path.ends_with("/trust"))))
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

/// Builds the router for the configured route set.
pub fn build_router(state: AppState) -> Router {
    let routes = state.routes().clone();
    let mut app = Router::new();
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
        app = app.route(
            RouteGroup::ClusterLive.path(),
            read_route!(routes::live::cluster_live),
        );
    }
    if routes.contains(&RouteGroup::ModelsTiers) {
        app = app.route(
            RouteGroup::ModelsTiers.path(),
            read_route!(routes::live::models_tiers),
        );
    }
    if routes.contains(&RouteGroup::SiteNotices) {
        app = app.route(
            RouteGroup::SiteNotices.path(),
            read_route!(routes::live::site_notices),
        );
    }
    if routes.contains(&RouteGroup::Tasks) {
        app = app.route(
            RouteGroup::Tasks.path(),
            read_route!(routes::tasks::handler),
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
            .route("/api/admin/invites", any(routes::account::admin_invites))
            .route(
                "/api/admin/invites/{invite_id}/revoke",
                any(routes::account::admin_invite_revoke),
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
    use super::*;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use axum::response::Response;
    use http_body_util::BodyExt;
    use pm_domain::{
        DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery, HOST_VERSION, SERVICE_NAME,
    };
    use pm_service::auth::{AuthContext, Credentials, ReadRoute};
    use pm_service::live::LiveSnapshot;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;
    use tower::ServiceExt;

    struct StubService {
        runtime_result: Result<RuntimeInfo, DomainError>,
        live_error: Option<DomainError>,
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
                Credentials::Bearer("verifier") => context(Some("Vera"), "draft_verifier"),
                Credentials::Bearer("planner") => context(None, "planner"),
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
        ) -> Result<LiveSnapshot, DomainError> {
            if let Some(error) = &self.live_error {
                return Err(error.clone());
            }
            let payload = json!({
                "runtime": {"service": SERVICE_NAME},
                "online": {"total_nodes": 0},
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
        });
        AppState::new(service)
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
            "application/json"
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

        let conditional = Request::builder()
            .uri("/api/cluster/live?public=1")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("request");
        let (status, headers, body) = call(app.clone(), conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_text(&headers, "etag"), etag);

        let (status, _, _) = call(app, request("/api/cluster/live?public=0")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn cluster_live_view_follows_identity_not_the_query() {
        let app = build_router(state_with(&[RouteGroup::ClusterLive]));

        // A prover without `?public=0` must still receive the private view.
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/cluster/live", "member"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], false);

        // Verifier-only members get the redacted snapshot, like Python.
        let (status, _, body) = call(
            app.clone(),
            request_with_token("/api/cluster/live", "verifier"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], true);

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
        let app = build_router(state());
        for group in WIRED_GROUPS {
            let (status, _, _) = call(app.clone(), request(group.path())).await;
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
        ];
        for (group, key) in expected {
            assert_eq!(
                group.path(),
                endpoints[key].as_str().expect("endpoint path")
            );
        }
        for group in RouteGroup::ALL {
            assert_eq!(RouteGroup::parse(group.as_str()).expect("parse"), group);
        }
        assert!(RouteGroup::parse("unknown").is_err());
    }

    #[test]
    fn default_state_serves_every_wired_route() {
        let routes: BTreeSet<RouteGroup> = state().routes().clone();
        assert_eq!(routes, RouteGroup::ALL.into_iter().collect());
        assert_eq!(state().timeout(), std::time::Duration::from_secs(30));
        assert!((state().online_window_seconds() - 300.0).abs() < f64::EPSILON);
        assert!(state().fallback().is_none());
    }

    #[test]
    fn native_and_forwarded_paths_match_the_routing_table() {
        let full = state();
        for group in RouteGroup::ALL {
            assert!(
                full.serves_natively(&axum::http::Method::GET, group.path()),
                "{} should be native",
                group.as_str()
            );
            assert!(full.serves_natively(&axum::http::Method::HEAD, group.path()));
            assert!(!full.serves_natively(&axum::http::Method::POST, group.path()));
        }
        assert!(!full.serves_natively(&axum::http::Method::GET, "/mcp"));
        assert!(!full.serves_natively(&axum::http::Method::GET, "/api/unknown"));

        // Dropping a route hands its path to the proxy.
        let narrowed = state().with_routes([RouteGroup::Health].into_iter().collect());
        assert!(narrowed.serves_natively(&axum::http::Method::GET, "/api/health"));
        assert!(!narrowed.serves_natively(&axum::http::Method::GET, "/api/tasks"));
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

        let app = build_router(phase4_state);

        // Malformed JSON on POST /api/invites/redeem -> 400
        let bad_json = Request::builder()
            .method("POST")
            .uri("/api/invites/redeem")
            .body(Body::from("{not-json"))
            .unwrap();
        let (status, _, _) = call(app.clone(), bad_json).await;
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
}
