//! HTTP read router (`pm-router`) for ProofMesh Rust Host.
//!
//! The crate depends only on `pm-service`/`pm-domain` abstractions. It does not
//! depend on repositories, `pm-data`, a SQL driver, or an HTTP client. Requests
//! not selected for Rust handling are handed to the injected [`Fallback`].

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use pm_domain::DomainError;
use pm_service::{auth::ReadRoute, PhaseOneReadService};
use serde::Serialize;
use serde_json::Value;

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
    keys: BTreeSet<RouteKey>,
}

impl RouteSelection {
    /// Parse exact comma-separated route keys. Empty input or `none` disables all routes.
    pub fn from_config(raw: &str) -> Result<Self, DomainError> {
        let mut keys = BTreeSet::new();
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
            keys: BTreeSet::new(),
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

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

/// Uniform `DomainError` HTTP response.
#[derive(Debug)]
pub struct ApiError(pub DomainError);
impl From<DomainError> for ApiError {
    fn from(e: DomainError) -> Self {
        Self(e)
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            DomainError::BadRequest(_) => StatusCode::BAD_REQUEST,
            DomainError::UnprocessableEntity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            DomainError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            DomainError::Forbidden(_) => StatusCode::FORBIDDEN,
            DomainError::NotFound(_) => StatusCode::NOT_FOUND,
            DomainError::Conflict(_) => StatusCode::CONFLICT,
            DomainError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            DomainError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let mut response = (
            status,
            Json(ErrorBody {
                error: self.0.to_string(),
            }),
        )
            .into_response();
        secure_headers(response.headers_mut());
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// Build the Phase 1 router using the supplied route whitelist and fallback.
pub fn build_router_with_options(state: AppState, options: RouterOptions) -> Router {
    let state = AppState {
        service: state.service,
        options,
    };
    Router::new().fallback(dispatch).with_state(state)
}

/// Build all six Phase 1 GET routes with default options and no fallback.
pub fn build_router(state: AppState) -> Router {
    build_router_with_options(state.clone(), state.options)
}

async fn dispatch(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
) -> Response {
    let route = if request.method() != Method::GET {
        None
    } else {
        match request.uri().path() {
            "/api/health" => Some(RouteKey::Health),
            "/api/runtime" => Some(RouteKey::Runtime),
            "/api/cluster/live" => Some(RouteKey::Live),
            "/api/models/tiers" => Some(RouteKey::Tiers),
            "/api/site-notices" => Some(RouteKey::Notices),
            "/api/tasks" => Some(RouteKey::Tasks),
            _ => None,
        }
    };
    let Some(key) = route.filter(|k| state.options.routes.contains(*k)) else {
        return fallback_or_404(state.options.fallback.as_ref(), request).await;
    };
    let query = request.uri().query().unwrap_or("").to_owned();
    let headers = request.headers().clone();
    let mut response = match handle(&state, key, &query, &headers).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    };
    secure_headers(response.headers_mut());
    response
}

async fn fallback_or_404(fallback: Option<&Arc<dyn Fallback>>, request: Request<Body>) -> Response {
    if let Some(fallback) = fallback {
        fallback.call(request).await
    } else {
        ApiError(DomainError::NotFound("not found".into())).into_response()
    }
}

async fn handle(
    state: &AppState,
    key: RouteKey,
    query: &str,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let params = parse_query(query)?;
    let now = now_seconds();
    let bearer = credentials(headers, state.options.github_cookie_auth);
    let route = match key {
        RouteKey::Health => ReadRoute::Health,
        RouteKey::Runtime => ReadRoute::Runtime,
        RouteKey::Live => {
            if one(&params, "public")?.unwrap_or("1") == "0" {
                ReadRoute::PrivateLive
            } else {
                ReadRoute::PublicLive
            }
        }
        RouteKey::Tiers => ReadRoute::ModelTiers,
        RouteKey::Notices => ReadRoute::SiteNotices,
        RouteKey::Tasks => ReadRoute::Tasks,
        RouteKey::None => unreachable!(),
    };
    let auth = state
        .service
        .authorize(bearer.as_deref(), route, now)
        .await?;
    let body = match key {
        RouteKey::Health => {
            ensure_only(&params, &[])?;
            state.service.health_for(&auth).await?
        }
        RouteKey::Runtime => {
            ensure_only(&params, &[])?;
            serde_json::to_value(state.service.runtime()?)
                .map_err(|e| DomainError::Internal(e.to_string()))?
        }
        RouteKey::Live => {
            ensure_only(&params, &["public"])?;
            let public_raw = one(&params, "public")?.unwrap_or("1");
            let public = match public_raw {
                "0" => false,
                "1" => true,
                _ => return Err(DomainError::BadRequest("public must be 0 or 1".into()).into()),
            };
            let snapshot = state
                .service
                .cluster_live(
                    &auth,
                    now,
                    public,
                    state.options.host_started_at,
                    state.options.online_window_seconds,
                )
                .await?;
            return Ok(snapshot_response(snapshot.payload, snapshot.etag, headers));
        }
        RouteKey::Tiers => {
            ensure_only(&params, &["model_id"])?;
            state
                .service
                .model_tiers_for(&auth, one(&params, "model_id")?)
                .map_err(ApiError::from)?
        }
        RouteKey::Notices => {
            ensure_only(&params, &["after_id", "unread"])?;
            let after_id = one(&params, "after_id")?;
            if let Some(value) = after_id {
                if value.parse::<u64>().is_err() {
                    return Err(DomainError::BadRequest("invalid cursor".into()).into());
                }
            }
            let unread = one(&params, "unread")?;
            if unread.is_some_and(|v| !matches!(v, "0" | "1")) {
                return Err(DomainError::BadRequest("unread must be 0 or 1".into()).into());
            }
            state
                .service
                .site_notices(&auth, now, after_id, unread)
                .await?
        }
        RouteKey::Tasks => {
            let pairs = params
                .iter()
                .flat_map(|(k, values)| values.iter().map(move |v| (k.as_str(), v.as_str())));
            let query = pm_service::workbench::TaskQuery::parse(pairs)?;
            Value::Array(state.service.list_tasks(&auth, now, query).await?)
        }
        RouteKey::None => unreachable!(),
    };
    Ok(json_response(StatusCode::OK, body))
}

fn parse_query(raw: &str) -> Result<Vec<(String, Vec<String>)>, ApiError> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for pair in raw.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(k)?;
        let value = decode(v)?;
        if let Some((_, values)) = out.iter_mut().find(|(existing, _)| existing == &key) {
            values.push(value);
        } else {
            out.push((key, vec![value]));
        }
    }
    Ok(out)
}
fn decode(input: &str) -> Result<String, ApiError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                let (Some(hi), Some(lo)) = (hi, lo) else {
                    return Err(DomainError::BadRequest("invalid query encoding".into()).into());
                };
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'%' => return Err(DomainError::BadRequest("invalid query encoding".into()).into()),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| DomainError::BadRequest("invalid query encoding".into()).into())
}
fn ensure_only(params: &[(String, Vec<String>)], allowed: &[&str]) -> Result<(), ApiError> {
    if params
        .iter()
        .any(|(key, _)| !allowed.contains(&key.as_str()))
    {
        return Err(DomainError::BadRequest("invalid query".into()).into());
    }
    Ok(())
}
fn one<'a>(params: &'a [(String, Vec<String>)], key: &str) -> Result<Option<&'a str>, ApiError> {
    let Some((_, values)) = params.iter().find(|(name, _)| name == key) else {
        return Ok(None);
    };
    if values.len() != 1 {
        return Err(DomainError::BadRequest(format!("{key} must appear once")).into());
    }
    Ok(Some(&values[0]))
}
fn credentials(headers: &HeaderMap, github_cookie_auth: bool) -> Option<String> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let raw = value.to_str().ok()?;
        return raw
            .strip_prefix("Bearer ")
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
    }
    if !github_cookie_auth {
        return None;
    }
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for item in cookie.split(';') {
        if let Some((name, value)) = item.trim().split_once('=') {
            let value = value.trim();
            if name.trim() == "__Host-proofmesh_session" && valid_web_token(value) {
                return Some(value.to_owned());
            }
        }
    }
    None
}
fn valid_web_token(s: &str) -> bool {
    s.strip_prefix("pm_web_").is_some_and(|v| {
        v.len() == 43
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}
fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}
fn snapshot_response(body: Value, etag: String, headers: &HeaderMap) -> Response {
    let mut response = if matches_etag(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        json_response(StatusCode::OK, body)
    };
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}
fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    let opaque = etag.strip_prefix("W/").unwrap_or(etag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .any(|h| {
            h.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == opaque
            })
        })
}
fn secure_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
    use pm_service::auth::{AuthContext, ReadRoute};
    use tower::ServiceExt;

    #[derive(Clone)]
    struct Stub;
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
                public_dashboard: true,
                auth_required: true,
                github_login: true,
                endpoints: RuntimeEndpoints::default(),
            })
        }
        async fn cluster_live(
            &self,
            _: &AuthContext,
            _: f64,
            _: bool,
            _: Option<f64>,
            _: f64,
        ) -> Result<pm_service::live::LiveSnapshot, DomainError> {
            Ok(pm_service::live::LiveSnapshot {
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
            query: pm_service::workbench::TaskQuery,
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
        build_router_with_options(AppState::new(Arc::new(Stub)), options)
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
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
            assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
            let _ = body_json(resp).await;
        }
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
        let app = build_router(AppState::new(Arc::new(Stub)));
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
                Some("__Host-proofmesh_session=pm_web_abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ"),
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
            (
                StatusCode::IM_A_TEAPOT,
                Json(request.uri().path().to_owned()),
            )
                .into_response()
        }
    }
    #[tokio::test]
    async fn disabled_and_unknown_routes_are_passed_through() {
        let options = RouterOptions {
            routes: RouteSelection::from_config("runtime").unwrap(),
            fallback: Some(Arc::new(MarkerFallback)),
            ..Default::default()
        };
        let app = build_router_with_options(AppState::new(Arc::new(Stub)), options);
        for path in ["/api/health", "/unknown"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::IM_A_TEAPOT);
            assert_eq!(body_json(resp).await, path);
        }
        assert!(RouteSelection::from_config("health,health").is_err());
        assert!(RouteSelection::from_config("none,tasks").is_err());
        assert_eq!(
            RouteSelection::from_config("none").unwrap(),
            RouteSelection::none()
        );
    }
}
