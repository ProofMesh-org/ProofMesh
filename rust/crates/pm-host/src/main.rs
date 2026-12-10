//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together.

use std::collections::BTreeSet;
use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use pm_data::{PgPoolConfig, PgPoolHandle, PgSystemRepository, UnwiredRepository};
use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
use pm_router::{build_router, AppState, RouteGroup, RuntimeFlags, Upstream, WIRED_GROUPS};
use pm_service::{DefaultHostService, HostService};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Host configuration resolved from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub fallback_upstream: Option<String>,
    pub takeover: BTreeSet<RouteGroup>,
    pub timeout: Duration,
    pub allow_unwired: bool,
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    pub github_login: bool,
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
                "PROOFMESH_RUST_BIND {bind} is not loopback; Phase 1 serves unauthenticated \
                 read routes, set PROOFMESH_RUST_ALLOW_PUBLIC_BIND=1 to accept the risk"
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

        let takeover = match lookup("PROOFMESH_RUST_TAKEOVER") {
            Some(raw) => parse_takeover(&raw)?,
            None => [RouteGroup::Runtime].into_iter().collect(),
        };

        let allow_unwired = flag(&lookup, "PROOFMESH_RUST_ALLOW_UNWIRED");
        if database_url.is_none() && !allow_unwired {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }

        Ok(Self {
            bind,
            database_url,
            fallback_upstream,
            takeover,
            timeout: Duration::from_secs(timeout_secs),
            allow_unwired,
            metacognition: flag(&lookup, "PROOFMESH_RUST_METACOGNITION"),
            client_artifacts_hosted: flag(&lookup, "PROOFMESH_RUST_CLIENT_ARTIFACTS"),
            github_login: flag(&lookup, "PROOFMESH_RUST_GITHUB_LOGIN"),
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

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_takeover(raw: &str) -> Result<BTreeSet<RouteGroup>, String> {
    let mut groups = BTreeSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        groups.insert(RouteGroup::parse(part)?);
    }
    if groups.is_empty() {
        return Err("PROOFMESH_RUST_TAKEOVER listed no route groups".into());
    }
    Ok(groups)
}

/// Phase 1 wires only `WIRED_GROUPS`; anything else must fail at startup
/// instead of serving 501s in production.
fn validate_takeover(takeover: &BTreeSet<RouteGroup>) -> Result<(), String> {
    for group in takeover {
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

fn runtime_info(github_login: bool) -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login,
        endpoints: RuntimeEndpoints::default(),
    }
}

/// Builds the real service graph: PostgreSQL pool → `pm-data` → `pm-service`.
///
/// The pool is opened eagerly, so an unreachable database fails startup
/// instead of leaving a host that reports itself as wired while serving 503s.
pub async fn build_host_service(config: &HostConfig) -> Result<Arc<dyn HostService>, String> {
    match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn.as_str()))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let repository = PgSystemRepository::new(pool, runtime_info(config.github_login));
            Ok(Arc::new(DefaultHostService::new(repository)))
        }
        None if config.allow_unwired => Ok(Arc::new(DefaultHostService::new(UnwiredRepository))),
        None => {
            Err("PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into())
        }
    }
}

/// Builds the fully wired router used by both `main` and the host tests.
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    validate_takeover(&config.takeover)?;
    let service = build_host_service(config).await?;
    let upstream = config
        .fallback_upstream
        .as_deref()
        .map(Upstream::parse)
        .transpose()?;
    let state = AppState::new(service)
        .with_upstream(upstream)
        .with_takeover(config.takeover.clone())
        .with_timeout(config.timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
        });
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
        takeover = ?config.takeover.iter().map(|group| group.as_str()).collect::<Vec<_>>(),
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
            takeover: [RouteGroup::Runtime].into_iter().collect(),
            timeout: Duration::from_secs(5),
            allow_unwired: true,
            metacognition: false,
            client_artifacts_hosted: false,
            github_login: false,
        }
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    async fn call(router: Router, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = router.oneshot(request(uri)).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, bytes.to_vec())
    }

    async fn spawn_upstream() -> String {
        let app = Router::new().fallback(|request: axum::extract::Request| async move {
            Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-upstream", "python")
                .body(Body::from(request.uri().path().to_string()))
                .expect("upstream response")
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn spawn_slow_upstream() -> String {
        let app = Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from("late"))
                .expect("slow response")
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[test]
    fn configuration_defaults_apply_when_nothing_is_set() {
        let config = HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh",
        )]))
        .expect("config");
        assert_eq!(config.bind.to_string(), "127.0.0.1:8787");
        assert_eq!(config.timeout, Duration::from_secs(30));
        assert_eq!(
            config.takeover.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::Runtime]
        );
        assert!(!config.allow_unwired);
        assert!(!config.metacognition);
        assert!(!config.client_artifacts_hosted);
        assert!(!config.github_login);
    }

    #[test]
    fn runtime_flags_can_be_configured() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_METACOGNITION", "1"),
            ("PROOFMESH_RUST_CLIENT_ARTIFACTS", "true"),
            ("PROOFMESH_RUST_GITHUB_LOGIN", "ON"),
        ]))
        .expect("config");
        assert!(config.metacognition);
        assert!(config.client_artifacts_hosted);
        assert!(config.github_login);
    }

    #[test]
    fn explicit_takeover_and_timeout_are_parsed() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_TAKEOVER", " runtime , runtime "),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "45"),
        ]))
        .expect("config");
        assert_eq!(
            config.takeover.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::Runtime]
        );
        assert_eq!(config.timeout, Duration::from_secs(45));
    }

    #[test]
    fn invalid_configuration_is_rejected_instead_of_silently_degrading() {
        let rejected = [
            ("PROOFMESH_RUST_TAKEOVER", "runtime,nope"),
            ("PROOFMESH_RUST_TAKEOVER", ","),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "0"),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "abc"),
            ("PROOFMESH_RUST_BIND", "not-a-socket"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "ftp://127.0.0.1:8080"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "http://127.0.0.1:8080?x=1"),
        ];
        for (key, value) in rejected {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                (key, value),
            ]));
            assert!(result.is_err(), "{key}={value} should be rejected");
        }
        assert!(HostConfig::from_lookup(lookup(&[])).is_err());
    }

    #[test]
    fn remote_upstreams_require_an_explicit_opt_in() {
        let result = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
        ]));
        assert!(result.is_err());

        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
            ("PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM", "1"),
        ]))
        .expect("config");
        assert_eq!(
            config.fallback_upstream.as_deref(),
            Some("http://python-host.internal:8080")
        );
    }

    #[test]
    fn public_binds_require_an_explicit_opt_in() {
        let result = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
        ]));
        assert!(result.is_err());

        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
            ("PROOFMESH_RUST_ALLOW_PUBLIC_BIND", "yes"),
        ]))
        .expect("config");
        assert_eq!(config.bind.to_string(), "0.0.0.0:8787");
    }

    #[test]
    fn alternative_loopback_addresses_are_accepted() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "http://127.0.0.2:8080"),
        ]))
        .expect("config");
        assert_eq!(
            config.fallback_upstream.as_deref(),
            Some("http://127.0.0.2:8080")
        );
    }

    #[test]
    fn unwiring_requires_an_explicit_opt_in() {
        for value in ["0", "false", "no"] {
            let result =
                HostConfig::from_lookup(lookup(&[("PROOFMESH_RUST_ALLOW_UNWIRED", value)]));
            assert!(
                result.is_err(),
                "ALLOW_UNWIRED={value} must not enable unwired mode"
            );
        }
        for value in ["1", "true", "yes"] {
            let config =
                HostConfig::from_lookup(lookup(&[("PROOFMESH_RUST_ALLOW_UNWIRED", value)]))
                    .expect("config");
            assert!(config.allow_unwired);
            assert!(config.database_url.is_none());
        }
    }

    #[tokio::test]
    async fn only_wired_route_groups_can_be_taken_over() {
        let mut config = unwired_config();
        config.takeover = [RouteGroup::Runtime, RouteGroup::Tasks]
            .into_iter()
            .collect();
        let error = match build_host_router(&config).await {
            Ok(_) => panic!("expected an error for an unwired route group"),
            Err(error) => error,
        };
        assert!(error.contains("tasks"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn unwired_host_reports_runtime_as_503() {
        let router = build_host_router(&unwired_config()).await.expect("router");
        let (status, body) = call(router, "/api/runtime").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert!(
            !payload["error"].as_str().unwrap_or_default().is_empty(),
            "unexpected error payload: {payload}"
        );
    }

    #[tokio::test]
    async fn routes_outside_the_takeover_set_without_an_upstream_answer_404() {
        let router = build_host_router(&unwired_config()).await.expect("router");
        let (status, body) = call(router, "/api/tasks").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn a_configured_upstream_is_actually_wired() {
        let upstream = spawn_upstream().await;
        let mut config = unwired_config();
        config.fallback_upstream = Some(upstream);
        let router = build_host_router(&config).await.expect("router");
        let (status, body) = call(router, "/api/tasks").await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(String::from_utf8_lossy(&body), "/api/tasks");
    }

    #[tokio::test]
    async fn a_configured_timeout_is_actually_wired() {
        let upstream = spawn_slow_upstream().await;
        let mut config = unwired_config();
        config.fallback_upstream = Some(upstream);
        config.timeout = Duration::from_millis(50);
        let router = build_host_router(&config).await.expect("router");
        let (status, body) = call(router, "/api/tasks").await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_timeout");
    }
}
