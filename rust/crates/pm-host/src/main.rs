//! Production composition root (`pm-host`) for the ProofMesh Rust control plane.

mod fallback;

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use axum::Router;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
use pm_router::{build_router_with_options, AppState, RouteSelection, RouterOptions};
use pm_service::{
    auth::{StaticMember, StaticTokenConfig},
    live::tiers::TierConfig,
    ServiceRegistry,
};
use serde::{
    de::{MapAccess, Visitor},
    Deserialize,
};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
const DEFAULT_ROUTES: &str = "health,runtime,live,tiers,notices,tasks";

struct OrderedTierRules(Vec<(String, String)>);

impl<'de> Deserialize<'de> for OrderedTierRules {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RulesVisitor;
        impl<'de> Visitor<'de> for RulesVisitor {
            type Value = OrderedTierRules;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an ordered JSON object of model tier rules")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                let mut seen = BTreeSet::new();
                while let Some((key, tier)) = map.next_entry::<String, String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom("duplicate model tier override"));
                    }
                    entries.push((key, tier));
                }
                Ok(OrderedTierRules(entries))
            }
        }
        deserializer.deserialize_map(RulesVisitor)
    }
}

struct HostConfig {
    bind: SocketAddr,
    routes: RouteSelection,
    fallback: Option<Arc<dyn pm_router::Fallback>>,
    tokens: StaticTokenConfig,
    tiers: TierConfig,
    runtime: RuntimeInfo,
    github_cookie_auth: bool,
    host_started_at: f64,
}

fn env_bool(key: &str, default: bool) -> Result<bool, String> {
    match std::env::var(key) {
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(format!("{key}: {error}")),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "{key} must be a boolean (1/0, true/false, yes/no, on/off)"
            )),
        },
    }
}

fn env_nonempty(key: &str) -> Result<Option<String>, String> {
    match std::env::var(key) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!("{key}: {error}")),
        Ok(value) if value.trim().is_empty() => Err(format!("{key} must not be empty when set")),
        Ok(value) => Ok(Some(value)),
    }
}

fn valid_member_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_token_map(
    raw: &str,
    host_token: Option<&str>,
) -> Result<BTreeMap<String, StaticMember>, String> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| "PROOFMESH_TOKENS must contain a JSON object".to_owned())?;
    let object = value
        .as_object()
        .ok_or_else(|| "PROOFMESH_TOKENS must contain a JSON object".to_owned())?;
    let allowed = [
        "prover",
        "planner",
        "admin",
        "verifier",
        "trusted_verifier",
        "draft_verifier",
    ];
    let mut members = BTreeMap::new();
    for (secret, identity) in object {
        if secret.is_empty() || host_token == Some(secret.as_str()) {
            return Err(
                "PROOFMESH_TOKENS contains an empty token or duplicates PROOFMESH_TOKEN".into(),
            );
        }
        let identity = identity
            .as_object()
            .ok_or_else(|| "each PROOFMESH_TOKENS identity must be an object".to_owned())?;
        let member_id = identity
            .get("member_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "each PROOFMESH_TOKENS identity requires a member_id".to_owned())?;
        if !valid_member_id(member_id) {
            return Err("PROOFMESH_TOKENS contains an invalid member_id".into());
        }
        let roles: Vec<String> = if let Some(value) = identity.get("roles") {
            value
                .as_array()
                .ok_or_else(|| "PROOFMESH_TOKENS roles must be a nonempty array".to_owned())?
                .iter()
                .map(|role| {
                    role.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "PROOFMESH_TOKENS roles must contain strings".to_owned())
                })
                .collect::<Result<_, _>>()?
        } else {
            vec![identity
                .get("role")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "each PROOFMESH_TOKENS identity requires role or roles".to_owned())?
                .to_owned()]
        };
        let roles_set: std::collections::BTreeSet<_> = roles.iter().map(String::as_str).collect();
        if roles.is_empty()
            || roles_set.len() != roles.len()
            || roles.iter().any(|r| !allowed.contains(&r.as_str()))
        {
            return Err("PROOFMESH_TOKENS contains invalid or duplicate roles".into());
        }
        let primary: Vec<_> = roles
            .iter()
            .filter(|role| {
                !matches!(
                    role.as_str(),
                    "verifier" | "trusted_verifier" | "draft_verifier"
                )
            })
            .collect();
        let verifier_count = roles.len() - primary.len();
        if primary.len() > 1 || verifier_count > 1 {
            return Err(
                "PROOFMESH_TOKENS permits at most one primary and one verifier role".into(),
            );
        }
        if let Some(role) = identity.get("role").and_then(serde_json::Value::as_str) {
            let expected = primary
                .first()
                .map(|r| r.as_str())
                .unwrap_or(roles[0].as_str());
            if role != expected {
                return Err("PROOFMESH_TOKENS role must match the primary role".into());
            }
        }
        members.insert(
            secret.clone(),
            StaticMember {
                member_id: member_id.to_owned(),
                roles,
            },
        );
    }
    Ok(members)
}

fn parse_tokens(host_token: Option<String>) -> Result<StaticTokenConfig, String> {
    let raw = match env_nonempty("PROOFMESH_TOKENS_FILE")? {
        Some(path) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let metadata = std::fs::metadata(&path)
                    .map_err(|_| "could not read PROOFMESH_TOKENS_FILE".to_owned())?;
                if metadata.permissions().mode() & 0o077 != 0 {
                    return Err("PROOFMESH_TOKENS_FILE is group/world accessible; restrict it to owner-only permissions".into());
                }
            }
            std::fs::read_to_string(Path::new(&path))
                .map_err(|_| "could not read PROOFMESH_TOKENS_FILE".to_owned())?
        }
        None => std::env::var("PROOFMESH_TOKENS").unwrap_or_default(),
    };
    let members = if raw.trim().is_empty() {
        BTreeMap::new()
    } else {
        parse_token_map(&raw, host_token.as_deref())?
    };
    let public_dashboard = env_bool("PROOFMESH_PUBLIC_DASHBOARD", true)?;
    let github_ready = env_nonempty("PROOFMESH_GITHUB_CLIENT_ID")?.is_some()
        && env_nonempty("PROOFMESH_GITHUB_CLIENT_SECRET")?.is_some()
        && valid_origin(&std::env::var("PROOFMESH_ORIGIN").unwrap_or_default());
    let github_login = env_bool("PROOFMESH_GITHUB_LOGIN", github_ready)? && github_ready;
    Ok(StaticTokenConfig {
        host_token,
        members,
        public_dashboard,
        github_login,
        github_enforced: env_bool("PROOFMESH_GITHUB_ENFORCED", false)?,
    })
}

fn valid_origin(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || url.host().is_none()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    url.scheme() == "https"
        || (url.scheme() == "http"
            && url
                .host_str()
                .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "::1")))
}

fn normalize_tier_pattern(raw: &str) -> String {
    let mut pattern = String::new();
    let mut separator = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch == '_' || ch.is_whitespace() {
            if !separator {
                pattern.push('-');
            }
            separator = true;
        } else {
            pattern.push(ch);
            separator = false;
        }
    }
    while let Some((provider, rest)) = pattern.split_once('/') {
        if matches!(
            provider,
            "openai" | "codex" | "anthropic" | "google" | "deepseek" | "moonshot" | "minimax"
        ) {
            pattern = rest.to_owned();
        } else {
            break;
        }
    }
    if let Some((family_version, minor)) = pattern.split_once('.') {
        let parts: Vec<_> = family_version
            .strip_prefix("claude-")
            .unwrap_or("")
            .split('-')
            .collect();
        if parts.len() == 2
            && !parts[0].is_empty()
            && parts[0].bytes().all(|b| b.is_ascii_lowercase())
            && !parts[1].is_empty()
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && !minor.is_empty()
            && minor.bytes().all(|b| b.is_ascii_digit())
        {
            pattern = format!("{family_version}-{minor}");
        }
    }
    match pattern.as_str() {
        "gemini-neon" => "gemini-4-neon".into(),
        "big-fat-fish-v4.1-flash" => "deepseek-v4.1-flash".into(),
        "k3.1-pro" => "kimi-k3.1-pro".into(),
        "tencent-hunyuan-hy" | "hy4-preview" => "hy4".into(),
        "deepseek-flash" => "deepseek-v4.1-flash".into(),
        "gpt-6.2astra" => "gpt-6.2-astra".into(),
        _ => pattern,
    }
}

fn valid_tier_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 96
        && (bytes[0].is_ascii_lowercase()
            || bytes[0].is_ascii_digit()
            || matches!(bytes[0], b'*' | b'?'))
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".*?+:/-".contains(b))
}

fn parse_tiers(raw: &str) -> Result<TierConfig, String> {
    let OrderedTierRules(entries) = serde_json::from_str(raw).map_err(|_| {
        "PROOFMESH_MODEL_TIERS_FILE must be a JSON object of string rules".to_owned()
    })?;
    let mut tier_overrides = Vec::with_capacity(entries.len());
    let mut seen = BTreeSet::new();
    for (raw_pattern, tier) in entries {
        let pattern = normalize_tier_pattern(&raw_pattern);
        if !valid_tier_pattern(&pattern)
            || !matches!(tier.as_str(), "S" | "A" | "B" | "C")
            || !seen.insert(pattern.clone())
        {
            return Err("invalid or duplicate model tier override".into());
        }
        tier_overrides.push((pattern, tier));
    }
    Ok(TierConfig {
        tier_overrides,
        member_tier_overrides: BTreeMap::new(),
    })
}

fn load_tiers() -> Result<TierConfig, String> {
    let Some(path) = env_nonempty("PROOFMESH_MODEL_TIERS_FILE")? else {
        return Ok(TierConfig::default());
    };
    let raw = std::fs::read_to_string(path)
        .map_err(|_| "could not read PROOFMESH_MODEL_TIERS_FILE".to_owned())?;
    parse_tiers(&raw)
}

fn read_config() -> Result<HostConfig, String> {
    let bind_raw =
        std::env::var("PROOFMESH_RUST_BIND").unwrap_or_else(|_| DEFAULT_BIND_ADDR.to_owned());
    let bind = bind_raw
        .parse::<SocketAddr>()
        .map_err(|_| "PROOFMESH_RUST_BIND must be a valid socket address".to_owned())?;
    let routes_raw =
        std::env::var("PROOFMESH_RUST_ROUTES").unwrap_or_else(|_| DEFAULT_ROUTES.to_owned());
    let routes = RouteSelection::from_config(&routes_raw)
        .map_err(|error| format!("invalid PROOFMESH_RUST_ROUTES: {error}"))?;
    let fallback =
        fallback::configured_fallback(std::env::var("PROOFMESH_PYTHON_UPSTREAM").ok().as_deref())?;
    let host_token = env_nonempty("PROOFMESH_TOKEN")?;
    let tokens = parse_tokens(host_token)?;
    let tiers = load_tiers()?;
    let backend = std::env::var("PROOFMESH_BACKEND").unwrap_or_else(|_| "lean".into());
    let verifier_mode = std::env::var("PROOFMESH_VERIFIER_MODE").unwrap_or_else(|_| "local".into());
    if !matches!(verifier_mode.as_str(), "local" | "remote") {
        return Err("PROOFMESH_VERIFIER_MODE must be local or remote".into());
    }
    let runtime = RuntimeInfo {
        service: SERVICE_NAME.into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend,
        verifier_mode,
        metacognition: env_bool("PROOFMESH_METACOGNITION", false)?,
        public_dashboard: tokens.public_dashboard,
        auth_required: tokens.host_token.is_some()
            || !tokens.members.is_empty()
            || tokens.github_login
            || tokens.github_enforced,
        github_login: tokens.github_login,
        client_artifacts_hosted: std::env::var("PROOFMESH_CLIENT_ARTIFACTS_DIR")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
        endpoints: RuntimeEndpoints::default(),
    };
    let github_cookie_auth = tokens.github_login;
    Ok(HostConfig {
        bind,
        routes,
        fallback,
        tokens,
        tiers,
        runtime,
        github_cookie_auth,
        host_started_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64(),
    })
}

fn database_config() -> Result<PgPoolConfig, String> {
    let dsn = std::env::var("PROOFMESH_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .map_err(|_| "PROOFMESH_DATABASE_URL or DATABASE_URL is required".to_owned())?;
    if dsn.trim().is_empty() {
        return Err("PROOFMESH_DATABASE_URL or DATABASE_URL must not be empty".into());
    }
    let mut config = PgPoolConfig::new(dsn);
    if let Some(schema) = env_nonempty("PROOFMESH_DB_SCHEMA")? {
        config = config.with_schema(schema);
    }
    Ok(config)
}

fn build_host_router(pool: PgPoolHandle, config: HostConfig) -> Router {
    let repositories = PgRepositories::new(pool.clone());
    let system = PgSystemRepository::new(pool, config.runtime);
    let registry = ServiceRegistry::new(repositories, system, config.tokens, config.tiers);
    let state = AppState::new(Arc::new(registry));
    build_router_with_options(
        state,
        RouterOptions {
            routes: config.routes,
            fallback: config.fallback,
            host_started_at: Some(config.host_started_at),
            online_window_seconds: 90.0,
            request_timeout: Duration::from_secs(30),
            github_cookie_auth: config.github_cookie_auth,
        },
    )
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
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {}, }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let config = read_config().map_err(std::io::Error::other)?;
    let database = database_config().map_err(std::io::Error::other)?;
    let pool = PgPoolHandle::connect(&database).await?;
    pool.health_check().await?;
    let listener = TcpListener::bind(config.bind).await?;
    tracing::info!(addr = %config.bind, "pm-host listening with PostgreSQL repositories");
    axum::serve(listener, build_host_router(pool, config))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        response::IntoResponse,
    };
    use http_body_util::BodyExt;
    use pm_data::MockRepo;
    use pm_router::Fallback;
    use tower::ServiceExt;

    fn mock_service() -> Arc<dyn pm_service::PhaseOneReadService> {
        let runtime = RuntimeInfo {
            service: SERVICE_NAME.into(),
            version: HOST_VERSION.into(),
            api_mode: "headless".into(),
            database_backend: "postgresql".into(),
            backend: "lean".into(),
            verifier_mode: "local".into(),
            metacognition: false,
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            client_artifacts_hosted: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let repo = MockRepo::new(runtime);
        Arc::new(ServiceRegistry::new(
            repo.clone(),
            repo,
            StaticTokenConfig {
                public_dashboard: true,
                ..Default::default()
            },
            TierConfig::default(),
        ))
    }

    #[tokio::test]
    async fn injected_mock_repository_assembles_public_runtime_and_protected_health() {
        let app = build_router_with_options(
            AppState::new(mock_service()),
            RouterOptions {
                routes: RouteSelection::all(),
                ..Default::default()
            },
        );
        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::UNAUTHORIZED);
        let runtime = app
            .oneshot(
                Request::builder()
                    .uri("/api/runtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(runtime.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&runtime.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["backend"], "lean");
        assert_eq!(body["public_dashboard"], true);
        assert_eq!(body["metacognition"], false);
        assert_eq!(body["client_artifacts_hosted"], false);
        assert_eq!(body["endpoints"]["leaderboard"], "/api/leaderboard");
        assert_eq!(body["endpoints"]["models_tiers"], "/api/models/tiers");
        assert_eq!(
            body["endpoints"].as_object().unwrap().len(),
            25,
            "runtime endpoint directory must match Python"
        );
    }

    struct MarkerFallback;
    #[async_trait::async_trait]
    impl Fallback for MarkerFallback {
        async fn call(&self, _: Request<Body>) -> axum::response::Response {
            (StatusCode::IM_A_TEAPOT, "fallback").into_response()
        }
    }

    #[tokio::test]
    async fn router_rebuild_uses_new_route_selection_immediately() {
        let build = |routes| {
            build_router_with_options(
                AppState::new(mock_service()),
                RouterOptions {
                    routes,
                    fallback: Some(Arc::new(MarkerFallback)),
                    ..Default::default()
                },
            )
        };
        let route_runtime = |raw| RouteSelection::from_config(raw).unwrap();
        let first = build(route_runtime("health"));
        let second = build(route_runtime("runtime"));
        let request = || {
            Request::builder()
                .uri("/api/runtime")
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            first.oneshot(request()).await.unwrap().status(),
            StatusCode::IM_A_TEAPOT
        );
        assert_eq!(
            second.oneshot(request()).await.unwrap().status(),
            StatusCode::OK
        );
        assert!(RouteSelection::from_config("unknown").is_err());
    }

    #[tokio::test]
    async fn composed_router_forwards_post_to_mock_upstream_and_route_switch_changes_ownership() {
        use axum::{routing::any, Json};
        use tokio::net::TcpListener;

        let upstream = Router::new()
            .route(
                "/mcp",
                any(|request: Request<Body>| async move {
                    let method = request.method().to_string();
                    let path_query = request.uri().path_and_query().unwrap().as_str().to_owned();
                    let authorization = request
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("missing")
                        .to_owned();
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    (
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "method": method,
                            "path_query": path_query,
                            "authorization": authorization,
                            "body": String::from_utf8_lossy(&body),
                        })),
                    )
                }),
            )
            .route(
                "/api/health",
                axum::routing::get(|| async { StatusCode::ACCEPTED }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let fallback: Arc<dyn Fallback> =
            Arc::new(fallback::PythonFallback::new(&format!("http://{addr}")).unwrap());
        let build = |raw: &str| {
            build_router_with_options(
                AppState::new(mock_service()),
                RouterOptions {
                    routes: RouteSelection::from_config(raw).unwrap(),
                    fallback: Some(fallback.clone()),
                    ..Default::default()
                },
            )
        };
        let all_fallback = build("none");
        let forwarded = all_fallback
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp?mode=live")
                    .header(axum::http::header::AUTHORIZATION, "Bearer e2e-token")
                    .body(Body::from("request-payload"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forwarded.status(), StatusCode::ACCEPTED);
        let forwarded: serde_json::Value =
            serde_json::from_slice(&forwarded.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(forwarded["method"], "POST");
        assert_eq!(forwarded["path_query"], "/mcp?mode=live");
        assert_eq!(forwarded["authorization"], "Bearer e2e-token");
        assert_eq!(forwarded["body"], "request-payload");

        let no_rust_route = all_fallback
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_rust_route.status(), StatusCode::ACCEPTED);
        let rust_health = build("health")
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rust_health.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn parses_python_static_token_map_shape_and_role_rules() {
        let members = parse_token_map(
            r#"{"abc":{"member_id":"alice","roles":["planner","draft_verifier"]}}"#,
            None,
        )
        .unwrap();
        assert_eq!(members["abc"].member_id, "alice");
        assert!(parse_token_map(
            r#"{"abc":{"member_id":"alice","roles":["planner","admin"]}}"#,
            None
        )
        .is_err());
        assert!(
            parse_token_map(r#"{"abc":{"member_id":"bad id","role":"planner"}}"#, None).is_err()
        );
        assert!(parse_token_map(
            r#"{"host":{"member_id":"alice","role":"prover"}}"#,
            Some("host")
        )
        .is_err());
    }

    #[test]
    fn dashboard_defaults_public_and_origin_gating_is_strict() {
        assert!(valid_origin("https://proofmesh.example"));
        assert!(valid_origin("http://localhost:8787"));
        assert!(!valid_origin("http://proofmesh.example"));
        assert!(!valid_origin("https://user:pass@example.com"));
    }

    #[test]
    fn tier_overrides_preserve_python_order_and_normalize_aliases() {
        let overlapping = parse_tiers(r#"{"a*":"A","*b":"B"}"#).unwrap();
        assert_eq!(overlapping.tier_overrides[0], ("a*".into(), "A".into()));
        assert_eq!(
            pm_service::live::tiers::classify_model("ab", &overlapping.tier_overrides)["tier"],
            "A"
        );
        let normalized = parse_tiers(r#"{"openai/gemini_neon":"S"}"#).unwrap();
        assert_eq!(
            normalized.tier_overrides,
            vec![("gemini-4-neon".into(), "S".into())]
        );
        assert!(parse_tiers(r#"{"---bad":"A"}"#).is_err());
        assert!(parse_tiers(r#"{"example-model":"U"}"#).is_err());
    }
}
