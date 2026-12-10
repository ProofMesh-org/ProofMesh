//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together, and the only crate allowed to depend on an HTTP client.

mod config;
mod fallback;
mod wiring;

use std::error::Error;

use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::config::HostConfig;
use crate::wiring::build_host_router;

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
        timeout_secs = config.timeout.as_secs(),
        public_dashboard = config.public_dashboard,
        github_login = config.github_login,
        metacognition = config.metacognition,
        client_artifacts_hosted = config.client_artifacts_hosted,
        public_live_cache_secs = config.public_live_cache.as_secs(),
        "pm-host listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use axum::Router;
    use http_body_util::BodyExt;
    use pm_router::{ReadService, RouteGroup};
    use pm_service::auth::AuthContext;
    use pm_service::live::tiers::TierConfig;
    use pm_service::live::LiveSnapshot;
    use pm_service::ServiceRegistry;
    use tower::ServiceExt;

    use crate::config::*;
    use crate::wiring::*;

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
            fallback_timeout: None,
            public_live_cache: Duration::from_secs(2),
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            tier_overrides: Vec::new(),
            member_tier_overrides: BTreeMap::new(),
            allow_unwired: true,
            metacognition: false,
            client_artifacts_hosted: false,
            github_login: false,
            github_enforced: false,
            public_dashboard: true,
            host_token: None,
            member_tokens: Vec::new(),
            pg_schema: None,
            pg_max_connections: 8,
            pg_statement_timeout: None,
        }
    }

    fn prover_auth() -> AuthContext {
        AuthContext {
            member_id: Some("Ada".to_string()),
            roles: ["prover".to_string()].into_iter().collect(),
            primary_role: Some("prover".to_string()),
            trusted_verifier: false,
            instance_enabled: None,
            agent_id: None,
        }
    }

    fn mock_registry_service(
        ttl: Duration,
        health_extras: HealthExtras,
    ) -> Arc<RegistryService<pm_data::MockRepo, pm_data::MockSystemRepository>> {
        let info = runtime_info(&unwired_config());
        let registry = ServiceRegistry::new(
            pm_data::MockRepo::new(info.clone()),
            pm_data::MockSystemRepository::new(info),
            token_config(&unwired_config()),
            TierConfig::default(),
        );
        Arc::new(RegistryService::new(Arc::new(registry), ttl, health_extras))
    }

    #[tokio::test]
    async fn health_reports_verifier_extras() {
        let service = mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "docker".to_string(),
                unsafe_host_l1: true,
                metacognition: true,
            },
        );
        let payload = service
            .health(&prover_auth())
            .await
            .expect("health payload");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["member_id"], "Ada");
        assert_eq!(payload["l1_sandbox"], "docker");
        assert_eq!(payload["unsafe_host_l1"], true);
        assert_eq!(payload["metacognition"], true);
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_honours_ttl() {
        let cache = SnapshotCache::new(Duration::from_secs(60));
        assert!(cache.cached().await.is_none());
        cache
            .store(LiveSnapshot {
                payload: serde_json::json!({"online": {"total_nodes": 0}}),
                etag: "W/\"cached\"".to_string(),
            })
            .await;
        assert!(cache.cached().await.is_some());

        let disabled = SnapshotCache::new(Duration::ZERO);
        disabled
            .store(LiveSnapshot {
                payload: serde_json::json!({}),
                etag: "W/\"disabled\"".to_string(),
            })
            .await;
        assert!(disabled.cached().await.is_none());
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
                // Expires values contain a comma; a merging proxy would corrupt them.
                .header("set-cookie", "c=3; Expires=Wed, 21 Oct 2026 07:28:00 GMT")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .expect("upstream response")
        });
        spawn(app).await
    }

    async fn spawn_redirecting_upstream() -> String {
        use axum::routing::get;
        let app = Router::new()
            .route(
                "/start",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header("location", "/elsewhere")
                        .body(Body::empty())
                        .expect("redirect response")
                }),
            )
            .route(
                "/elsewhere",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from("landed"))
                        .expect("landing response")
                }),
            );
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
        assert_eq!(config.l1_sandbox, "remote");
        assert_eq!(config.public_live_cache, Duration::from_secs(2));
        assert!(!config.unsafe_host_l1);
        assert!(config.tier_overrides.is_empty());
        assert!(config.member_tier_overrides.is_empty());
    }

    #[test]
    fn tier_overrides_and_verifier_flags_are_parsed() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_RUST_TIER_OVERRIDES",
                "claude-*=S; deepseek-v4.1-flash=A",
            ),
            (
                "PROOFMESH_RUST_MEMBER_TIER_OVERRIDES",
                "Ada:claude-sonnet-4-6=S",
            ),
            ("PROOFMESH_RUST_L1_SANDBOX", "docker"),
            ("PROOFMESH_RUST_UNSAFE_HOST_L1", "1"),
        ]))
        .expect("config");
        assert_eq!(
            config.tier_overrides,
            vec![
                ("claude-*".to_string(), "S".to_string()),
                ("deepseek-v4.1-flash".to_string(), "A".to_string()),
            ]
        );
        assert_eq!(
            config.member_tier_overrides.get("Ada").map(Vec::as_slice),
            Some(&[("claude-sonnet-4-6".to_string(), "S".to_string())][..])
        );
        assert_eq!(config.l1_sandbox, "docker");
        assert!(config.unsafe_host_l1);

        for raw in [
            "claude",
            "=S",
            "claude=",
            "",
            "claude-*=Z",
            "claude-*=S;Claude-*=A",
            "deepseek-v4.1-flash-max=S",
        ] {
            let rejected = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
                ("PROOFMESH_RUST_TIER_OVERRIDES", raw),
            ]));
            assert!(rejected.is_err(), "{raw:?} should be rejected");
        }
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

        for raw in ["Ada:member-key", "Ada::prover", "Ada:member-key:"] {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_MEMBER_TOKENS", raw),
            ]));
            assert!(result.is_err(), "{raw:?} should be rejected");
        }
        assert!(parse_member_tokens(";").expect("empty list").is_empty());
        assert!(parse_tier_rules(";", "PROOFMESH_RUST_TIER_OVERRIDES", ';').is_err());
        // A token may contain ':'; only the role list and member id are anchors.
        let colon = parse_member_tokens("Ada:se:cret:prover").expect("colon token");
        assert_eq!(colon[0].token, "se:cret");
    }

    #[test]
    fn fallback_deadline_defaults_and_can_be_disabled() {
        let with = |extra: &[(&str, &str)]| {
            let mut pairs: Vec<(&str, &str)> = vec![
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ];
            pairs.extend_from_slice(extra);
            HostConfig::from_lookup(lookup(&pairs))
        };
        assert_eq!(
            with(&[]).expect("default").fallback_timeout,
            Some(DEFAULT_FALLBACK_TIMEOUT)
        );
        assert_eq!(
            with(&[("PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS", "0")])
                .expect("disabled")
                .fallback_timeout,
            None
        );
        assert_eq!(
            with(&[("PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS", "60")])
                .expect("custom")
                .fallback_timeout,
            Some(Duration::from_secs(60))
        );
        assert!(with(&[("PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS", "soon")]).is_err());
    }

    #[test]
    fn python_roster_is_accepted_and_validated() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_TOKENS",
                r#"{"Ada:secret":{"member_id":"Ada","role":"prover"}}"#,
            ),
        ]))
        .expect("roster");
        assert_eq!(config.member_tokens.len(), 1);
        assert_eq!(config.member_tokens[0].token, "Ada:secret");
        assert_eq!(config.member_tokens[0].roles, vec!["prover"]);
        assert!(config.host_token.is_none());

        // Unknown roles fail at startup instead of surfacing as a 500 later.
        assert!(HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_TOKENS",
                r#"{"t":{"member_id":"Ada","role":"wizard"}}"#,
            ),
        ]))
        .is_err());
    }

    #[test]
    fn single_python_token_and_database_only_deployments_start() {
        // `PROOFMESH_TOKEN` is the Python `--token` default (planner).
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_TOKEN", "planner-key"),
        ]))
        .expect("token");
        assert_eq!(config.host_token.as_deref(), Some("planner-key"));

        // A database with enrolled member tokens needs no static credential.
        HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh",
        )]))
        .expect("database only");

        // No database and no credential source: rejected, because the database
        // is required unless allow-unwired is set.
        assert!(HostConfig::from_lookup(|_: &str| None).is_err());

        // Allow-unwired without a database still needs one credential source.
        assert!(HostConfig::from_lookup(lookup(&[("PROOFMESH_RUST_ALLOW_UNWIRED", "1")])).is_err());
    }

    #[test]
    fn postgres_pool_overrides_are_parsed() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_PG_SCHEMA", "tenant_a"),
            ("PROOFMESH_RUST_PG_MAX_CONNECTIONS", "24"),
            ("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS", "1500"),
        ]))
        .expect("pool config");
        assert_eq!(config.pg_schema.as_deref(), Some("tenant_a"));
        assert_eq!(config.pg_max_connections, 24);
        assert_eq!(
            config.pg_statement_timeout,
            Some(Duration::from_millis(1500))
        );

        assert!(HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_PG_MAX_CONNECTIONS", "0"),
        ]))
        .is_err());
    }

    #[test]
    fn invalid_configuration_is_rejected_instead_of_silently_degrading() {
        let rejected = [
            ("PROOFMESH_RUST_ROUTES", "runtime,nope"),
            ("PROOFMESH_RUST_ROUTES", ""),
            ("PROOFMESH_RUST_ROUTES", ","),
            ("PROOFMESH_RUST_L1_SANDBOX", "nope"),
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
        // A database-backed deployment may enroll member tokens in PostgreSQL,
        // so it needs no static credential.
        assert!(HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh"
        )]))
        .is_ok());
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

    // Without PostgreSQL the host answers 503 before authentication, which
    // deliberately diverges from the anonymous-401 health contract; this mode
    // is only for local debugging (`PROOFMESH_RUST_ALLOW_UNWIRED=1`).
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
        assert_eq!(
            cookies,
            vec![
                "a=1".to_string(),
                "b=2".to_string(),
                "c=3; Expires=Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn fallback_does_not_follow_upstream_redirects() {
        let upstream = spawn_redirecting_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        // A follow-through would land on `/elsewhere` and answer 200, so
        // asserting the passthrough 302 proves the redirect was not followed.
        let (status, headers, _) = call(router, request("/start")).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(
            headers
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("/elsewhere")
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
        // The fallback path carries its own deadline; the native deadline no
        // longer applies to forwarded requests.
        config.timeout = Duration::from_millis(50);
        config.fallback_timeout = Some(Duration::from_millis(50));
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_timeout");
    }

    #[tokio::test]
    async fn fallback_without_a_deadline_keeps_long_calls_alive() {
        let upstream = spawn_slow_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        // A short native deadline must not leak into the forwarded path.
        config.timeout = Duration::from_millis(10);
        config.fallback_timeout = None;
        let router = build_host_router(&config).await.expect("router");
        let (status, _, _) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::OK);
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

    #[tokio::test]
    async fn fallback_rejects_bodies_above_the_forwarded_limit() {
        let upstream = spawn_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        config.timeout = Duration::from_secs(60);
        let router = build_host_router(&config).await.expect("router");
        let oversized = vec![b'x'; crate::fallback::MAX_REQUEST_BODY + 1];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(oversized))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "request_body_too_large");
    }

    #[tokio::test]
    async fn fallback_forwards_a_body_at_the_forwarded_limit() {
        let upstream = spawn_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        config.timeout = Duration::from_secs(60);
        let router = build_host_router(&config).await.expect("router");
        let exact = vec![b'x'; crate::fallback::MAX_REQUEST_BODY];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(exact))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(echoed["body_len"], crate::fallback::MAX_REQUEST_BODY);
    }

    #[tokio::test]
    // The route set is parsed at startup; this pins "the set decides which
    // handler serves", not runtime hot-switching.
    async fn route_set_decides_which_handler_serves() {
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

    #[tokio::test]
    async fn startup_schema_migrations_check_passes_healthy_and_fails_fast_on_missing_or_drift() {
        let repo = pm_data::MockAccountRepo::new();
        // Empty schema_migrations -> missing baseline must fail fast
        let err = verify_startup_schema_migrations(repo.clone(), &[])
            .await
            .unwrap_err();
        assert!(err.contains("baseline"));

        // Healthy baseline + migration 1
        let def1 = pm_domain::MigrationDefinition {
            version: 1,
            name: "verifier-hot-partial-indexes".into(),
            sql: "CREATE INDEX IF NOT EXISTS x ON y(z);".into(),
        };
        let c1 = pm_service::account::migration_checksum(&def1.name, &def1.sql);
        repo.seed(|s| {
            s.migrations.insert(
                0,
                pm_domain::RecordedMigrationRecord {
                    version: 0,
                    name: pm_domain::SCHEMA_MIGRATION_BASELINE_NAME.into(),
                    applied_at: 10.0,
                    checksum: String::new(),
                },
            );
            s.migrations.insert(
                1,
                pm_domain::RecordedMigrationRecord {
                    version: 1,
                    name: def1.name.clone(),
                    applied_at: 11.0,
                    checksum: c1,
                },
            );
        });
        let report = verify_startup_schema_migrations(repo.clone(), std::slice::from_ref(&def1))
            .await
            .expect("healthy migrations");
        assert!(report.baseline_recorded);
        assert_eq!(report.highest_version, 1);

        // Checksum drift -> fail fast
        let mut drifted = def1;
        drifted.sql = "DROP TABLE oops;".into();
        let drift_err = verify_startup_schema_migrations(repo, &[drifted])
            .await
            .unwrap_err();
        assert!(drift_err.contains("version 1"));
    }
}
