//! HTTP/MCP router layer (`pm-router`) for the ProofMesh Rust Host.
//!
//! Strictly forbidden from depending on `pm-data` or database drivers; every
//! request flows through `pm_service::HostService`.
//!
//! Phase 1 takes over a configurable set of read routes and forwards everything
//! else to the existing Python Host, so the Rust entry point can be rolled out
//! one route group at a time and rolled back by configuration alone.

mod error;
mod extract;
mod fallback;
mod middleware;
mod routes;

pub use error::ApiError;
pub use extract::{
    bearer_token, cookie_value, etag_matches, if_none_match, reject_query, weak_etag,
};
pub use fallback::Upstream;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::middleware::from_fn_with_state;
use axum::routing::{any, get};
use axum::Router;
use pm_service::HostService;

/// Deadline applied to every request unless the host overrides it.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest request body the fallback proxy buffers before answering `413`.
pub const DEFAULT_MAX_REQUEST_BODY: usize = 16 * 1024 * 1024;

/// Route groups that have a real handler in this build.
///
/// Single source of truth shared by `build_router` and the `pm-host`
/// configuration check, so a group cannot be "declared but unwired".
pub const WIRED_GROUPS: [RouteGroup; 1] = [RouteGroup::Runtime];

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
}

impl RouteGroup {
    /// Every group named by the Phase 1 routing table.
    pub const ALL: [Self; 6] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
    ];

    /// Path owned by this route group.
    pub fn path(self) -> &'static str {
        match self {
            Self::Health => "/api/health",
            Self::Runtime => "/api/runtime",
            Self::ClusterLive => "/api/cluster/live",
            Self::ModelsTiers => "/api/models/tiers",
            Self::SiteNotices => "/api/site-notices",
            Self::Tasks => "/api/tasks",
        }
    }

    /// Configuration token for this route group.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Runtime => "runtime",
            Self::ClusterLive => "cluster-live",
            Self::ModelsTiers => "models-tiers",
            Self::SiteNotices => "site-notices",
            Self::Tasks => "tasks",
        }
    }

    /// Parses a configuration token.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "health" => Ok(Self::Health),
            "runtime" => Ok(Self::Runtime),
            "cluster-live" => Ok(Self::ClusterLive),
            "models-tiers" => Ok(Self::ModelsTiers),
            "site-notices" => Ok(Self::SiteNotices),
            "tasks" => Ok(Self::Tasks),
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

/// Shared router state holding trait-object service handles and proxy config.
#[derive(Clone)]
pub struct AppState {
    host: Arc<dyn HostService>,
    upstream: Option<Arc<Upstream>>,
    takeover: BTreeSet<RouteGroup>,
    timeout: Duration,
    max_body: usize,
    runtime_flags: RuntimeFlags,
}

impl AppState {
    pub fn new(host: Arc<dyn HostService>) -> Self {
        Self {
            host,
            upstream: None,
            takeover: [RouteGroup::Runtime].into_iter().collect(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            max_body: DEFAULT_MAX_REQUEST_BODY,
            runtime_flags: RuntimeFlags::default(),
        }
    }

    /// Routes un-taken-over requests to the upstream Python Host.
    pub fn with_upstream(mut self, upstream: Option<Upstream>) -> Self {
        self.upstream = upstream.map(Arc::new);
        self
    }

    /// Replaces the set of route groups the Rust Host serves itself.
    pub fn with_takeover(mut self, takeover: BTreeSet<RouteGroup>) -> Self {
        self.takeover = takeover;
        self
    }

    /// Overrides the per-request deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the fallback request-body limit.
    pub fn with_max_body(mut self, max_body: usize) -> Self {
        self.max_body = max_body;
        self
    }

    /// Supplies the flags the Python Host derives from its configuration.
    pub fn with_runtime_flags(mut self, flags: RuntimeFlags) -> Self {
        self.runtime_flags = flags;
        self
    }

    pub fn host(&self) -> &dyn HostService {
        self.host.as_ref()
    }

    pub fn upstream(&self) -> Option<&Upstream> {
        self.upstream.as_deref()
    }

    pub fn takeover(&self) -> &BTreeSet<RouteGroup> {
        &self.takeover
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn max_body(&self) -> usize {
        self.max_body
    }

    pub fn runtime_flags(&self) -> &RuntimeFlags {
        &self.runtime_flags
    }
}

/// Builds the router for the configured takeover set.
///
/// Only `runtime` has a handler in Phase 1. Any other declared group fails
/// closed with `501` instead of silently forwarding to the Python Host, so a
/// mistyped takeover configuration is visible immediately.
pub fn build_router(state: AppState) -> Router {
    let takeover = state.takeover().clone();
    let mut app = Router::new();
    if takeover.contains(&RouteGroup::Runtime) {
        app = app.route(RouteGroup::Runtime.path(), get(routes::runtime));
    }
    for group in takeover
        .iter()
        .filter(|group| !WIRED_GROUPS.contains(*group))
    {
        app = app.route(group.path(), any(routes::not_implemented));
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
        DomainError, HealthStatus, RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME,
    };
    use tower::ServiceExt;

    struct StubService {
        runtime_result: Result<RuntimeInfo, DomainError>,
        db_wired: bool,
    }

    impl HostService for StubService {
        fn health(&self) -> HealthStatus {
            let mut health = HealthStatus::skeleton();
            health.db_wired = self.db_wired;
            health
        }

        fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
            self.runtime_result.clone()
        }
    }

    fn wired_info() -> RuntimeInfo {
        wired_info_with(HOST_VERSION)
    }

    fn wired_info_with(version: &str) -> RuntimeInfo {
        RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: version.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        }
    }

    fn state_with(takeover: &[RouteGroup], upstream: Option<&str>) -> AppState {
        state_with_runtime(takeover, upstream, Ok(wired_info()), true)
    }

    fn state_with_runtime(
        takeover: &[RouteGroup],
        upstream: Option<&str>,
        runtime_result: Result<RuntimeInfo, DomainError>,
        db_wired: bool,
    ) -> AppState {
        let service: Arc<dyn HostService> = Arc::new(StubService {
            runtime_result,
            db_wired,
        });
        let state = AppState::new(service).with_takeover(takeover.iter().copied().collect());
        match upstream {
            Some(url) => state.with_upstream(Some(Upstream::parse(url).expect("upstream"))),
            None => state.with_upstream(None),
        }
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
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

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).expect("json payload")
    }

    fn header_text(headers: &HeaderMap, name: &str) -> String {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    async fn spawn_upstream() -> String {
        let app = Router::new().fallback(|request: axum::extract::Request| async move {
            let method = request.method().to_string();
            let uri = request.uri().clone();
            let headers = request.headers().clone();
            let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .expect("upstream body");
            let payload = serde_json::json!({
                "method": method,
                "path": uri.path(),
                "query": uri.query().unwrap_or_default(),
                "body": String::from_utf8_lossy(&bytes),
                "host": header_text(&headers, "host"),
                "transfer_encoding": header_text(&headers, "transfer-encoding"),
                "probe": header_text(&headers, "x-probe"),
            });
            Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-upstream", "python")
                .header("set-cookie", "a=1")
                .header("set-cookie", "b=2")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .expect("upstream response")
        });
        spawn(app).await
    }

    async fn spawn_slow_upstream() -> String {
        let app = Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from("late"))
                .expect("slow response")
        });
        spawn(app).await
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn closed_upstream() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        format!("http://{addr}")
    }

    async fn etag_of(app: Router) -> String {
        let (_, headers, _) = call(app, request("/api/runtime")).await;
        headers
            .get(header::ETAG)
            .expect("etag")
            .to_str()
            .expect("etag text")
            .to_string()
    }

    fn assert_security_headers(headers: &HeaderMap) {
        assert_eq!(header_text(headers, "x-content-type-options"), "nosniff");
        assert_eq!(header_text(headers, "referrer-policy"), "no-referrer");
        assert_eq!(header_text(headers, "x-frame-options"), "DENY");
        assert!(!header_text(headers, "x-request-id").is_empty());
    }

    #[tokio::test]
    async fn runtime_serves_the_full_python_payload_with_etag_and_304() {
        let app = build_router(state_with(&[RouteGroup::Runtime], None));
        let (status, headers, body) = call(app.clone(), request("/api/runtime")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-cache");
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
        assert_eq!(payload["github_login"], false);
        assert_eq!(payload["metacognition"], false);
        assert_eq!(payload["client_artifacts_hosted"], false);
        assert_eq!(payload["endpoints"]["runtime"], "/api/runtime");
        assert_eq!(payload["endpoints"]["live"], "/api/cluster/live");
        assert_eq!(payload["endpoints"]["leaderboard"], "/api/leaderboard");
        assert_eq!(payload["endpoints"]["models_tiers"], "/api/models/tiers");
        assert_eq!(payload["endpoints"]["mcp"], "/mcp");
        assert_eq!(payload["endpoints"]["metrics"], "/metrics");
        assert_eq!(
            payload["endpoints"]["auth_github_device_activate"],
            "/auth/github/device/activate"
        );

        let etag = headers
            .get(header::ETAG)
            .expect("etag")
            .to_str()
            .expect("etag text")
            .to_string();
        assert!(etag.starts_with("W/\""));

        let conditional = Request::builder()
            .uri("/api/runtime")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("request");
        let (status, headers, body) = call(app, conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(headers.get(header::ETAG).unwrap().to_str().unwrap(), etag);
    }

    #[tokio::test]
    async fn runtime_flags_are_projected() {
        let state = state_with(&[RouteGroup::Runtime], None).with_runtime_flags(RuntimeFlags {
            metacognition: true,
            client_artifacts_hosted: true,
        });
        let (_, _, body) = call(build_router(state), request("/api/runtime")).await;
        let payload = json(&body);
        assert_eq!(payload["metacognition"], true);
        assert_eq!(payload["client_artifacts_hosted"], true);
    }

    #[tokio::test]
    async fn runtime_etag_follows_the_payload() {
        let first = etag_of(build_router(state_with_runtime(
            &[RouteGroup::Runtime],
            None,
            Ok(wired_info_with("2.14.0")),
            true,
        )))
        .await;
        let second = etag_of(build_router(state_with_runtime(
            &[RouteGroup::Runtime],
            None,
            Ok(wired_info_with("9.9.9")),
            true,
        )))
        .await;
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn health_is_not_taken_over_by_phase_one() {
        let app = build_router(state_with(&[RouteGroup::Runtime], None));
        let (status, _, body) = call(app, request("/api/health")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn runtime_ignores_unexpected_query_parameters_like_the_python_host() {
        let app = build_router(state_with(&[RouteGroup::Runtime], None));
        let (status, _, body) = call(app, request("/api/runtime?v=build-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["service"], SERVICE_NAME);
    }

    #[tokio::test]
    async fn service_errors_map_to_accurate_status_codes() {
        let cases = [
            (
                DomainError::BadRequest("bad".into()),
                StatusCode::BAD_REQUEST,
            ),
            (
                DomainError::Unauthorized("unauth".into()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                DomainError::Forbidden("forbid".into()),
                StatusCode::FORBIDDEN,
            ),
            (
                DomainError::NotFound("missing".into()),
                StatusCode::NOT_FOUND,
            ),
            (
                DomainError::Conflict("conflict".into()),
                StatusCode::CONFLICT,
            ),
            (
                DomainError::ServiceUnavailable("unwired".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DomainError::Internal("boom".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (error, expected) in cases {
            let app = build_router(state_with_runtime(
                &[RouteGroup::Runtime],
                None,
                Err(error.clone()),
                true,
            ));
            let (status, _, body) = call(app, request("/api/runtime")).await;
            assert_eq!(status, expected);
            assert_eq!(json(&body)["error"], error.to_string());
        }
    }

    #[tokio::test]
    async fn responses_carry_security_headers_and_request_ids() {
        let app = build_router(state_with(&[RouteGroup::Runtime], None));
        let echoed = Request::builder()
            .uri("/api/runtime")
            .header("x-request-id", "abc-123")
            .body(Body::empty())
            .expect("request");
        let (_, headers, _) = call(app.clone(), echoed).await;
        assert_eq!(header_text(&headers, "x-request-id"), "abc-123");
        assert_security_headers(&headers);

        let (_, generated, _) = call(app.clone(), request("/api/runtime")).await;
        assert!(header_text(&generated, "x-request-id").starts_with("pm-"));

        let invalid = Request::builder()
            .uri("/api/runtime")
            .header("x-request-id", "bad value with spaces")
            .body(Body::empty())
            .expect("request");
        let (_, headers, _) = call(app.clone(), invalid).await;
        let id = header_text(&headers, "x-request-id");
        assert!(
            id.starts_with("pm-"),
            "unsafe request id must be replaced: {id}"
        );

        let (_, headers, _) = call(app, request("/api/tasks")).await;
        assert_security_headers(&headers);
    }

    #[tokio::test]
    async fn unhandled_routes_without_an_upstream_answer_404() {
        let app = build_router(state_with(&[RouteGroup::Runtime], None));
        let (status, _, body) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn fallback_forwards_method_query_body_and_safe_headers() {
        let upstream = spawn_upstream().await;
        let app = build_router(state_with(&[RouteGroup::Runtime], Some(&upstream)));
        let post = Request::builder()
            .method("POST")
            .uri("/api/tasks?ready=1")
            .header("content-type", "application/json")
            .header("x-probe", "keep")
            .header("host", "attacker.example")
            .header("transfer-encoding", "chunked")
            .body(Body::from(r#"{"a":1}"#))
            .expect("request");
        let (status, headers, body) = call(app, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(header_text(&headers, "x-upstream"), "python");
        assert_security_headers(&headers);
        let payload = json(&body);
        assert_eq!(payload["method"], "POST");
        assert_eq!(payload["path"], "/api/tasks");
        assert_eq!(payload["query"], "ready=1");
        assert_eq!(payload["body"], r#"{"a":1}"#);
        assert_eq!(payload["probe"], "keep");
        assert_ne!(payload["host"], "attacker.example");
        assert_eq!(payload["transfer_encoding"], "");
    }

    #[tokio::test]
    async fn fallback_does_not_follow_upstream_redirects() {
        let upstream = spawn_redirecting_upstream().await;
        let app = build_router(state_with(&[RouteGroup::Runtime], Some(&upstream)));
        let (status, headers, _) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(header_text(&headers, "location"), "/somewhere-else");
    }

    async fn spawn_redirecting_upstream() -> String {
        let app = Router::new().fallback(|| async {
            Response::builder()
                .status(StatusCode::FOUND)
                .header("location", "/somewhere-else")
                .body(Body::empty())
                .expect("redirect response")
        });
        spawn(app).await
    }

    #[tokio::test]
    async fn fallback_keeps_multi_value_response_headers() {
        let upstream = spawn_upstream().await;
        let app = build_router(state_with(&[RouteGroup::Runtime], Some(&upstream)));
        let (_, headers, _) = call(app, request("/api/tasks")).await;
        let cookies: Vec<String> = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(cookies, vec!["a=1".to_string(), "b=2".to_string()]);
    }

    #[tokio::test]
    async fn fallback_rejects_oversized_request_bodies() {
        let upstream = spawn_upstream().await;
        let state = state_with(&[RouteGroup::Runtime], Some(&upstream)).with_max_body(4);
        let app = build_router(state);
        let post = Request::builder()
            .method("POST")
            .uri("/api/tasks")
            .body(Body::from("12345"))
            .expect("request");
        let (status, _, body) = call(app, post).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(json(&body)["error"], "request_body_too_large");
    }

    #[tokio::test]
    async fn fallback_reports_unreachable_upstreams() {
        let upstream = closed_upstream().await;
        let app = build_router(state_with(&[RouteGroup::Runtime], Some(&upstream)));
        let (status, _, body) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(json(&body)["error"], "upstream_unreachable");
    }

    #[tokio::test]
    async fn fallback_times_out_slow_upstreams() {
        let upstream = spawn_slow_upstream().await;
        let state = state_with(&[RouteGroup::Runtime], Some(&upstream))
            .with_timeout(Duration::from_millis(50));
        let (status, _, body) = call(build_router(state), request("/api/tasks")).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(json(&body)["error"], "upstream_timeout");
    }

    #[tokio::test]
    async fn declared_group_without_a_handler_answers_501_even_with_an_upstream() {
        let upstream = spawn_upstream().await;
        let app = build_router(state_with(&[RouteGroup::Tasks], Some(&upstream)));
        let (status, _, body) = call(app, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(json(&body)["error"], "route_group_not_wired");
    }

    #[tokio::test]
    async fn declared_group_without_a_handler_rejects_every_method() {
        let app = build_router(state_with(&[RouteGroup::Tasks], None));
        let post = Request::builder()
            .method("POST")
            .uri("/api/tasks")
            .body(Body::empty())
            .expect("request");
        assert_eq!(call(app, post).await.0, StatusCode::NOT_IMPLEMENTED);
    }

    #[test]
    fn route_group_paths_match_the_public_endpoint_directory() {
        let endpoints = routes::endpoint_directory();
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
    }

    #[test]
    fn route_group_tokens_round_trip() {
        for group in RouteGroup::ALL {
            assert_eq!(RouteGroup::parse(group.as_str()).expect("parse"), group);
            assert_eq!(group.to_string(), group.as_str());
        }
        assert!(RouteGroup::parse("unknown").is_err());
    }

    #[test]
    fn default_state_takes_over_runtime_only() {
        let service: Arc<dyn HostService> = Arc::new(StubService {
            runtime_result: Ok(wired_info()),
            db_wired: true,
        });
        let state = AppState::new(service);
        assert_eq!(
            state.takeover().iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::Runtime]
        );
        assert_eq!(state.timeout(), DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(state.max_body(), DEFAULT_MAX_REQUEST_BODY);
        assert_eq!(*state.runtime_flags(), RuntimeFlags::default());
        assert!(state.upstream().is_none());
    }
}
