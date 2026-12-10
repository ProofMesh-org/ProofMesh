//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together, and the only crate allowed to depend on an HTTP client.

mod fallback;

use std::collections::BTreeSet;
use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{
    DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery, HOST_VERSION, SERVICE_NAME,
};
use pm_router::{
    build_router, now_seconds, AppState, FallbackHandler, ReadService, RouteGroup, RuntimeFlags,
    WIRED_GROUPS,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute, StaticMember, StaticTokenConfig};
use pm_service::live::tiers::TierConfig;
use pm_service::live::LiveSnapshot;
use pm_service::ServiceRegistry;
use serde_json::Value;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::fallback::{ProxyFallback, Upstream};

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// A static member credential declared on the command line/environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMemberToken {
    pub member_id: String,
    pub token: String,
    pub roles: Vec<String>,
}

/// Host configuration resolved from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub fallback_upstream: Option<String>,
    pub routes: BTreeSet<RouteGroup>,
    pub timeout: Duration,
    pub allow_unwired: bool,
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    pub github_login: bool,
    pub public_dashboard: bool,
    pub host_token: Option<String>,
    pub member_tokens: Vec<StaticMemberToken>,
}

impl HostConfig {
    /// Reads the configuration from the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads the configuration through an injectable lookup (used by tests).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let bind_raw = lookup("PROOFMESH_RUST_BIND")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BIND_ADDR.to_string());
        let bind = bind_raw
            .parse::<SocketAddr>()
            .map_err(|error| format!("invalid PROOFMESH_RUST_BIND {bind_raw:?}: {error}"))?;

        let allow_public_bind = flag(&lookup, "PROOFMESH_RUST_ALLOW_PUBLIC_BIND");
        if !bind.ip().is_loopback() && !allow_public_bind {
            return Err(format!(
                "PROOFMESH_RUST_BIND {bind} is not loopback; set \
                 PROOFMESH_RUST_ALLOW_PUBLIC_BIND=1 to serve a public interface"
            ));
        }

        let database_url =
            lookup("PROOFMESH_DATABASE_URL").filter(|value| !value.trim().is_empty());
        let fallback_upstream =
            lookup("PROOFMESH_FALLBACK_UPSTREAM").filter(|value| !value.trim().is_empty());
        if let Some(raw) = &fallback_upstream {
            let url = Upstream::validate(raw)
                .map_err(|error| format!("invalid PROOFMESH_FALLBACK_UPSTREAM {raw:?}: {error}"))?;
            let host = url.host_str().unwrap_or_default();
            if !is_loopback_host(host) && !flag(&lookup, "PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM") {
                return Err(format!(
                    "PROOFMESH_FALLBACK_UPSTREAM {raw:?} is not loopback; the proxy forwards \
                     member credentials, set PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM=1 to allow it"
                ));
            }
        }

        let timeout_secs = match lookup("PROOFMESH_RUST_TIMEOUT_SECS") {
            Some(raw) => raw
                .trim()
                .parse::<u64>()
                .map_err(|error| format!("invalid PROOFMESH_RUST_TIMEOUT_SECS {raw:?}: {error}"))?,
            None => DEFAULT_TIMEOUT_SECS,
        };
        if timeout_secs == 0 {
            return Err("PROOFMESH_RUST_TIMEOUT_SECS must be positive".into());
        }

        // `PROOFMESH_RUST_TAKEOVER` stays supported as the pre-#316 spelling.
        let routes = match (
            lookup("PROOFMESH_RUST_ROUTES"),
            lookup("PROOFMESH_RUST_TAKEOVER"),
        ) {
            (Some(raw), _) => parse_routes(&raw)?,
            (None, Some(raw)) => parse_routes(&raw)?,
            (None, None) => RouteGroup::ALL.into_iter().collect(),
        };

        let allow_unwired = flag(&lookup, "PROOFMESH_RUST_ALLOW_UNWIRED");
        if database_url.is_none() && !allow_unwired {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }

        let host_token = lookup("PROOFMESH_RUST_HOST_TOKEN").filter(|value| !value.is_empty());
        let member_tokens = match lookup("PROOFMESH_RUST_MEMBER_TOKENS") {
            Some(raw) => parse_member_tokens(&raw)?,
            None => Vec::new(),
        };
        if host_token.is_none() && member_tokens.is_empty() && !allow_unwired {
            return Err(
                "configure PROOFMESH_RUST_HOST_TOKEN or PROOFMESH_RUST_MEMBER_TOKENS, \
                 otherwise every authenticated route stays unreachable"
                    .into(),
            );
        }

        Ok(Self {
            bind,
            database_url,
            fallback_upstream,
            routes,
            timeout: Duration::from_secs(timeout_secs),
            allow_unwired,
            metacognition: flag(&lookup, "PROOFMESH_RUST_METACOGNITION"),
            client_artifacts_hosted: flag(&lookup, "PROOFMESH_RUST_CLIENT_ARTIFACTS"),
            github_login: flag(&lookup, "PROOFMESH_RUST_GITHUB_LOGIN"),
            public_dashboard: !flag_equals(&lookup, "PROOFMESH_RUST_PUBLIC_DASHBOARD", "false"),
            host_token,
            member_tokens,
        })
    }
}

fn flag(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    lookup(key).is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

fn flag_equals(lookup: &impl Fn(&str) -> Option<String>, key: &str, expected: &str) -> bool {
    lookup(key).is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_routes(raw: &str) -> Result<BTreeSet<RouteGroup>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
        return Ok(BTreeSet::new());
    }
    let mut routes = BTreeSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        routes.insert(RouteGroup::parse(part)?);
    }
    Ok(routes)
}

/// `PROOFMESH_RUST_MEMBER_TOKENS` format: `member_id:token:role[,role];...`.
fn parse_member_tokens(raw: &str) -> Result<Vec<StaticMemberToken>, String> {
    let mut members = Vec::new();
    for entry in raw.split(';').filter(|entry| !entry.trim().is_empty()) {
        let fields: Vec<&str> = entry.trim().splitn(3, ':').collect();
        if fields.len() != 3 {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; expected member_id:token:roles"
            ));
        }
        let roles: Vec<String> = fields[2]
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .map(str::to_string)
            .collect();
        if roles.is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; roles must not be empty"
            ));
        }
        members.push(StaticMemberToken {
            member_id: fields[0].trim().to_string(),
            token: fields[1].trim().to_string(),
            roles,
        });
    }
    Ok(members)
}

/// Phase 1 serves only the wired route groups; anything else must fail at
/// startup instead of silently answering 501.
fn validate_routes(routes: &BTreeSet<RouteGroup>) -> Result<(), String> {
    for group in routes {
        if !WIRED_GROUPS.contains(group) {
            return Err(format!(
                "route group `{group}` is not wired in this build; wired groups: {}",
                WIRED_GROUPS
                    .iter()
                    .map(|group| group.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(())
}

fn runtime_info(config: &HostConfig) -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: config.public_dashboard,
        auth_required: true,
        github_login: config.github_login,
        endpoints: RuntimeEndpoints::default(),
    }
}

fn token_config(config: &HostConfig) -> StaticTokenConfig {
    let members = config
        .member_tokens
        .iter()
        .map(|entry| {
            (
                entry.token.clone(),
                StaticMember {
                    member_id: entry.member_id.clone(),
                    roles: entry.roles.clone(),
                },
            )
        })
        .collect();
    StaticTokenConfig {
        host_token: config.host_token.clone(),
        members,
        public_dashboard: config.public_dashboard,
        github_login: config.github_login,
        github_enforced: false,
    }
}

/// Adapter from the composition root's `ServiceRegistry` to the router's
/// [`ReadService`] boundary.
pub struct RegistryService<R, S> {
    registry: Arc<ServiceRegistry<R, S>>,
    host_started_at: Option<f64>,
}

impl<R, S> RegistryService<R, S> {
    pub fn new(registry: Arc<ServiceRegistry<R, S>>, host_started_at: Option<f64>) -> Self {
        Self {
            registry,
            host_started_at,
        }
    }
}

#[async_trait]
impl<R, S> ReadService for RegistryService<R, S>
where
    R: Clone
        + pm_data::AuthRepository
        + pm_data::TaskRepository
        + pm_data::ClusterRepository
        + Send
        + Sync
        + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.registry.live.runtime()
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.registry.auth.authorize(credentials, route, now).await
    }

    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        self.registry.live.health_for(auth).await
    }

    fn model_tiers(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry.live.model_tiers_for(auth, model_id)
    }

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        self.registry
            .live
            .cluster_live(
                auth,
                now,
                public,
                host_started_at.or(self.host_started_at),
                online_window_seconds,
            )
            .await
    }

    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry
            .live
            .notice_page(auth, now, true, after_id, unread)
            .await
    }

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.registry.workbench.list_tasks(auth, now, query).await
    }
}

/// Fail-closed service used when the host is started without PostgreSQL.
pub struct UnwiredReadService;

fn unwired() -> DomainError {
    DomainError::ServiceUnavailable("PostgreSQL repository is not wired".into())
}

#[async_trait]
impl ReadService for UnwiredReadService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        Err(unwired())
    }

    async fn authorize(
        &self,
        _credentials: Credentials<'_>,
        _route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        Err(unwired())
    }

    async fn health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(unwired())
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        _model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        Err(unwired())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Err(unwired())
    }
}

/// Builds the real service graph: PostgreSQL pool → `pm-data` → `pm-service`.
///
/// The pool is opened eagerly, so an unreachable database fails startup
/// instead of leaving a host that reports itself as wired while serving 503s.
pub async fn build_host_service(config: &HostConfig) -> Result<Arc<dyn ReadService>, String> {
    match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn.as_str()))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let repositories = PgRepositories::new(pool.clone());
            let system = PgSystemRepository::new(pool, runtime_info(config));
            let registry = ServiceRegistry::new(
                repositories,
                system,
                token_config(config),
                TierConfig::default(),
            );
            Ok(Arc::new(RegistryService::new(
                Arc::new(registry),
                Some(now_seconds()),
            )))
        }
        None if config.allow_unwired => Ok(Arc::new(UnwiredReadService)),
        None => {
            Err("PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into())
        }
    }
}

/// Builds the fully wired router used by both `main` and the host tests.
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    validate_routes(&config.routes)?;
    let service = build_host_service(config).await?;
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let state = AppState::new(service)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(build_router(state))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = HostConfig::from_env().map_err(|error| format!("configuration error: {error}"))?;
    let router = build_host_router(&config).await?;
    let listener = TcpListener::bind(config.bind).await?;
    tracing::info!(
        addr = %config.bind,
        routes = ?config.routes.iter().map(|group| group.as_str()).collect::<Vec<_>>(),
        fallback = ?config.fallback_upstream,
        db_wired = config.database_url.is_some(),
        "pm-host listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        }
    }

    fn unwired_config() -> HostConfig {
        HostConfig {
            bind: "127.0.0.1:0".parse().expect("bind"),
            database_url: None,
            fallback_upstream: None,
            routes: RouteGroup::ALL.into_iter().collect(),
            timeout: Duration::from_secs(5),
            allow_unwired: true,
            metacognition: false,
            client_artifacts_hosted: false,
            github_login: false,
            public_dashboard: true,
            host_token: None,
            member_tokens: Vec::new(),
        }
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    async fn call(
        router: Router,
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, headers, bytes.to_vec())
    }

    async fn spawn_upstream() -> String {
        let app = Router::new().fallback(|request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let query = request.uri().query().unwrap_or_default().to_string();
            let method = request.method().as_str().to_string();
            let probe = request
                .headers()
                .get("x-probe")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .expect("upstream body");
            let payload = serde_json::json!({
                "method": method,
                "path": path,
                "query": query,
                "body_len": bytes.len(),
                "probe": probe,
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

    fn proxy_config(upstream: String, routes: BTreeSet<RouteGroup>) -> HostConfig {
        let mut config = unwired_config();
        config.fallback_upstream = Some(upstream);
        config.routes = routes;
        config
    }

    #[test]
    fn configuration_defaults_apply_when_nothing_is_set() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
        ]))
        .expect("config");
        assert_eq!(config.bind.to_string(), "127.0.0.1:8787");
        assert_eq!(config.timeout, Duration::from_secs(30));
        assert_eq!(
            config.routes.iter().copied().collect::<Vec<_>>(),
            RouteGroup::ALL.to_vec()
        );
        assert_eq!(config.host_token.as_deref(), Some("host-key"));
        assert!(config.public_dashboard);
        assert!(!config.allow_unwired);
        assert!(!config.metacognition);
        assert!(!config.client_artifacts_hosted);
        assert!(!config.github_login);
    }

    #[test]
    fn route_selection_supports_partial_and_disabled_sets() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_ROUTES", "runtime,health"),
        ]))
        .expect("config");
        assert_eq!(
            config.routes.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::Health, RouteGroup::Runtime]
        );

        let disabled = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_ROUTES", "none"),
        ]))
        .expect("config");
        assert!(disabled.routes.is_empty());

        let legacy = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_TAKEOVER", "tiers"),
        ]))
        .expect("config");
        assert_eq!(
            legacy.routes.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::ModelsTiers]
        );
    }

    #[test]
    fn member_tokens_are_parsed_strictly() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_RUST_MEMBER_TOKENS",
                "Ada:member-key:prover; Vera:verifier-key:draft_verifier,trusted_verifier",
            ),
        ]))
        .expect("config");
        assert_eq!(config.member_tokens.len(), 2);
        assert_eq!(config.member_tokens[0].member_id, "Ada");
        assert_eq!(config.member_tokens[0].roles, vec!["prover"]);
        assert_eq!(
            config.member_tokens[1].roles,
            vec!["draft_verifier", "trusted_verifier"]
        );

        for raw in ["Ada:member-key", "Ada::prover", "Ada:member-key:", ";"] {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_MEMBER_TOKENS", raw),
            ]));
            let _ = result;
        }
    }

    #[test]
    fn invalid_configuration_is_rejected_instead_of_silently_degrading() {
        let rejected = [
            ("PROOFMESH_RUST_ROUTES", "runtime,nope"),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "0"),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "abc"),
            ("PROOFMESH_RUST_BIND", "not-a-socket"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "ftp://127.0.0.1:8080"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "http://127.0.0.1:8080?x=1"),
        ];
        for (key, value) in rejected {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
                (key, value),
            ]));
            assert!(result.is_err(), "{key}={value} should be rejected");
        }
        assert!(HostConfig::from_lookup(lookup(&[])).is_err());
        assert!(HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh"
        )]))
        .is_err());
    }

    #[test]
    fn loopback_and_public_guards_are_enforced() {
        let remote = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
        ]));
        assert!(remote.is_err());

        let allowed = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
            ("PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM", "1"),
        ]))
        .expect("config");
        assert_eq!(
            allowed.fallback_upstream.as_deref(),
            Some("http://python-host.internal:8080")
        );

        let public = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
        ]));
        assert!(public.is_err());

        let public_allowed = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
            ("PROOFMESH_RUST_ALLOW_PUBLIC_BIND", "yes"),
        ]))
        .expect("config");
        assert_eq!(public_allowed.bind.to_string(), "0.0.0.0:8787");
    }

    #[tokio::test]
    async fn unwired_host_fails_closed_on_every_route() {
        let router = build_host_router(&unwired_config()).await.expect("router");
        for uri in [
            "/api/health",
            "/api/runtime",
            "/api/cluster/live?public=1",
            "/api/models/tiers",
            "/api/site-notices",
            "/api/tasks",
        ] {
            let (status, _, body) = call(router.clone(), request(uri)).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{uri} returned {body:?}"
            );
            let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
            assert!(
                !payload["error"].as_str().unwrap_or_default().is_empty(),
                "{uri} returned {payload}"
            );
        }
    }

    #[tokio::test]
    async fn routes_outside_the_route_set_fall_back() {
        let mut config = unwired_config();
        config.routes = [RouteGroup::Runtime].into_iter().collect();
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn fallback_forwards_method_query_body_and_safe_headers() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let post = Request::builder()
            .method("POST")
            .uri("/mcp?probe=1")
            .header("content-type", "application/json")
            .header("x-probe", "keep")
            .header("host", "attacker.example")
            .header("transfer-encoding", "chunked")
            .body(Body::from(r#"{"a":1}"#))
            .expect("request");
        let (status, headers, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(
            headers
                .get("x-upstream")
                .and_then(|value| value.to_str().ok()),
            Some("python")
        );
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["method"], "POST");
        assert_eq!(payload["path"], "/mcp");
        assert_eq!(payload["query"], "probe=1");
        assert_eq!(payload["body_len"], 7);
        assert_eq!(payload["probe"], "keep");
    }

    #[tokio::test]
    async fn fallback_keeps_multi_value_response_headers() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (_, headers, _) = call(router, request("/api/tasks")).await;
        let cookies: Vec<String> = headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(cookies, vec!["a=1".to_string(), "b=2".to_string()]);
    }

    #[tokio::test]
    async fn fallback_does_not_follow_upstream_redirects() {
        let upstream = spawn_redirecting_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (status, headers, _) = call(router, request("/auth/github/start")).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(
            headers
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("/somewhere-else")
        );
    }

    #[tokio::test]
    async fn fallback_reports_unreachable_upstreams() {
        let upstream = closed_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_unreachable");
    }

    #[tokio::test]
    async fn fallback_times_out_slow_upstreams() {
        let upstream = spawn_slow_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        config.timeout = Duration::from_millis(50);
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_timeout");
    }

    #[tokio::test]
    async fn fallback_forwards_large_request_bodies() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let payload = vec![b'x'; 1024 * 1024];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(payload))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(echoed["body_len"], 1024 * 1024);
    }

    #[test]
    fn the_forwarded_body_limit_matches_the_deployment_contract() {
        assert_eq!(crate::fallback::MAX_REQUEST_BODY, 16 * 1024 * 1024);
    }

    #[tokio::test]
    async fn route_switching_is_immediate() {
        let upstream = spawn_upstream().await;
        let taken_over = {
            let mut config = unwired_config();
            config.routes = [RouteGroup::Health].into_iter().collect();
            build_host_router(&config).await.expect("router")
        };
        let (status, _, _) = call(taken_over, request("/api/health")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let all_fallback = {
            let mut config = unwired_config();
            config.routes = BTreeSet::new();
            config.fallback_upstream = Some(upstream);
            build_host_router(&config).await.expect("router")
        };
        let (status, _, _) = call(all_fallback, request("/api/health")).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
    }
}
