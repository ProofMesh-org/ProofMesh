//! HTTP read router (`pm-router`) for ProofMesh Rust Host.
//!
//! The crate depends only on `pm-service`/`pm-domain` abstractions. It does not
//! depend on repositories, `pm-data`, a SQL driver, or an HTTP client. Requests
//! not selected for Rust handling are handed to the injected [`Fallback`].

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{body::Body, http::Request, response::Response, Router};
use pm_domain::DomainError;
use pm_service::PhaseOneReadService;

mod error;
mod extract;
mod middleware;
mod routes;

pub use error::ApiError;

/// Route keys matching the Host's comma-separated whitelist configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteKey {
    Health,
    Runtime,
    Live,
    Tiers,
    Notices,
    Tasks,
    None,
}

impl RouteKey {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Runtime => "runtime",
            Self::Live => "live",
            Self::Tiers => "tiers",
            Self::Notices => "notices",
            Self::Tasks => "tasks",
            Self::None => "none",
        }
    }
}

/// Immutable route whitelist. The `none` key selects no Rust-owned route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSelection {
    keys: std::collections::BTreeSet<RouteKey>,
}

impl RouteSelection {
    /// Parse exact comma-separated route keys. Empty input or `none` disables all routes.
    pub fn from_config(raw: &str) -> Result<Self, DomainError> {
        let mut keys = std::collections::BTreeSet::new();
        if raw.trim().is_empty() {
            return Ok(Self { keys });
        }
        for item in raw.split(',').map(str::trim) {
            let key = match item {
                "health" => RouteKey::Health,
                "runtime" => RouteKey::Runtime,
                "live" => RouteKey::Live,
                "tiers" => RouteKey::Tiers,
                "notices" => RouteKey::Notices,
                "tasks" => RouteKey::Tasks,
                "none" => RouteKey::None,
                _ => {
                    return Err(DomainError::BadRequest(format!(
                        "unknown Rust route key: {item}"
                    )))
                }
            };
            if !keys.insert(key) {
                return Err(DomainError::BadRequest(format!(
                    "duplicate Rust route key: {item}"
                )));
            }
        }
        if keys.contains(&RouteKey::None) {
            if keys.len() != 1 {
                return Err(DomainError::BadRequest(
                    "none cannot be combined with Rust route keys".into(),
                ));
            }
            return Ok(Self::none());
        }
        Ok(Self { keys })
    }

    pub fn all() -> Self {
        Self {
            keys: [
                RouteKey::Health,
                RouteKey::Runtime,
                RouteKey::Live,
                RouteKey::Tiers,
                RouteKey::Notices,
                RouteKey::Tasks,
            ]
            .into_iter()
            .collect(),
        }
    }

    pub fn none() -> Self {
        Self {
            keys: std::collections::BTreeSet::new(),
        }
    }

    pub fn contains(&self, key: RouteKey) -> bool {
        key != RouteKey::None && self.keys.contains(&key)
    }
}

/// Raw request pass-through to a host-owned route implementation.
#[async_trait]
pub trait Fallback: Send + Sync {
    /// Handle a request the Rust route selection does not own.
    async fn call(&self, request: Request<Body>) -> Response;
}

#[derive(Clone)]
pub struct RouterOptions {
    pub routes: RouteSelection,
    pub fallback: Option<Arc<dyn Fallback>>,
    /// Host start time as Unix seconds; used in live snapshots.
    pub host_started_at: Option<f64>,
    /// Online-presence window in seconds.
    pub online_window_seconds: f64,
    /// Maximum time allowed for one Rust-owned Phase 1 service request.
    pub request_timeout: Duration,
    /// Accept the Python `__Host-proofmesh_session` cookie when Host GitHub auth is enabled.
    pub github_cookie_auth: bool,
}

impl Default for RouterOptions {
    fn default() -> Self {
        Self {
            routes: RouteSelection::all(),
            fallback: None,
            host_started_at: None,
            online_window_seconds: 300.0,
            request_timeout: Duration::from_secs(30),
            github_cookie_auth: false,
        }
    }
}

/// Router state exposing service interfaces without leaking repository types.
#[derive(Clone)]
pub struct AppState {
    pub service: Arc<dyn PhaseOneReadService>,
    pub options: RouterOptions,
}

impl AppState {
    pub fn new(service: Arc<dyn PhaseOneReadService>) -> Self {
        Self {
            service,
            options: RouterOptions::default(),
        }
    }

    pub fn with_options(service: Arc<dyn PhaseOneReadService>, options: RouterOptions) -> Self {
        Self { service, options }
    }
}

/// Build the Phase 1 router using the supplied route whitelist and fallback.
pub fn build_router_with_options(state: AppState, options: RouterOptions) -> Router {
    let state = AppState {
        service: state.service,
        options,
    };
    Router::new().fallback(routes::dispatch).with_state(state)
}

/// Build all six Phase 1 GET routes with default options and no fallback.
pub fn build_router(state: AppState) -> Router {
    build_router_with_options(state.clone(), state.options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{header, Request, StatusCode},
        response::IntoResponse,
        Json,
    };
    use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
    use pm_service::{
        auth::{AuthContext, ReadRoute},
        live::LiveSnapshot,
        workbench::TaskQuery,
    };
    use serde_json::Value;
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct Stub {
        slow_health: bool,
        public_seen: Arc<std::sync::Mutex<Option<bool>>>,
    }

    #[async_trait]
    impl PhaseOneReadService for Stub {
        async fn authorize(
            &self,
            bearer: Option<&str>,
            route: ReadRoute,
            _: f64,
        ) -> Result<AuthContext, DomainError> {
            match (bearer, route) {
                (Some(token), ReadRoute::Health) if token.starts_with("pm_web_") => {
                    Ok(AuthContext {
                        primary_role: Some("prover".into()),
                        roles: ["prover".into()].into(),
                        member_id: Some("m1".into()),
                        ..Default::default()
                    })
                }
                (
                    None,
                    ReadRoute::Health
                    | ReadRoute::Runtime
                    | ReadRoute::PrivateLive
                    | ReadRoute::Tasks,
                ) => Err(DomainError::Unauthorized("bearer token required".into())),
                (
                    Some("member"),
                    ReadRoute::Tasks
                    | ReadRoute::PrivateLive
                    | ReadRoute::PublicLive
                    | ReadRoute::Health
                    | ReadRoute::Runtime,
                ) => Ok(AuthContext {
                    primary_role: Some("prover".into()),
                    roles: ["prover".into()].into(),
                    member_id: Some("m1".into()),
                    ..Default::default()
                }),
                (Some("planner"), _) => Ok(AuthContext {
                    primary_role: Some("planner".into()),
                    roles: ["planner".into()].into(),
                    ..Default::default()
                }),
                (Some("invalid"), _) => {
                    Err(DomainError::Unauthorized("bearer token required".into()))
                }
                (Some(_), _) => Err(DomainError::Forbidden("role restricted".into())),
                (None, _) => Ok(AuthContext::default()),
            }
        }

        async fn health_for(&self, _: &AuthContext) -> Result<Value, DomainError> {
            if self.slow_health {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Ok(
                serde_json::json!({"ok":true,"version":HOST_VERSION,"backend":"lean","api_mode":"headless","database_backend":"postgresql","verifier_mode":"local"}),
            )
        }

        fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
            Ok(RuntimeInfo {
                service: SERVICE_NAME.into(),
                version: HOST_VERSION.into(),
                api_mode: "headless".into(),
                database_backend: "postgresql".into(),
                backend: "lean".into(),
                verifier_mode: "local".into(),
                metacognition: false,
                public_dashboard: true,
                auth_required: true,
                github_login: true,
                client_artifacts_hosted: false,
                endpoints: RuntimeEndpoints::default(),
            })
        }

        async fn cluster_live(
            &self,
            _: &AuthContext,
            _: f64,
            public: bool,
            _: Option<f64>,
            _: f64,
        ) -> Result<LiveSnapshot, DomainError> {
            *self.public_seen.lock().unwrap() = Some(public);
            Ok(LiveSnapshot {
                payload: serde_json::json!({"online":true}),
                etag: "W/\"snapshot\"".into(),
            })
        }

        fn model_tiers_for(&self, _: &AuthContext, id: Option<&str>) -> Result<Value, DomainError> {
            if id == Some("bad!") {
                Err(DomainError::BadRequest("invalid model_id".into()))
            } else if id == Some("unprocessable") {
                Err(DomainError::UnprocessableEntity(
                    "model cannot be classified".into(),
                ))
            } else {
                Ok(serde_json::json!({"tiers":[],"model_id":id}))
            }
        }

        async fn site_notices(
            &self,
            _: &AuthContext,
            _: f64,
            after: Option<&str>,
            unread: Option<&str>,
        ) -> Result<Value, DomainError> {
            match after {
                Some("404") => Err(DomainError::NotFound("missing".into())),
                Some("409") => Err(DomainError::Conflict("conflict".into())),
                Some("500") => Err(DomainError::Internal("broken".into())),
                Some("503") => Err(DomainError::ServiceUnavailable("offline".into())),
                _ => Ok(
                    serde_json::json!({"notices":[],"next_cursor":after.unwrap_or("0"),"unread":unread.unwrap_or("0")}),
                ),
            }
        }

        async fn list_tasks(
            &self,
            _: &AuthContext,
            _: f64,
            query: TaskQuery,
        ) -> Result<Vec<Value>, DomainError> {
            if query.managed_only {
                Err(DomainError::Forbidden("planner role required".into()))
            } else {
                Ok(vec![])
            }
        }
    }

    async fn response(uri: &str, auth: Option<&str>, cookie: Option<&str>) -> Response {
        let mut req = Request::builder().uri(uri);
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        let options = RouterOptions {
            github_cookie_auth: cookie.is_some(),
            ..RouterOptions::default()
        };
        build_router_with_options(AppState::new(Arc::new(Stub::default())), options)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn assert_request_id(response: &Response) -> String {
        let request_id = response
            .headers()
            .get("x-request-id")
            .expect("response includes a request id")
            .to_str()
            .expect("request id is visible ASCII")
            .to_owned();
        assert!(request_id.starts_with("pm-"));
        assert!(request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'));
        request_id
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn six_routes_and_security_headers() {
        let cases = [
            ("/api/health", Some("Bearer member")),
            ("/api/runtime", Some("Bearer member")),
            ("/api/cluster/live", None),
            ("/api/models/tiers", None),
            ("/api/site-notices", None),
            ("/api/tasks", Some("Bearer member")),
        ];
        for (uri, auth) in cases {
            let resp = response(uri, auth, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(resp.headers()["x-frame-options"], "DENY");
            assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
            assert!(resp.headers()[header::VARY]
                .to_str()
                .unwrap()
                .contains("Authorization"));
            assert_request_id(&resp);
            if uri.starts_with("/api/cluster/live") {
                assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-cache");
            } else {
                assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
            }
            let _ = body_json(resp).await;
        }
    }

    #[tokio::test]
    async fn private_live_is_authenticated_before_query_validation_and_public_projection_is_anonymous_only(
    ) {
        // An unauthenticated private-live request must be 401 even when the query is invalid.
        assert_eq!(
            response("/api/cluster/live?public=0", None, None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            response("/api/cluster/live?public=2", Some("Bearer member"), None)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        let anonymous = Stub::default();
        let app = build_router(AppState::new(Arc::new(anonymous.clone())));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/cluster/live?public=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*anonymous.public_seen.lock().unwrap(), Some(true));

        let member = Stub::default();
        let app = build_router(AppState::new(Arc::new(member.clone())));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/cluster/live?public=1")
                    .header(header::AUTHORIZATION, "Bearer member")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*member.public_seen.lock().unwrap(), Some(false));
    }

    #[tokio::test]
    async fn bearer_scheme_is_case_insensitive_and_cookie_headers_are_all_scanned() {
        assert_eq!(
            response("/api/health", Some("bearer member"), None)
                .await
                .status(),
            StatusCode::OK
        );
        let mut req = Request::builder()
            .uri("/api/health")
            .header(header::COOKIE, "other=1")
            .header(
                header::COOKIE,
                "__Host-proofmesh_session=pm_web_abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ",
            )
            .body(Body::empty())
            .unwrap();
        req.headers_mut()
            .append(header::COOKIE, axum::http::HeaderValue::from_static("x=y"));
        let app = build_router_with_options(
            AppState::new(Arc::new(Stub::default())),
            RouterOptions {
                github_cookie_auth: true,
                ..RouterOptions::default()
            },
        );
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn auth_query_and_weak_etag_contract() {
        assert_eq!(
            response("/api/health", None, None).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            response("/api/tasks", None, None).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            response("/api/tasks?managed_only=true", Some("Bearer member"), None)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            response("/api/tasks?unknown=1", Some("Bearer member"), None)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            response("/api/models/tiers?model_id=bad%21", None, None)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let response = response("/api/models/tiers?model_id=unprocessable", None, None).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body_json(response).await["error"],
            "model cannot be classified"
        );
        let app = build_router(AppState::new(Arc::new(Stub::default())));
        let req = Request::builder()
            .uri("/api/cluster/live")
            .header(header::IF_NONE_MATCH, "\"other\", W/\"snapshot\"")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers()[header::ETAG], "W/\"snapshot\"");
    }

    #[tokio::test]
    async fn cookie_extracts_only_python_session_cookie_and_errors_map() {
        let resp = response("/api/health", None, Some("other=bad; __Host-proofmesh_session=pm_web_abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            response(
                "/api/health",
                Some("Bearer invalid"),
                Some("__Host-proofmesh_session=pm_web_abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ")
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            response("/api/site-notices?unread=2", None, None)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        for (uri, status) in [
            ("/api/site-notices?after_id=404", StatusCode::NOT_FOUND),
            ("/api/site-notices?after_id=409", StatusCode::CONFLICT),
            (
                "/api/site-notices?after_id=500",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "/api/site-notices?after_id=503",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            assert_eq!(response(uri, None, None).await.status(), status, "{uri}");
        }
        assert_eq!(
            response("/api/tasks?managed_only=true", Some("Bearer planner"), None)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            response(
                "/api/tasks?ready_only=false&ready_only=true",
                Some("Bearer member"),
                None
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }

    struct MarkerFallback;

    #[async_trait]
    impl Fallback for MarkerFallback {
        async fn call(&self, request: Request<Body>) -> Response {
            let request_id = request.headers().get("x-request-id").unwrap().clone();
            let mut response = (
                StatusCode::IM_A_TEAPOT,
                Json(request.uri().path().to_owned()),
            )
                .into_response();
            response.headers_mut().insert("x-request-id", request_id);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("public, max-age=60"),
            );
            response.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                axum::http::HeaderValue::from_static("unsafe"),
            );
            response.headers_mut().insert(
                header::REFERRER_POLICY,
                axum::http::HeaderValue::from_static("unsafe-url"),
            );
            response
        }
    }

    #[tokio::test]
    async fn disabled_and_unknown_routes_are_passed_through() {
        let options = RouterOptions {
            routes: RouteSelection::from_config("runtime").unwrap(),
            fallback: Some(Arc::new(MarkerFallback)),
            ..Default::default()
        };
        let app = build_router_with_options(AppState::new(Arc::new(Stub::default())), options);
        for path in ["/api/health", "/unknown"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::IM_A_TEAPOT);
            assert_request_id(&resp);
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "public, max-age=60");
            assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(body_json(resp).await, path);
        }
        assert!(RouteSelection::from_config("health,health").is_err());
        assert!(RouteSelection::from_config("none,tasks").is_err());
        assert_eq!(
            RouteSelection::from_config("none").unwrap(),
            RouteSelection::none()
        );
    }

    #[tokio::test]
    async fn missing_fallback_returns_safe_503_json() {
        let options = RouterOptions {
            routes: RouteSelection::none(),
            fallback: None,
            ..RouterOptions::default()
        };
        let app = build_router_with_options(AppState::new(Arc::new(Stub::default())), options);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/legacy")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_request_id(&response);
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(
            body_json(response).await["error"],
            "Python Host fallback is not configured"
        );
    }

    #[tokio::test]
    async fn timed_out_phase_one_request_returns_safe_503_json() {
        let options = RouterOptions {
            request_timeout: Duration::from_millis(10),
            ..RouterOptions::default()
        };
        let app = build_router_with_options(
            AppState::new(Arc::new(Stub {
                slow_health: true,
                ..Default::default()
            })),
            options,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::AUTHORIZATION, "Bearer member")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_request_id(&response);
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(
            body_json(response).await["error"],
            "Phase 1 request timed out"
        );
    }
}
