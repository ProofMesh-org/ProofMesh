//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together, and the only crate allowed to depend on an HTTP client.

#[cfg(unix)]
mod archive_capacity_cli;
mod background;
mod checkpoint_sink;
mod config;
#[cfg(unix)]
mod dispatch_cli;
mod fallback;
mod migrate_cli;
#[cfg(unix)]
mod sync_cli;
mod upload_recovery;
mod wiring;

use std::error::Error;

use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::checkpoint_sink::{CheckpointLayer, CheckpointSinkConfig};
use crate::config::HostConfig;
use crate::wiring::build_host_runtime;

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

fn main() -> Result<(), Box<dyn Error>> {
    // Keep local inspection independent of the runtime and Host configuration.
    #[cfg(unix)]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == "--archive-capacity") {
            return archive_capacity_cli::run(args);
        }
    }
    run_async()
}

#[tokio::main]
async fn run_async() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1);
    let mut args = args.peekable();
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--dispatch-goldbach") {
        args.next();
        return dispatch_cli::run(args.collect()).await;
    }
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--sync-goldbach") {
        args.next();
        return sync_cli::run(args.collect()).await;
    }
    if args.peek().is_some_and(|arg| arg == "--reconcile-upload") {
        args.next();
        return upload_recovery::run(args.collect()).await;
    }
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--replay-events") {
        args.next();
        return replay_events(args.collect()).await;
    }
    match migrate_cli::parse_args(args) {
        Ok(migrate_cli::CliCommand::Serve) => run_server().await,
        Ok(migrate_cli::CliCommand::Migrate) => {
            std::process::exit(migrate_cli::run_migration_from_env().await);
        }
        Err(error) => {
            eprintln!("{error}\n{}", migrate_cli::USAGE);
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
async fn replay_events(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    use pm_data::event_outbox::ReplayRange;
    const USAGE: &str = "usage: pm-host --replay-events cursor|source-ms START END NEW_DIRECTORY";
    let [kind, start, end, dir] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let (start, end) = (start.parse::<i64>()?, end.parse::<i64>()?);
    let range = match kind.as_str() {
        "cursor" => ReplayRange::Cursor(start, end),
        "source-ms" => ReplayRange::SourceMs(start, end),
        _ => return Err(USAGE.into()),
    };
    let config = migrate_cli::MigrationConfig::from_env()
        .map_err(|_| "invalid PostgreSQL replay configuration")?;
    let pool = pm_data::PgPoolHandle::connect(&config.pool)
        .await
        .map_err(|_| "replay database unavailable")?;
    let count = pm_host::archive::replay::export(&pool, range, std::path::Path::new(dir)).await?;
    println!("exported {count} events");
    Ok(())
}

async fn run_server() -> Result<(), Box<dyn Error>> {
    let mut env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if let Ok(directive) = format!("{}=off", pm_domain::CHECKPOINT_TARGET).parse() {
        env_filter = env_filter.add_directive(directive);
    }
    let checkpoint_cfg = CheckpointSinkConfig::from_env();
    let checkpoint_layer = CheckpointLayer::from_config(&checkpoint_cfg)
        .map_err(|error| format!("checkpoint log configuration error: {error}"))?;
    #[cfg(unix)]
    let (archive_maint_tx, archive_maint_rx) = tokio::sync::watch::channel(false);
    #[cfg(unix)]
    let archive_maint_handle = checkpoint_layer.start_maintenance(archive_maint_rx);
    #[cfg(unix)]
    let event_archive = match std::env::var("PROOFMESH_EVENT_CONSUMER").as_deref() {
        Ok("1") => Some(
            checkpoint_layer
                .archive
                .clone()
                .ok_or("event consumer requires PROOFMESH_ARCHIVE_DIR")?,
        ),
        Ok("0") | Err(std::env::VarError::NotPresent) => None,
        _ => return Err("PROOFMESH_EVENT_CONSUMER must be 0 or 1".into()),
    };
    let checkpoint_filter = CheckpointLayer::layer_filter(
        checkpoint_cfg.enabled || checkpoint_cfg.archive_dir.is_some(),
    );
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(env_filter))
        .with(checkpoint_layer.with_filter(checkpoint_filter))
        .init();

    let config = HostConfig::from_env().map_err(|error| format!("configuration error: {error}"))?;
    let runtime = build_host_runtime(
        &config,
        #[cfg(unix)]
        event_archive,
    )
    .await?;
    let listener = TcpListener::bind(config.bind).await?;
    tracing::info!(
        addr = %config.bind,
        routes = ?config.routes.iter().map(|group| group.as_str()).collect::<Vec<_>>(),
        fallback = ?config.fallback_upstream,
        db_wired = config.database_url.is_some(),
        background_tasks = !runtime.background.is_empty(),
        backend = %config.backend,
        timeout_secs = config.timeout.as_secs(),
        traffic = ?config.traffic,
        public_dashboard = config.public_dashboard,
        github_login = config.github_login,
        metacognition = config.metacognition,
        client_artifacts_hosted = config.client_artifacts_hosted,
        public_live_cache_secs = config.public_live_cache.as_secs(),
        checkpoint_log_enabled = checkpoint_cfg.enabled,
        checkpoint_log_file = checkpoint_cfg.path.is_some(),
        "pm-host listening"
    );

    let serve_result = axum::serve(
        listener,
        runtime
            .router
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    runtime.background.shutdown().await;
    #[cfg(unix)]
    {
        let _ = archive_maint_tx.send(true);
        if let Some(handle) = archive_maint_handle {
            let _ = handle.await;
        }
    }
    serve_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    mod gateway_pg;
    mod github_account_pg;
    #[cfg(unix)]
    mod goldbach_sync_backoff;
    mod oauth_pg;
    mod settings_pg;
    mod toolkit_pg;
    mod worker_http;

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
            trust_proxy_hops: 0,
            routes: RouteGroup::PHASE_ONE.into_iter().collect(),
            timeout: Duration::from_secs(5),
            traffic: Default::default(),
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
            open_registration: false,
            github_enforced: false,
            github_client_id: None,
            github_origin: None,
            github_client_secret: None,
            public_dashboard: true,
            host_token: None,
            member_tokens: Vec::new(),
            pg_schema: None,
            pg_max_connections: 8,
            pg_statement_timeout: None,
            backend: "lean".to_string(),
            verifier_baseline_policy: None,
            reclaim_interval: Duration::from_secs(5),
            patrol_interval: None,
            goldbach_sync_interval: None,
            goldbach_cli: None,
            goldbach_site: "https://www.goldbach.tech".to_string(),
            goldbach_sync_staging_allow: Vec::new(),
            goldbach_state_dir: None,
            goldbach_accepted_interval: None,
            goldbach_gaps_file: None,
            goldbach_gaps_revision: None,
            goldbach_auto_import_interval: None,
            goldbach_auto_import_policy: pm_data::goldbach_sync::autofill::ImportPolicy {
                programs: Vec::new(),
                tracks: Vec::new(),
                min_points_base: 0.,
                max_per_tick: 25,
            },
            queue_poll_interval: Duration::from_secs(1),
            background_tasks: false,
            worker_stale_window: Duration::from_secs(90),
            job_lease_ttl: Duration::from_secs(60),
            mcp_fallback_all: false,
            native_verification: false,
            signature_index: None,
            toolkit_catalog: None,
            research_projects_file: None,
            mcp_lease_ttl: Duration::from_secs(1800),
            max_active_leases_per_member: None,
            planner_can_create_tasks: true,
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

    fn snapshot(n: usize) -> LiveSnapshot {
        LiveSnapshot {
            payload: serde_json::json!({"online":{"total_nodes":n}}),
            etag: format!("W/\"{n}\""),
        }
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_honours_ttl() {
        let cache = SnapshotCache::new(Duration::from_secs(60));
        let (first, hit) = cache.get_or_load(async { Ok(snapshot(1)) }).await.unwrap();
        assert!(!hit);
        let (second, hit) = cache
            .get_or_load(async { panic!("cache hit should not poll the loader") })
            .await
            .unwrap();
        assert!(hit);
        assert_eq!(second.etag, first.etag);

        let disabled = SnapshotCache::new(Duration::ZERO);
        for n in 1..=2 {
            let (fresh, hit) = disabled
                .get_or_load(async { Ok(snapshot(n)) })
                .await
                .unwrap();
            assert!(!hit);
            assert_eq!(fresh.etag, snapshot(n).etag);
        }
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_shares_misses_and_refreshes_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = Arc::new(SnapshotCache::new(Duration::from_secs(60)));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let cache = cache.clone();
            let calls = calls.clone();
            requests.spawn(async move {
                cache
                    .get_or_load(async {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        tokio::task::yield_now().await;
                        Ok(snapshot(n))
                    })
                    .await
                    .unwrap()
            });
        }
        let mut misses = 0;
        while let Some(reply) = requests.join_next().await {
            let (item, hit) = reply.unwrap();
            assert_eq!(item.etag, snapshot(1).etag);
            misses += usize::from(!hit);
        }
        assert_eq!(misses, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_expires_from_completion() {
        let cache = SnapshotCache::new(Duration::from_millis(10));
        let (_, hit) = cache.get_or_load(async { Ok(snapshot(1)) }).await.unwrap();
        assert!(!hit);
        tokio::time::sleep(Duration::from_millis(15)).await;
        let (newer, hit) = cache.get_or_load(async { Ok(snapshot(2)) }).await.unwrap();
        assert!(!hit);
        assert_eq!(newer.etag, snapshot(2).etag);
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_never_shares_member_responses() {
        let service = mock_registry_service(
            Duration::from_secs(60),
            HealthExtras {
                l1_sandbox: "none".into(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        );
        let anon = AuthContext::default();
        let member = prover_auth();
        let full = pm_service::live::LiveSections::Dashboard {
            tasks_summary: true,
            leaderboards: true,
        };
        for (auth, now, public, expected) in [
            (&anon, 100., true, 100.),
            (&member, 101., false, 101.),
            (&member, 102., true, 102.),
            (&anon, 103., true, 100.),
        ] {
            let live = service
                .cluster_live(auth, now, public, None, 90., full)
                .await
                .unwrap();
            assert_eq!(live.payload["runtime"]["server_time"], expected);
        }
        let online = service
            .cluster_live(
                &anon,
                104.,
                true,
                None,
                90.,
                pm_service::live::LiveSections::Online,
            )
            .await
            .unwrap();
        assert!(online.payload.get("runtime").is_none());
        assert!(online.payload.get("online").is_some());
        assert!(service
            .cluster_live(&anon, 104., false, None, 90., full)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_recovers_after_cancellation_and_failure() {
        use tokio::sync::oneshot;
        let cache = Arc::new(SnapshotCache::new(Duration::from_secs(60)));
        let (started, ready) = oneshot::channel();
        let pending = cache.clone();
        let leader = tokio::spawn(async move {
            pending
                .get_or_load(async {
                    started.send(()).unwrap();
                    std::future::pending().await
                })
                .await
        });
        ready.await.unwrap();
        let follower = cache.clone();
        let waiter = tokio::spawn(async move {
            follower
                .get_or_load(async {
                    Err(pm_domain::DomainError::ServiceUnavailable("retry".into()))
                })
                .await
        });
        tokio::task::yield_now().await;
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        let failure = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            failure,
            Err(pm_domain::DomainError::ServiceUnavailable(_))
        ));
        let (_, hit) = cache.get_or_load(async { Ok(snapshot(2)) }).await.unwrap();
        assert!(!hit);
        let (item, hit) = cache.get_or_load(async { Ok(snapshot(3)) }).await.unwrap();
        assert!(hit);
        assert_eq!(item.etag, snapshot(2).etag);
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

    async fn mcp_call(
        router: &Router,
        token: &str,
        payload: &serde_json::Value,
    ) -> serde_json::Value {
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .expect("mcp request");
        let (status, _, body) = call(router.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "MCP HTTP status");
        serde_json::from_slice(&body).expect("MCP JSON reply")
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

    fn proxy_config(upstream: String, routes: BTreeSet<RouteGroup>) -> HostConfig {
        let mut config = unwired_config();
        config.fallback_upstream = Some(upstream);
        config.routes = routes;
        config
    }

    #[test]
    fn native_decomposition_requires_the_worker_runner() {
        use pm_service::mcp::catalog::McpToolRoute;
        let mut host = unwired_config();
        for (background, upstream, expected) in [
            (false, None, McpToolRoute::FallbackPython),
            (true, None, McpToolRoute::NativeRust),
            (
                true,
                Some("http://127.0.0.1:8765"),
                McpToolRoute::FallbackPython,
            ),
        ] {
            host.background_tasks = background;
            host.fallback_upstream = upstream.map(str::to_owned);
            let config = load_mcp_config(&host).unwrap();
            for name in ["submit_skeleton", "submit_refinement"] {
                assert_eq!(config.routing.route(name), expected);
            }
        }
        host.native_verification = true;
        assert_eq!(
            load_mcp_config(&host)
                .unwrap()
                .routing
                .route("submit_refinement"),
            McpToolRoute::NativeRust
        );
    }

    #[test]
    fn catalog_routing_requires_configured_dependencies() {
        use pm_service::mcp::catalog::McpToolRoute;
        let mut host = unwired_config();
        let config = load_mcp_config(&host).unwrap();
        for tool in [
            "get_task_overview",
            "get_allowed_import_signatures",
            "search_task_imports",
        ] {
            assert_eq!(config.routing.route(tool), McpToolRoute::FallbackPython);
        }
        host.signature_index = Some("missing-signatures.json".into());
        assert!(load_mcp_config(&host).is_err());
        host.mcp_fallback_all = true;
        assert_eq!(
            load_mcp_config(&host).unwrap().routing.route("claim_node"),
            McpToolRoute::FallbackPython
        );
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
            RouteGroup::PHASE_ONE.to_vec()
        );
        assert_eq!(config.host_token.as_deref(), Some("host-key"));
        assert!(!config.background_tasks);
        assert_eq!(config.backend, "lean");
        assert_eq!(config.reclaim_interval, Duration::from_secs(5));
        assert!(config.public_dashboard);
        assert!(!config.allow_unwired);
        assert!(!config.metacognition);
        assert!(!config.client_artifacts_hosted);
        assert!(!config.github_login);
        assert!(!config.open_registration);
        assert_eq!(config.l1_sandbox, "remote");
        assert_eq!(config.public_live_cache, Duration::from_secs(2));
        assert!(!config.unsafe_host_l1);
        assert!(config.tier_overrides.is_empty());
        assert!(config.member_tier_overrides.is_empty());
    }

    #[test]
    fn open_registration_defaults_only_to_official_origins_and_respects_override() {
        for (origin, override_value, expected) in [
            ("https://proofmesh.goldbach.tech/", None, true),
            ("https://proofmesh.dwknowledge.cloud", None, true),
            ("https://proofmesh.goldbach.tech.example", None, false),
            ("https://proofmesh.goldbach.tech", Some("0"), false),
            ("https://private.example", Some("1"), true),
        ] {
            let mut vars = vec![
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_GITHUB_LOGIN", "1"),
                ("PROOFMESH_ORIGIN", origin),
            ];
            if let Some(setting) = override_value {
                vars.push(("PROOFMESH_OPEN_REGISTRATION", setting));
            }
            let config = HostConfig::from_lookup(lookup(&vars)).expect("config");
            assert_eq!(config.open_registration, expected);
        }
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

        let legacy = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_DB_SCHEMA", "tenant_legacy"),
        ]))
        .expect("legacy Python schema config");
        assert_eq!(legacy.pg_schema.as_deref(), Some("tenant_legacy"));
        assert!(HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_PG_SCHEMA", "tenant_rust"),
            ("PROOFMESH_DB_SCHEMA", "tenant_legacy"),
        ]))
        .is_err());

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
    async fn fallback_preserves_upstream_bad_gateway() {
        let upstream = spawn(
            Router::new().fallback(|| async { (StatusCode::BAD_GATEWAY, "gateway response") }),
        )
        .await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, b"gateway response");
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
        let check = |repo| verify_startup_schema_migrations(repo);
        assert!(check(repo.clone()).await.unwrap_err().contains("baseline"));

        let definitions = pm_data::load_schema_bundle().unwrap().migrations;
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
        });
        assert!(check(repo.clone())
            .await
            .unwrap_err()
            .contains("missing required versions"));

        repo.seed(|s| {
            for def in &definitions {
                s.migrations.insert(
                    def.version,
                    pm_domain::RecordedMigrationRecord {
                        version: def.version,
                        name: def.name.clone(),
                        applied_at: 11.0,
                        checksum: pm_service::account::migration_checksum(&def.name, &def.sql),
                    },
                );
            }
        });
        let report = check(repo.clone()).await.expect("healthy migrations");
        assert_eq!(report.recorded.len(), definitions.len() + 1);
        repo.seed(|s| s.migrations.get_mut(&1).unwrap().checksum = "drifted".into());
        assert!(check(repo).await.unwrap_err().contains("version 1"));
    }

    #[tokio::test]
    async fn http_heartbeat_publishes_inventory_only_on_final_page() {
        use pm_data::{PgPoolConfig, PgPoolHandle};
        use serde_json::{json, Value};
        use std::time::{SystemTime, UNIX_EPOCH};

        async fn worker(pool: &PgPoolHandle) -> (Value, f64) {
            let (raw, at): (String, f64) = sqlx::query_as(
                "SELECT capabilities, last_heartbeat_at FROM verifier_workers WHERE worker_id='paged'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            (serde_json::from_str(&raw).unwrap(), at)
        }

        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
            );
            return;
        };
        let schema = format!(
            "pm_inventory_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        pm_data::ensure_migration_schema(&admin, &schema)
            .await
            .unwrap();
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", &schema),
            ("PROOFMESH_RUST_ROUTES", "verifiers"),
            (
                "PROOFMESH_RUST_MEMBER_TOKENS",
                "Inventory:fixture-key:trusted_verifier",
            ),
        ]))
        .unwrap();
        let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
        let local = tokio::task::LocalSet::new();
        let result = local.run_until(local.spawn_local(async move {
            let fixture = PgPoolHandle::connect(&fixture_config).await.unwrap();
            pm_data::apply_schema_migrations(&fixture, &pm_data::load_schema_bundle().unwrap(), pm_router::now_seconds()).await.unwrap();
            let url = format!("{}/api/verifiers/heartbeat", spawn(build_host_router(&config).await.unwrap()).await);
            let client = reqwest::Client::new();
            let heartbeat = |capabilities: Value| {
                let request = client.post(&url).bearer_auth("fixture-key")
                    .header("content-type", "application/json")
                    .body(json!({"worker_id":"paged", "backend":"lean", "worker_version":"2.14.0", "capabilities":capabilities}).to_string());
                async move {
                    let response = request.send().await.unwrap();
                    let status = response.status();
                    let body = response.text().await.unwrap();
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let reply: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(reply["ok"], true);
                    assert_eq!(reply["worker_id"], "paged");
                    reply
                }
            };
            let legacy = heartbeat(json!({"modules":["Old"]})).await;
            assert!(legacy.get("inventory_batch").is_none());
            let incumbent = worker(&fixture).await;
            assert_eq!(incumbent.0["modules"], json!(["Old"]));

            let id = "0123456789abcdef0123456789abcdef";
            let page = |index: u8, modules: Value| json!({
                "inventory_batch": {"id": id, "index": index, "total": 2},
                "local_environment_id": format!("sha256:{}", "ab".repeat(32)),
                "modules": modules,
                "module_builds": [],
                "profile_inventory_at": 10
            });
            let pending = heartbeat(page(0, json!(["Zeta", "Shared"]))).await;
            assert_eq!(pending["inventory_batch"], id);
            assert_eq!(worker(&fixture).await, incumbent);

            let complete = heartbeat(page(1, json!(["Shared", "Alpha"]))).await;
            assert!(complete.get("inventory_batch").is_none());
            let (published, at) = worker(&fixture).await;
            assert_eq!(published["modules"], json!(["Alpha", "Shared", "Zeta"]));
            assert!(published.get("inventory_batch").is_none());
            assert!(at > incumbent.1);
            assert!((published["profile_inventory_at"].as_f64().unwrap() - at).abs() < 1e-6);
            fixture.close().await;
        })).await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;
        result.unwrap();
    }

    #[tokio::test]
    async fn prover_disconnect_returns_committed_stop_while_notices_are_locked() {
        use std::env;
        use std::time::{SystemTime, UNIX_EPOCH};

        let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
            );
            return;
        };
        let schema = format!(
            "pm_stop_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let admin = pm_data::PgPoolHandle::connect(&pm_data::PgPoolConfig::new(&dsn))
            .await
            .expect("connect to the test database");
        pm_data::ensure_migration_schema(&admin, &schema)
            .await
            .unwrap();
        let test_schema = schema.clone();
        let local = tokio::task::LocalSet::new();
        let result = local.run_until(local.spawn_local(async move {
            let config = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", &dsn),
                ("PROOFMESH_RUST_PG_SCHEMA", &test_schema),
                ("PROOFMESH_RUST_ROUTES", "agents"),
                ("PROOFMESH_RUST_MEMBER_TOKENS", "StopFixture:member-fixture:prover"),
            ]))
            .expect("test host configuration");
            let fixture = pm_data::PgPoolHandle::connect(&pm_data::PgPoolConfig::new(&dsn).with_schema(&test_schema)).await.unwrap();
            pm_data::apply_schema_migrations(&fixture, &pm_data::load_schema_bundle().unwrap(), pm_router::now_seconds()).await.unwrap();
            sqlx::query("DELETE FROM schema_migrations WHERE version=6").execute(fixture.pool()).await.unwrap();
            let err = build_host_router(&config).await.expect_err("missing required version 6");
            assert!(err.contains("missing required versions [6]"), "{err}");
            pm_data::apply_schema_migrations(&fixture, &pm_data::load_schema_bundle().unwrap(), pm_router::now_seconds()).await.unwrap();
            fixture.close().await;
            assert!(config.pg_statement_timeout.is_none());
            let app = build_host_router(&config).await.expect("test host router");
            let get_slots = Request::builder()
                .uri("/api/me/agents")
                .header("authorization", "Bearer member-fixture")
                .body(Body::empty())
                .unwrap();
            assert_eq!(call(app.clone(), get_slots).await.0, StatusCode::OK);

            let post_agent = |uri: &str, token: &str, payload: &'static str| {
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(payload))
                    .unwrap()
            };
            let attach = post_agent("/api/me/agents/attach", "member-fixture", r#"{"slot":1}"#);
            let (status, _, body) = call(app.clone(), attach).await;
            assert_eq!(status, StatusCode::CREATED);
            let attached: pm_domain::ProverAttachResult = serde_json::from_slice(&body).unwrap();

            let fixture = pm_data::PgPoolHandle::connect(
                &pm_data::PgPoolConfig::new(dsn).with_schema(test_schema),
            )
            .await
            .expect("connect the independent database fixture");
            sqlx::query(
                "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
                 VALUES ('stop-task', 'Example', 'True', '[]', 'mock')",
            )
            .execute(fixture.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
                 VALUES ('stop-node', 'stop-task', 'True', '[]', 'LEASED', $1, $2)",
            )
            .bind(&attached.agent_id)
            .bind(pm_router::now_seconds() + 120.0)
            .execute(fixture.pool())
            .await
            .unwrap();

            let issuer = sqlx::query_scalar::<_, String>("SELECT issuer_hash FROM prover_instances WHERE agent_id=$1")
                .bind(&attached.agent_id).fetch_one(fixture.pool()).await.unwrap();
            sqlx::query("UPDATE prover_instances SET issuer_hash=NULL WHERE agent_id=$1")
                .bind(&attached.agent_id).execute(fixture.pool()).await.unwrap();
            for endpoint in ["/api/me/agents/heartbeat", "/api/me/agents/disconnect"] {
                assert_eq!(call(app.clone(), post_agent(endpoint, &attached.token, "{}")).await.0, StatusCode::FORBIDDEN);
            }
            sqlx::query("UPDATE prover_instances SET issuer_hash=$1 WHERE agent_id=$2")
                .bind(issuer).bind(&attached.agent_id).execute(fixture.pool()).await.unwrap();
            let mut lock = fixture.begin_read_write().await.unwrap();
            sqlx::query("LOCK TABLE global_notices IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *lock)
                .await
                .unwrap();
            let disconnect = post_agent("/api/me/agents/disconnect", &attached.token, "{}");
            let (status, _, body) = tokio::time::timeout(
                Duration::from_secs(2),
                call(app.clone(), disconnect),
            )
            .await
            .expect("stop must return while the notices table remains locked");
            assert_eq!(status, StatusCode::OK);
            let pulse: pm_domain::ProverPulseResult = serde_json::from_slice(&body).unwrap();
            assert!(pulse.stop);
            assert!(pulse.broadcasts.is_none());
            let lease: (String, Option<String>) =
                sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id = 'stop-node'")
                    .fetch_one(&mut *lock)
                    .await
                    .unwrap();
            assert_eq!(lease, ("OPEN".into(), None));

            lock.rollback().await.unwrap();
            let heartbeat = post_agent("/api/me/agents/heartbeat", &attached.token, "{}");
            assert_eq!(call(app, heartbeat).await.0, StatusCode::FORBIDDEN);
            fixture.close().await;
        })).await;
        sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(admin.pool())
            .await
            .expect("remove the test schema");
        admin.close().await;
        result.unwrap();
    }

    #[test]
    fn phase_two_config_enables_verifiers_metrics_and_background_tasks() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_ROUTES", "health,metrics,verifiers"),
            ("PROOFMESH_RUST_BACKEND", "mock"),
            ("PROOFMESH_RUST_RECLAIM_INTERVAL_SECS", "10"),
            ("PROOFMESH_RUST_QUEUE_POLL_MS", "250"),
        ]))
        .expect("phase2 config");
        assert!(config.routes.contains(&RouteGroup::Verifiers));
        assert!(config.routes.contains(&RouteGroup::Metrics));
        assert!(config.background_tasks);
        assert_eq!(config.backend, "mock");
        assert_eq!(config.reclaim_interval, Duration::from_secs(10));
        assert_eq!(config.queue_poll_interval, Duration::from_millis(250));

        // Explicit opt-out disables background tasks even when verifiers is enabled.
        let disabled = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_ROUTES", "verifiers"),
            ("PROOFMESH_RUST_BACKGROUND_TASKS", "0"),
        ]))
        .expect("opt-out config");
        assert!(!disabled.background_tasks);
    }

    #[tokio::test]
    async fn verifier_control_plane_end_to_end_and_route_toggle_rollback() {
        use axum::http::header;
        use pm_data::mock::MockVerificationJob;
        use pm_domain::{DbMetricsSnapshot, HealthPolicyConfig, VerificationJobBucket};
        use pm_router::{
            build_router, AppState, FallbackHandler, MetricsService, RouterTelemetry,
            VerifierControlService,
        };
        use pm_service::auth::AuthService;
        use pm_service::VerifierService;

        use crate::background::HostTelemetry;
        use crate::fallback::{ProxyFallback, Upstream};

        let upstream = spawn_upstream().await;
        let mut config = unwired_config();
        config.member_tokens = vec![
            StaticMemberToken {
                member_id: "alice".to_string(),
                token: "tok-verifier".to_string(),
                roles: vec!["trusted_verifier".to_string()],
            },
            StaticMemberToken {
                member_id: "bob".into(),
                token: "tok-replica".into(),
                roles: vec!["trusted_verifier".into()],
            },
            StaticMemberToken {
                member_id: "ops".to_string(),
                token: "tok-admin".to_string(),
                roles: vec!["admin".to_string()],
            },
        ];

        let info = runtime_info(&config);
        let tokens = token_config(&config);
        let auth_repo = pm_data::MockRepo::new(info.clone());
        let verifier_repo = pm_data::MockVerifierRepo::new();
        verifier_repo.seed_queue(|q| {
            q.verification_jobs.push(MockVerificationJob {
                job_id: "vj_e2e_1".to_string(),
                kind: "L1".to_string(),
                backend: "lean".to_string(),
                status: "QUEUED".to_string(),
                job_class: "SHORT".to_string(),
                memory_tier: "8g".to_string(),
                source: "theorem demo : True := trivial".to_string(),
                required_replicas: 2,
                max_attempts: 3,
                trust_tier: "AUTHORITATIVE".to_string(),
                created_at: 100.0,
                ..Default::default()
            });
        });
        verifier_repo.seed_workers(|s| {
            s.metrics = DbMetricsSnapshot {
                verification_jobs: vec![VerificationJobBucket {
                    status: "QUEUED".to_string(),
                    memory_tier: "8g".to_string(),
                    count: 1,
                }],
                ..Default::default()
            };
        });

        let registry = Arc::new(ServiceRegistry::new(
            auth_repo.clone(),
            pm_data::MockSystemRepository::new(info),
            tokens.clone(),
            TierConfig::default(),
        ));
        let read_service: Arc<dyn ReadService> = Arc::new(RegistryService::new(
            registry,
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        ));
        let router_telemetry = Arc::new(RouterTelemetry::new());
        let host_telemetry = Arc::new(HostTelemetry::new(router_telemetry.clone(), None));
        let verifier_svc = Arc::new(VerifierService::new(
            verifier_repo.clone(),
            "lean",
            HealthPolicyConfig::default(),
        ));
        let auth_svc = Arc::new(AuthService::new(auth_repo, tokens));
        let control = Arc::new(HostVerifierService::new(
            auth_svc,
            verifier_svc,
            host_telemetry,
            None,
        ));
        let metrics_svc: Arc<dyn MetricsService> = control.clone();
        let verifier_ctrl: Arc<dyn VerifierControlService> = control;
        let fallback: Arc<dyn FallbackHandler> =
            Arc::new(ProxyFallback::new(Upstream::parse(&upstream).expect("url")));

        // 1. Phase 2 enabled (`verifiers,metrics`): full worker lifecycle served natively in Rust.
        let enabled_app = build_router(
            AppState::new(read_service.clone())
                .with_metrics_service(Some(metrics_svc.clone()))
                .with_verifier_service(Some(verifier_ctrl.clone()))
                .with_telemetry(router_telemetry.clone())
                .with_fallback(Some(fallback.clone()))
                .with_routes(
                    [RouteGroup::Verifiers, RouteGroup::Metrics]
                        .into_iter()
                        .collect(),
                ),
        );

        for (worker, token, duration_ms, expected_status) in [
            ("w-e2e", "tok-verifier", 88, "QUEUED"),
            ("w-e2e-replica", "tok-replica", 131, "DONE"),
        ] {
            let post = |uri: &str, body: serde_json::Value| {
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap()
            };
            let heartbeat = post(
                "/api/verifiers/heartbeat",
                serde_json::json!({
                    "worker_id": worker, "backend": "lean", "worker_version": "2.14.0",
                    "max_concurrency": 2, "capabilities": {"protocol_version": 2, "kinds": ["L1", "AXIOMS"]}
                }),
            );
            let (status, _, body) = call(enabled_app.clone(), heartbeat).await;
            assert_eq!(status, StatusCode::OK);
            let hb: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(hb["worker_id"], worker);
            assert_eq!(hb["ok"], true);
            let claim = post(
                "/api/verifiers/jobs/claim",
                serde_json::json!({
                    "worker_id": worker, "backend": "lean", "kinds": ["L1"], "classes": ["SHORT"]
                }),
            );
            let (status, _, body) = call(enabled_app.clone(), claim).await;
            assert_eq!(status, StatusCode::OK);
            let claimed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(claimed["job"]["job_id"], "vj_e2e_1");
            let complete = post(
                "/api/verifiers/jobs/vj_e2e_1/complete",
                serde_json::json!({
                    "worker_id": worker, "lease_epoch": claimed["job"]["lease_epoch"], "artifact_sha256": "a".repeat(64),
                    "result": {"ok": true, "guard_ok": true, "backend": "lean", "compiler_checked": true,
                        "duration_ms": duration_ms, "peak_rss_mb": duration_ms + 100}
                }),
            );
            let (status, _, body) = call(enabled_app.clone(), complete).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["ok"],
                true
            );
            verifier_repo.seed_queue(|q| {
                let job = &q.verification_jobs[0];
                assert_eq!(job.status, expected_status);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(job.replicas.last().unwrap())
                        .unwrap()["artifact_sha256"],
                    "a".repeat(64)
                );
            });
        }

        // `/metrics` rejects verifier token with 403 and serves admin token with 200.
        let verifier_metrics = Request::builder()
            .uri("/metrics")
            .header(header::AUTHORIZATION, "Bearer tok-verifier")
            .body(Body::empty())
            .expect("req");
        let (status, _, _) = call(enabled_app.clone(), verifier_metrics).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let admin_metrics = Request::builder()
            .uri("/metrics")
            .header(header::AUTHORIZATION, "Bearer tok-admin")
            .body(Body::empty())
            .expect("req");
        let (status, headers, body) = call(enabled_app, admin_metrics).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(pm_domain::PROMETHEUS_CONTENT_TYPE)
        );
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("proofmesh_verification_jobs{memory_tier=\"8g\",status=\"QUEUED\"} 1")
        );
        assert!(text.contains("proofmesh_verifier_workers{state=\"online\"} 2"));
        assert!(text.contains("proofmesh_rust_http_requests_total "));

        // 2. Rollback: dropping `verifiers` forwards `/api/verifiers/heartbeat` to Python upstream.
        let rolled_back_app = build_router(
            AppState::new(read_service)
                .with_metrics_service(Some(metrics_svc))
                .with_verifier_service(Some(verifier_ctrl))
                .with_telemetry(router_telemetry)
                .with_fallback(Some(fallback))
                .with_routes(RouteGroup::PHASE_ONE.into_iter().collect()),
        );
        let hb_fallback = Request::builder()
            .method("POST")
            .uri("/api/verifiers/heartbeat")
            .header(header::AUTHORIZATION, "Bearer tok-verifier")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"worker_id": "w-e2e", "backend": "lean"}).to_string(),
            ))
            .expect("hb fallback req");
        let (status, headers, _) = call(rolled_back_app, hb_fallback).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(
            headers.get("x-upstream").and_then(|v| v.to_str().ok()),
            Some("python")
        );
    }

    #[tokio::test]
    async fn background_reclaimer_reclaims_expired_job_and_shuts_down_gracefully() {
        use pm_data::mock::MockVerificationJob;
        use pm_router::RouterTelemetry;
        use tokio::sync::watch;

        use crate::background::{spawn_reclaimer_loop, BackgroundTasks, HostTelemetry};

        let repo = pm_data::MockVerifierRepo::new();
        repo.seed_queue(|q| {
            q.verification_jobs.push(MockVerificationJob {
                job_id: "vj_expired_bg".to_string(),
                kind: "L1".to_string(),
                backend: "lean".to_string(),
                status: "CLAIMED".to_string(),
                worker_id: Some("w-dead".to_string()),
                lease_epoch: 1,
                lease_expires_at: Some(1.0),
                attempts: 1,
                max_attempts: 3,
                ..Default::default()
            });
        });

        let telemetry = Arc::new(HostTelemetry::new(Arc::new(RouterTelemetry::new()), None));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_reclaimer_loop(
            repo.clone(),
            Duration::from_millis(20),
            telemetry.clone(),
            shutdown_rx,
        );
        let tasks = BackgroundTasks::new(shutdown_tx, vec![handle]);

        tokio::time::timeout(Duration::from_secs(2), async {
            while telemetry.snapshot().reclaimed_items_total == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background reclaimer should reclaim expired job");

        let snap = telemetry.snapshot();
        assert!(snap.reclaim_leader_runs_total >= 1);
        assert_eq!(snap.reclaimed_items_total, 1);

        let mut reclaimed_status = String::new();
        repo.seed_queue(|q| {
            reclaimed_status = q.verification_jobs[0].status.clone();
        });
        assert_eq!(reclaimed_status, "QUEUED");

        tokio::time::timeout(Duration::from_secs(2), tasks.shutdown())
            .await
            .expect("background reclaimer should shut down cleanly");
    }

    #[tokio::test]
    async fn host_mcp_discovers_exploration_from_authenticated_fallback() {
        use axum::http::header;
        use pm_domain::ProverInstanceRecord;
        use pm_router::{build_router, AppState, FallbackHandler, McpControlService};
        use pm_service::auth::{sha256_bearer, AuthService, StaticMember, StaticTokenConfig};
        use pm_service::mcp::McpConfig;
        use pm_service::McpService;
        use serde_json::{json, Value};
        use std::sync::atomic::{AtomicU8, Ordering};

        struct ExplorationUpstream(AtomicU8);

        #[async_trait::async_trait]
        impl FallbackHandler for ExplorationUpstream {
            async fn forward(&self, req: Request<Body>) -> Response {
                let token = req.headers()[header::AUTHORIZATION]
                    .to_str()
                    .unwrap()
                    .to_owned();
                if token == "Bearer pmx_replay" {
                    assert_eq!(req.headers()[header::ACCEPT_ENCODING], "gzip");
                    return Response::new(req.into_body());
                }
                assert_eq!(req.headers()[header::ACCEPT_ENCODING], "identity");
                let bytes = req.into_body().collect().await.unwrap().to_bytes();
                let rpc: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(rpc["method"], "tools/list");
                if token == "Bearer pmx_denied" {
                    return Response::new(Body::from(
                        r#"{"jsonrpc":"2.0","id":"catalog","error":{"code":-32003,"message":"denied"}}"#,
                    ));
                }
                let tool = |name| {
                    json!({
                        "name": name, "description": " ",
                        "inputSchema": {"type": "object", "required": ["work_id"]}
                    })
                };
                let tools = match token.as_str() {
                    "Bearer pmx_scoped" => {
                        vec![tool("list_exploration"), tool("publish_exploration")]
                    }
                    "Bearer planner-key" | "Bearer prover-key" => match self
                        .0
                        .load(Ordering::SeqCst)
                    {
                        0 => vec![tool("claim_node")],
                        1 => vec![
                            tool("claim_node"),
                            tool("list_exploration"),
                            tool("resolve_exploration"),
                        ],
                        2 => vec![
                            // A newer host's complete schema must survive enrichment.
                            json!({"name":"claim_next_exploration", "description":"Lease by work ID.",
                                "inputSchema":{"type":"object","properties":{"work_id":{"type":"integer"}},
                                               "required":["work_id"]}}),
                            json!({"name":"delegate_exploration","inputSchema":{
                                "type":"object","properties":{"directions":{"type":"array"}},
                                "required":["directions"]}}),
                            json!({"name":"submit_exploration_candidate","inputSchema":{
                            "type":"object","required":["child_specs"],"properties":{
                                "child_specs":{"type":"array","items":{"type":"object","properties":{
                                    "depends_on":{"type":"array","items":{}}
                                }}}
                            }}}),
                            tool("upstream_only"),
                        ],
                        _ => return Response::builder().status(503).body(Body::empty()).unwrap(),
                    },
                    _ => panic!("unexpected upstream credential"),
                };
                let body = json!({
                    "jsonrpc": "2.0", "id": rpc["id"],
                    "result": {"tools": tools, "_meta": {"revision": 3}},
                })
                .to_string();
                Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_ENCODING, "identity")
                    .header(header::CONTENT_LENGTH, body.len())
                    .header(header::ETAG, "upstream")
                    .body(Body::from(body))
                    .unwrap()
            }
        }

        let mut tokens = StaticTokenConfig::default();
        for (key, member, role) in [
            ("planner-key", "Planner", "planner"),
            ("prover-key", "Prover", "prover"),
        ] {
            tokens.members.insert(
                key.into(),
                StaticMember {
                    member_id: member.into(),
                    roles: vec![role.into()],
                },
            );
        }
        let info = runtime_info(&unwired_config());
        let auth_repo = pm_data::MockRepo::new(info);
        auth_repo.seed(|state| {
            state.prover_instances.insert(
                sha256_bearer("pm_inst_fixture"),
                ProverInstanceRecord {
                    member_id: "Prover".into(),
                    agent_id: "Prover:1".into(),
                    enabled: true,
                    issuer_hash: Some(sha256_bearer("prover-key")),
                    last_seen_at: Some(pm_router::now_seconds()),
                    ..Default::default()
                },
            );
        });
        let auth = Arc::new(AuthService::new(auth_repo, tokens));
        let mcp = Arc::new(McpService::new(
            pm_data::MockNodeWriteRepo::new(),
            McpConfig::default(),
        ));
        let host_mcp: Arc<dyn McpControlService> = Arc::new(HostMcpService::new(
            auth,
            mcp,
            Arc::new(pm_service::AdminSettingsService::new(
                pm_data::MockPlannerRepo::new(),
                true,
            )),
        ));
        let upstream = Arc::new(ExplorationUpstream(AtomicU8::new(0)));
        let state = AppState::new(mock_registry_service(
            Duration::ZERO,
            HealthExtras {
                l1_sandbox: "remote".into(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        ))
        .with_mcp_service(Some(host_mcp))
        .with_routes(RouteGroup::ALL.into_iter().collect());
        let app = build_router(state.clone().with_fallback(Some(upstream.clone())));
        let list = |app, token| async move {
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":"catalog","method":"tools/list"}"#,
                ))
                .unwrap();
            let (status, headers, body) = call(app, request).await;
            assert_eq!(status, StatusCode::OK);
            let reply: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["id"], "catalog");
            if token == "pmx_scoped" {
                assert_eq!(reply["result"]["_meta"]["revision"], 3);
                assert!(!headers.contains_key(header::ETAG));
                if let Some(len) = headers.get(header::CONTENT_LENGTH) {
                    assert_eq!(len, body.len().to_string().as_str());
                }
            }
            let tools = reply["result"]["tools"].as_array().unwrap();
            for tool in tools {
                assert!(
                    tool["description"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "{tool}"
                );
                let input = &tool["inputSchema"];
                for key in input["required"].as_array().unwrap() {
                    assert!(
                        input["properties"].get(key.as_str().unwrap()).is_some(),
                        "{tool}"
                    );
                }
            }
            tools.clone()
        };
        let find =
            |tools: Vec<Value>, name: &str| tools.into_iter().find(|tool| tool["name"] == name);

        let disabled = list(app.clone(), "planner-key").await;
        assert!(find(disabled.clone(), "claim_node").is_some());
        assert!(find(disabled.clone(), "list_exploration").is_none());

        upstream.0.store(1, Ordering::SeqCst);
        let inbox = list(app.clone(), "planner-key").await;
        assert!(find(inbox.clone(), "list_exploration").is_some());
        assert!(find(inbox.clone(), "resolve_exploration").is_some());
        assert!(find(inbox, "claim_next_exploration").is_none());

        upstream.0.store(2, Ordering::SeqCst);
        let planner = list(app.clone(), "planner-key").await;
        assert_eq!(
            find(planner.clone(), "claim_next_exploration").unwrap()["inputSchema"]["required"],
            json!(["work_id"]),
        );
        assert_eq!(
            find(planner.clone(), "claim_next_exploration").unwrap()["description"],
            "Lease by work ID."
        );
        let delegate = find(planner.clone(), "delegate_exploration").unwrap();
        assert_eq!(
            delegate["inputSchema"]["properties"]["directions"]["items"]["type"],
            "string"
        );
        let candidate = find(planner.clone(), "submit_exploration_candidate").unwrap();
        let child = &candidate["inputSchema"]["properties"]["child_specs"]["items"];
        assert_eq!(child["properties"]["depends_on"]["items"]["type"], "string");
        assert_eq!(child["required"], json!(["node_id", "statement"]));
        assert!(find(planner, "upstream_only").is_none());
        let prover = list(app.clone(), "prover-key").await;
        assert!(find(prover.clone(), "claim_next_exploration").is_some());
        assert!(find(prover, "delegate_exploration").is_none());

        let scoped = list(app.clone(), "pmx_scoped").await;
        assert_eq!(scoped.len(), 2);
        assert_eq!(
            find(scoped.clone(), "list_exploration").unwrap()["inputSchema"]["required"],
            json!(["work_id"])
        );
        let publish = find(scoped, "publish_exploration").unwrap();
        assert_eq!(
            publish["inputSchema"]["properties"]["category"]["enum"],
            json!(["handoff"])
        );
        assert!(publish["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("category")));
        // Scope authentication remains upstream. Only the discovery reply
        // may be rewritten, never a tool call, error or non-JSON body.
        for (token, raw) in [
            (
                "pmx_replay",
                r#"{ "jsonrpc":"2.0", "id":1, "method":"tools/call" }"#,
            ),
            ("pmx_replay", "invalid JSON"),
            (
                "pmx_denied",
                r#"{"jsonrpc":"2.0","id":"catalog","method":"tools/list"}"#,
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::from(raw))
                .unwrap();
            let (status, _, body) = call(app.clone(), request).await;
            assert_eq!(status, StatusCode::OK);
            if token == "pmx_denied" {
                let denied: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(denied["error"]["code"], -32003);
                assert!(denied.get("result").is_none());
            } else {
                assert_eq!(body, raw.as_bytes());
            }
        }
        let instance = list(app.clone(), "pm_inst_fixture").await;
        assert!(find(instance.clone(), "claim_node").is_some());
        assert!(find(instance, "claim_next_exploration").is_none());

        upstream.0.store(3, Ordering::SeqCst);
        assert_eq!(list(app, "planner-key").await, disabled);
        assert_eq!(list(build_router(state), "planner-key").await, disabled);
    }

    #[tokio::test]
    async fn admin_settings_surface_end_to_end_with_cas_and_restore() {
        use axum::http::header;
        use pm_data::MockPlannerRepo;
        use pm_router::{build_router, AppState, FallbackHandler, SettingsControlService};
        use pm_service::auth::{StaticMember, StaticTokenConfig};
        use pm_service::AdminSettingsService;

        struct UpstreamEcho;

        #[async_trait::async_trait]
        impl FallbackHandler for UpstreamEcho {
            async fn forward(&self, req: Request<Body>) -> Response {
                Response::builder()
                    .status(StatusCode::IM_A_TEAPOT)
                    .header("x-upstream", "python")
                    .body(Body::from(req.uri().path().to_string()))
                    .expect("upstream echo")
            }
        }

        let mut cfg = StaticTokenConfig {
            host_token: Some("tok-host".to_string()),
            public_dashboard: true,
            ..Default::default()
        };
        cfg.members.insert(
            "tok-admin".to_string(),
            StaticMember {
                member_id: "Ops".to_string(),
                roles: vec!["admin".to_string()],
            },
        );
        cfg.members.insert(
            "tok-ada".to_string(),
            StaticMember {
                member_id: "Ada".to_string(),
                roles: vec!["prover".to_string()],
            },
        );

        let info = runtime_info(&unwired_config());
        let registry = Arc::new(ServiceRegistry::new(
            pm_data::MockRepo::new(info.clone()),
            pm_data::MockSystemRepository::new(info),
            cfg,
            TierConfig::default(),
        ));
        let read_service: Arc<dyn ReadService> = Arc::new(RegistryService::new(
            registry,
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        ));

        let host_settings: Arc<dyn SettingsControlService> = Arc::new(HostSettingsService::new(
            Arc::new(AdminSettingsService::new(MockPlannerRepo::new(), true)),
        ));
        let app = build_router(
            AppState::new(read_service.clone())
                .with_settings_service(Some(host_settings))
                .with_fallback(Some(Arc::new(UpstreamEcho)))
                .with_routes([RouteGroup::AdminControl].into_iter().collect()),
        );

        let anon = Request::builder()
            .uri("/api/admin/settings")
            .body(Body::empty())
            .expect("anon request");
        let get = |token: &str| {
            Request::builder()
                .uri("/api/admin/settings")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("get request")
        };
        let post = |token: &str, body: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri("/api/admin/settings")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("post request")
        };

        // Anonymous and non-admin callers are rejected before any storage access.
        let (status, _, _) = call(app.clone(), anon).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = call(app.clone(), get("tok-ada")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let key = "planner_can_create_tasks";
        let (status, _, body) = call(app.clone(), get("tok-admin")).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            listed[key],
            serde_json::json!({"value":true,"startup":true,"overridden":false,"version":0})
        );
        for (key, expected, value, status) in [
            (key, 0, serde_json::json!(false), StatusCode::OK),
            (key, 0, serde_json::json!(true), StatusCode::CONFLICT),
            (key, 1, serde_json::Value::Null, StatusCode::OK),
            (key, 2, serde_json::json!(false), StatusCode::OK),
            (key, 1, serde_json::Value::Null, StatusCode::CONFLICT),
            (key, 1, serde_json::json!(true), StatusCode::CONFLICT),
            (key, 3, serde_json::json!("false"), StatusCode::BAD_REQUEST),
            (
                "goldbach_outbox",
                0,
                serde_json::Value::Null,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let body = serde_json::json!({"key":key,"expected":expected,"value":value});
            assert_eq!(call(app.clone(), post("tok-admin", body)).await.0, status);
        }
        assert_eq!(
            call(
                app.clone(),
                post("tok-admin", serde_json::json!({"key":key,"expected":3}))
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );

        // Without a wired settings service the route fails closed with 503.
        let unwired_app = build_router(
            AppState::new(read_service)
                .with_fallback(Some(Arc::new(UpstreamEcho)))
                .with_routes([RouteGroup::AdminControl].into_iter().collect()),
        );
        let (status, _, _) = call(unwired_app, get("tok-admin")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        // Dropping the AdminControl group hands the path back to the Python proxy.
        let rolled_back_app = build_router(
            AppState::new(mock_registry_service(
                Duration::from_secs(2),
                HealthExtras {
                    l1_sandbox: "remote".to_string(),
                    unsafe_host_l1: false,
                    metacognition: false,
                },
            ))
            .with_fallback(Some(Arc::new(UpstreamEcho)))
            .with_routes(RouteGroup::PHASE_ONE.into_iter().collect()),
        );
        let (status, headers, _) = call(rolled_back_app, get("tok-admin")).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(
            headers.get("x-upstream").and_then(|v| v.to_str().ok()),
            Some("python")
        );
    }

    #[tokio::test]
    async fn toolkit_search_rest_route_serves_native_and_hands_off_scoped_queries() {
        use axum::http::header;
        use pm_data::mock::nodes::MockProofTask;
        use pm_data::MockNodeWriteRepo;
        use pm_data::MockPlannerRepo;
        use pm_router::{build_router, AppState, FallbackHandler, McpControlService};
        use pm_service::auth::{AuthService, StaticMember, StaticTokenConfig};
        use pm_service::McpService;

        struct Echo;

        #[async_trait::async_trait]
        impl FallbackHandler for Echo {
            async fn forward(&self, req: Request<Body>) -> Response {
                Response::builder()
                    .status(StatusCode::IM_A_TEAPOT)
                    .header("x-upstream", "python")
                    .body(Body::from(req.uri().path().to_string()))
                    .expect("echo")
            }
        }

        let mut cfg = StaticTokenConfig {
            host_token: Some("tok-host".to_string()),
            public_dashboard: true,
            ..Default::default()
        };
        cfg.members.insert(
            "tok-ada".to_string(),
            StaticMember {
                member_id: "Ada".to_string(),
                roles: vec!["prover".to_string()],
            },
        );

        let info = runtime_info(&unwired_config());
        let auth_repo = pm_data::MockRepo::new(info);
        let auth_svc = Arc::new(AuthService::new(auth_repo, cfg.clone()));

        let node_repo = MockNodeWriteRepo::new();
        node_repo.seed(|st| {
            st.tasks.insert(
                "task-1".to_string(),
                MockProofTask {
                    task_id: "task-1".to_string(),
                    allowed_imports: vec!["Mathlib".into()],
                    ..Default::default()
                },
            );
        });
        let mut deployment = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_TOOLKIT_CATALOG",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/toolkit-catalog.json"
                ),
            ),
        ]))
        .expect("deployment configuration");
        // The REST route authorizes through the read service, so its registry
        // must carry the same member tokens as the MCP auth service.
        let registry = ServiceRegistry::new(
            pm_data::MockRepo::new(runtime_info(&unwired_config())),
            pm_data::MockSystemRepository::new(runtime_info(&unwired_config())),
            cfg.clone(),
            TierConfig::default(),
        );
        let read_service: Arc<dyn ReadService> = Arc::new(RegistryService::new(
            Arc::new(registry),
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        ));
        let state = |deployment: &HostConfig| {
            let svc = Arc::new(McpService::new(
                node_repo.clone(),
                load_mcp_config(deployment).unwrap(),
            ));
            let settings = Arc::new(pm_service::AdminSettingsService::new(
                MockPlannerRepo::new(),
                true,
            ));
            let host: Arc<dyn McpControlService> =
                Arc::new(HostMcpService::new(auth_svc.clone(), svc, settings));
            AppState::new(read_service.clone())
                .with_mcp_service(Some(host))
                .with_routes(RouteGroup::ALL.into_iter().collect())
        };

        let req = |query: &str| {
            Request::get(format!("/api/toolkit/search?{query}"))
                .header(header::AUTHORIZATION, "Bearer tok-ada")
                .body(Body::empty())
                .unwrap()
        };
        let scoped = "query=sieve&task_id=task-1&only_importable=true";
        let app = build_router(state(&deployment));
        for query in ["query=sieve", scoped] {
            let (status, _, body) = call(app.clone(), req(query)).await;
            assert_eq!(status, StatusCode::OK);
            let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let kit = &result["entries"][0];
            assert_eq!(kit["id"], "sieve-kit");
            assert_eq!(kit["importable_in_task"], query == scoped);
            assert_eq!(kit["verifier_ready_observed"], false);
            assert_eq!(kit["reuse_mode"], "reference_or_request_import");
        }
        assert_eq!(
            call(app, req("query=sieve&task_id=absent")).await.0,
            StatusCode::NOT_FOUND
        );
        deployment.fallback_upstream = Some("http://127.0.0.1:1".into());
        let app = build_router(state(&deployment).with_fallback(Some(Arc::new(Echo))));
        let (status, headers, _) = call(app.clone(), req(scoped)).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(headers["x-upstream"], "python");
        for bad in [
            "task_id=bad%0Aname",
            "task_id=%20",
            "limit=0&task_id=task-1",
            "offset=-1&task_id=task-1",
            "kind=unknown&task_id=task-1",
            "only_importable=maybe",
            "task_id=T&task_id=U",
        ] {
            assert_eq!(
                call(app.clone(), req(&format!("query=sieve&{bad}")))
                    .await
                    .0,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        let credential_text = format!("query=pm_{}&task_id=task-1", "x".repeat(43));
        assert_eq!(
            call(app, req(&credential_text)).await.0,
            StatusCode::BAD_REQUEST
        );
        deployment.toolkit_catalog = None;
        let unavailable = build_router(state(&deployment).with_fallback(Some(Arc::new(Echo))));
        let (status, _, body) = call(unavailable, req(scoped)).await;
        assert_eq!(status, StatusCode::OK);
        let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["available"], false);
        assert_eq!(result["task_id"], "task-1");
    }

    #[tokio::test]
    async fn host_mcp_and_planner_routes_execute_end_to_end_with_fallback() {
        use axum::http::header;
        use pm_data::mock::nodes::{MockProofNode, MockProofTask};
        use pm_data::MockNodeWriteRepo;
        use pm_data::MockPlannerRepo;
        use pm_router::{
            build_router, AppState, FallbackHandler, McpControlService, PlannerControlService,
        };
        use pm_service::auth::{AuthService, StaticMember, StaticTokenConfig};
        use pm_service::{McpService, PlannerWriteService};

        struct UpstreamEcho;

        #[async_trait::async_trait]
        impl FallbackHandler for UpstreamEcho {
            async fn forward(&self, req: Request<Body>) -> Response {
                let path = req.uri().path().to_string();
                let bytes = req
                    .into_body()
                    .collect()
                    .await
                    .expect("upstream body")
                    .to_bytes();
                Response::builder()
                    .status(StatusCode::IM_A_TEAPOT)
                    .header("x-upstream", "python")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "path": path,
                            "body": String::from_utf8_lossy(&bytes),
                        })
                        .to_string(),
                    ))
                    .expect("upstream echo")
            }
        }

        let mut cfg = StaticTokenConfig {
            host_token: Some("tok-host".to_string()),
            public_dashboard: true,
            ..Default::default()
        };
        cfg.members.insert(
            "tok-ada".to_string(),
            StaticMember {
                member_id: "Ada".to_string(),
                roles: vec!["prover".to_string()],
            },
        );
        cfg.members.insert(
            "tok-plan".to_string(),
            StaticMember {
                member_id: "PlanA".to_string(),
                roles: vec!["planner".to_string()],
            },
        );

        cfg.members.insert(
            "tok-admin".to_string(),
            StaticMember {
                member_id: "Ops".to_string(),
                roles: vec!["admin".to_string()],
            },
        );

        let info = runtime_info(&unwired_config());
        let auth_repo = pm_data::MockRepo::new(info);
        let auth_svc = Arc::new(AuthService::new(auth_repo, cfg));

        let node_repo = MockNodeWriteRepo::new();
        node_repo.seed(|st| {
            st.tasks.insert(
                "task-1".to_string(),
                MockProofTask {
                    task_id: "task-1".to_string(),
                    allowed_imports: vec!["Mathlib".into()],
                    ..Default::default()
                },
            );
            st.tasks.insert("pinned".into(), MockProofTask {
                task_id: "pinned".into(),
                trusted_module_versions: serde_json::json!({"modules":{"Custom.Frozen":{"signature_index_path":"not-loaded.json"}}}).to_string(),
                ..Default::default()
            });
            st.nodes.insert(
                "node-1".to_string(),
                MockProofNode {
                    node_id: "node-1".to_string(),
                    task_id: "task-1".to_string(),
                    statement: "theorem t : True".to_string(),
                    status: "OPEN".to_string(),
                    version: 1,
                    ..Default::default()
                },
            );
        });
        let mut deployment = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_IMPORT_SIGNATURE_INDEX",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/signature-index.json"
                ),
            ),
            (
                "PROOFMESH_TOOLKIT_CATALOG",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/toolkit-catalog.json"
                ),
            ),
        ]))
        .expect("deployment configuration");
        deployment.fallback_upstream = Some("http://127.0.0.1:1".into());
        let mcp_svc = Arc::new(McpService::new(
            node_repo,
            load_mcp_config(&deployment).unwrap(),
        ));
        let planner_repo = MockPlannerRepo::new();
        let operator_settings = Arc::new(pm_service::AdminSettingsService::new(
            planner_repo.clone(),
            true,
        ));
        let host_mcp: Arc<dyn McpControlService> = Arc::new(HostMcpService::new(
            auth_svc.clone(),
            mcp_svc,
            operator_settings.clone(),
        ));
        let gateway = Arc::new(pm_service::goldbach::GoldbachGatewayService::new(
            planner_repo.clone(),
            planner_repo.clone(),
            true,
        ));
        let planner_svc = Arc::new(PlannerWriteService::new(planner_repo));
        let host_planner: Arc<dyn PlannerControlService> = Arc::new(HostPlannerService::new(
            auth_svc,
            planner_svc,
            gateway,
            "lean",
        ));

        let read_service: Arc<dyn ReadService> = mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        );

        let app = build_router(
            AppState::new(read_service)
                .with_mcp_service(Some(host_mcp))
                .with_planner_service(Some(host_planner))
                .with_fallback(Some(Arc::new(UpstreamEcho)))
                .with_routes(RouteGroup::ALL.into_iter().collect()),
        );

        for (name, args, expected) in [
            (
                "search_toolkit_catalog",
                serde_json::json!({"query":"sieve"}),
                "sieve-kit",
            ),
            (
                "search_task_imports",
                serde_json::json!({"task_id":"task-1", "query":"hostSignature"}),
                "hostSignature",
            ),
        ] {
            let req = Request::post("/mcp").header(header::AUTHORIZATION, "Bearer tok-ada")
                .header(header::CONTENT_TYPE, "application/json").body(Body::from(serde_json::json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name,"arguments":args}
                }).to_string())).unwrap();
            let (status, _, body) = call(app.clone(), req).await;
            assert_eq!(status, StatusCode::OK);
            let rpc: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let payload: serde_json::Value =
                serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(
                payload["entries"][0]["id"]
                    .as_str()
                    .or_else(|| payload["signatures"][0]["name"].as_str()),
                Some(expected)
            );
        }

        for (name, token, args) in [
            (
                "get_task_overview",
                "tok-plan",
                serde_json::json!({"task_id":"task-1"}),
            ),
            (
                "get_allowed_import_signatures",
                "tok-ada",
                serde_json::json!({"task_id":"pinned"}),
            ),
            (
                "search_toolkit_catalog",
                "tok-ada",
                serde_json::json!({"task_id":"task-1", "query":"sieve"}),
            ),
        ] {
            let req = Request::post("/mcp").header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json").body(Body::from(serde_json::json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name,"arguments":args}
                }).to_string())).unwrap();
            let (status, headers, _) = call(app.clone(), req).await;
            assert_eq!(status, StatusCode::IM_A_TEAPOT, "{name}");
            assert_eq!(headers["x-upstream"], "python");
        }

        // 1. Native MCP claim_node -> post_note -> list_notes -> verify_draft -> REST poll.
        let claim_req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::AUTHORIZATION, "Bearer tok-ada")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "claim_node",
                        "arguments": {"node_id": "node-1", "agent_id": "Ada:0"}
                    }
                })
                .to_string(),
            ))
            .expect("claim req");
        let (status, _, body) = call(app.clone(), claim_req).await;
        assert_eq!(status, StatusCode::OK);
        let claim_rpc: serde_json::Value = serde_json::from_slice(&body).expect("rpc json");
        assert_eq!(claim_rpc["result"]["isError"], false);
        let claim_payload: serde_json::Value = serde_json::from_str(
            claim_rpc["result"]["content"][0]["text"]
                .as_str()
                .expect("text"),
        )
        .expect("claim payload");
        assert_eq!(claim_payload["node_id"], "node-1");
        assert_eq!(claim_payload["lease_epoch"], 1);

        // 2. REST POST /api/verification-jobs -> 202 + Location -> GET /api/verification-jobs/{id}.
        let enqueue_req = Request::builder()
            .method("POST")
            .uri("/api/verification-jobs")
            .header(header::AUTHORIZATION, "Bearer tok-ada")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "operation": "verify_draft",
                    "node_id": "node-1",
                    "agent_id": "Ada:0",
                    "proof_body": "trivial"
                })
                .to_string(),
            ))
            .expect("enqueue req");
        let (status, headers, body) = call(app.clone(), enqueue_req).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: serde_json::Value = serde_json::from_slice(&body).expect("job json");
        let job_id = job["job_id"].as_str().expect("job_id");
        assert_eq!(
            headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
            Some(format!("/api/verification-jobs/{job_id}").as_str())
        );

        let poll_req = Request::builder()
            .method("GET")
            .uri(format!("/api/verification-jobs/{job_id}"))
            .header(header::AUTHORIZATION, "Bearer tok-ada")
            .body(Body::empty())
            .expect("poll req");
        let (status, _, body) = call(app.clone(), poll_req).await;
        assert_eq!(status, StatusCode::OK);
        let polled: serde_json::Value = serde_json::from_slice(&body).expect("polled json");
        assert_eq!(polled["job_id"], job_id);
        assert_eq!(polled["status"], "QUEUED");

        // 3. Cold-domain MCP tool (`list_exploration`) replays body to Python upstream.
        let cold_req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::AUTHORIZATION, "Bearer tok-ada")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "list_exploration", "arguments": {"task_id": "task-1"}}
                })
                .to_string(),
            ))
            .expect("cold req");
        let (status, headers, body) = call(app.clone(), cold_req).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(
            headers.get("x-upstream").and_then(|v| v.to_str().ok()),
            Some("python")
        );
        let upstream_echo: serde_json::Value = serde_json::from_slice(&body).expect("echo json");
        assert!(upstream_echo["body"]
            .as_str()
            .expect("body")
            .contains("list_exploration"));

        // 4. Planner create_task -> update_task_policy -> set_node_guidance & routing.
        let create_req = || {
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header(header::AUTHORIZATION, "Bearer tok-plan")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "task_id": "T-e2e",
                        "root_node_id": "N-e2e",
                        "module_name": "Conjectures.Test.E2E",
                        "frozen_statement": "theorem e2e : True",
                        "priority": 25
                    })
                    .to_string(),
                ))
                .expect("create req")
        };
        let setting = "planner_can_create_tasks";
        operator_settings
            .set(setting, 0, &false.into())
            .await
            .unwrap();
        let mcp_create = || {
            Request::post("/mcp")
            .header(header::AUTHORIZATION, "Bearer tok-plan")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({"jsonrpc":"2.0", "id":7, "method":"tools/call", "params":{"name":"create_task","arguments":{}}}).to_string())).unwrap()
        };
        assert_eq!(call(app.clone(), mcp_create()).await.0, StatusCode::OK);
        operator_settings
            .set(setting, 1, &serde_json::Value::Null)
            .await
            .unwrap();
        let (status, _, body) = call(app.clone(), create_req()).await;
        assert_eq!(status, StatusCode::CREATED);
        let created: serde_json::Value = serde_json::from_slice(&body).expect("created json");
        assert_eq!(created["task_id"], "T-e2e");
        assert_eq!(created["owner_planner"], "PlanA");

        let policy_req = Request::builder()
            .method("POST")
            .uri("/api/tasks/T-e2e/policy")
            .header(header::AUTHORIZATION, "Bearer tok-plan")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"priority": 50, "tags": ["smoke"]}).to_string(),
            ))
            .expect("policy req");
        let (status, _, body) = call(app.clone(), policy_req).await;
        assert_eq!(status, StatusCode::OK);
        let policy_json: serde_json::Value = serde_json::from_slice(&body).expect("policy json");
        assert_eq!(policy_json["priority"], 50);
        assert_eq!(policy_json["tags"], serde_json::json!(["smoke"]));

        let guidance_req = Request::builder()
            .method("POST")
            .uri("/api/tasks/T-e2e/nodes/N-e2e/guidance")
            .header(header::AUTHORIZATION, "Bearer tok-plan")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"guidance": "use trivial"}).to_string(),
            ))
            .expect("guidance req");
        let (status, _, body) = call(app.clone(), guidance_req).await;
        assert_eq!(status, StatusCode::OK);
        let guidance_json: serde_json::Value =
            serde_json::from_slice(&body).expect("guidance json");
        assert_eq!(guidance_json["planner_guidance"], "use trivial");

        let catalogue = "/api/admin/goldbach/catalogue";
        let catalogue_get = |token: Option<&str>| {
            let mut request = Request::builder().uri(catalogue);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            request.body(Body::empty()).unwrap()
        };

        // The ordinary task created above is excluded, leaving an empty JSON object.
        let (status, _, body) = call(app.clone(), catalogue_get(Some("tok-host"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({})
        );

        let catalogue_post = |token: &str, payload: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri(catalogue)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let (status, _, _) = call(
            app.clone(),
            catalogue_post(
                "tok-host",
                serde_json::json!({
                    "task_id": "L-test",
                    "root_node_id": "N-goldbach",
                    "module_name": "Conjectures.Test.Goldbach",
                    "frozen_statement": "theorem catalogue_test : True",
                    "catalogue_paused": true,
                    "dispatch_enabled": false,
                    "priority": 25,
                    "tags": ["smoke"]
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        for (token, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("invalid"), StatusCode::UNAUTHORIZED),
            (Some("tok-ada"), StatusCode::FORBIDDEN),
        ] {
            let (status, _, body) = call(app.clone(), catalogue_get(token)).await;
            assert_eq!(status, expected);
            let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(error.get("L-test").is_none());
        }

        for token in ["tok-admin", "tok-host", "tok-plan"] {
            let (status, headers, body) = call(app.clone(), catalogue_get(Some(token))).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"L-test": {
                    "root": "N-goldbach", "dispatch_enabled": false, "priority": 25,
                    "catalogue_paused": true, "tags": ["smoke"]
                }})
            );
        }

        let (status, _, body) = call(
            app.clone(),
            catalogue_post("tok-host", serde_json::json!({"child_specs": []})),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(echoed["body"], r#"{"child_specs":[]}"#);

        for method in ["HEAD", "PUT"] {
            let request = Request::builder()
                .method(method)
                .uri(catalogue)
                .body(Body::empty())
                .unwrap();
            let (status, _, _) = call(app.clone(), request).await;
            assert_eq!(status, StatusCode::IM_A_TEAPOT);
        }

        let rolled_back_app = build_router(
            AppState::new(mock_registry_service(
                Duration::from_secs(2),
                HealthExtras {
                    l1_sandbox: "remote".to_string(),
                    unsafe_host_l1: false,
                    metacognition: false,
                },
            ))
            .with_routes([RouteGroup::Runtime].into_iter().collect())
            .with_fallback(Some(Arc::new(UpstreamEcho))),
        );
        let (status, _, _) = call(rolled_back_app, catalogue_get(Some("tok-host"))).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);

        // Wrong task_id on node route -> 404.
        let wrong_task_req = Request::builder()
            .method("POST")
            .uri("/api/tasks/T-other/nodes/N-e2e/guidance")
            .header(header::AUTHORIZATION, "Bearer tok-plan")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"guidance": "nope"}).to_string(),
            ))
            .expect("wrong task req");
        let (status, _, _) = call(app, wrong_task_req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn host_mcp_parity_tools_chain_enforces_rbac_schema_v2_filters_and_r2_rejection() {
        use pm_data::MockNodeWriteRepo;
        use pm_data::MockPlannerRepo;
        use pm_router::{build_router, AppState, McpControlService};
        use pm_service::auth::{AuthService, StaticMember, StaticTokenConfig};
        use pm_service::McpService;
        use serde_json::{json, Value};

        let mut cfg = StaticTokenConfig {
            host_token: Some("tok-host".to_string()),
            ..Default::default()
        };
        for (key, member, role) in [
            ("tok-ada", "Ada", "prover"),
            ("tok-plan", "PlanA", "planner"),
            ("tok-admin", "Ops", "admin"),
        ] {
            cfg.members.insert(
                key.to_string(),
                StaticMember {
                    member_id: member.to_string(),
                    roles: vec![role.to_string()],
                },
            );
        }
        let info = runtime_info(&unwired_config());
        let auth_repo = pm_data::MockRepo::new(info);
        let auth_svc = Arc::new(AuthService::new(auth_repo, cfg));
        let mut deployment = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_TOOLKIT_CATALOG",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/toolkit-catalog-v2.json"
                ),
            ),
        ]))
        .expect("deployment configuration");
        deployment.fallback_upstream = None;
        let mcp_svc = Arc::new(McpService::new(
            MockNodeWriteRepo::new(),
            load_mcp_config(&deployment).unwrap(),
        ));
        let operator_settings = Arc::new(pm_service::AdminSettingsService::new(
            MockPlannerRepo::new(),
            true,
        ));
        let host_mcp: Arc<dyn McpControlService> =
            Arc::new(HostMcpService::new(auth_svc, mcp_svc, operator_settings));
        let read_service: Arc<dyn ReadService> = mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        );
        let app = build_router(
            AppState::new(read_service)
                .with_mcp_service(Some(host_mcp))
                .with_routes(RouteGroup::ALL.into_iter().collect()),
        );

        let tool_call = |name: &'static str, arguments: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
        };
        let parse_tool = |reply: &Value| -> Value {
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .expect("tool content text");
            serde_json::from_str(text).expect("tool JSON payload")
        };

        // 1. Prover discovery exposes check_route_barriers and the complete Schema v2
        //    search schema, but never the planner-only promotion validator.
        let prover_list = mcp_call(
            &app,
            "tok-ada",
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
        let prover_tools = prover_list["result"]["tools"].as_array().unwrap();
        assert!(prover_tools
            .iter()
            .any(|tool| tool["name"] == "check_route_barriers"));
        assert!(!prover_tools
            .iter()
            .any(|tool| tool["name"] == "validate_parity_promotion"));
        let search = prover_tools
            .iter()
            .find(|tool| tool["name"] == "search_toolkit_catalog")
            .expect("search_toolkit_catalog schema");
        for key in [
            "family_id",
            "parity_class",
            "shift_regime",
            "representation_kind",
            "target_shift_regime",
        ] {
            assert!(
                search["inputSchema"]["properties"].get(key).is_some(),
                "search schema missing {key}"
            );
        }
        assert_eq!(search["inputSchema"]["required"], json!(["query"]));
        let planner_list = mcp_call(
            &app,
            "tok-plan",
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        )
        .await;
        let validate = planner_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "validate_parity_promotion")
            .expect("planner validate_parity_promotion schema");
        assert!(validate["inputSchema"]["properties"]
            .get("candidate")
            .is_some());
        assert!(validate["inputSchema"]["properties"]
            .get("active_task_family_ids")
            .is_some());

        // 2. Schema v2 filters + uniformity_warning + ledger barrier_hits over MCP.
        let filtered = mcp_call(
            &app,
            "tok-ada",
            &tool_call(
                "search_toolkit_catalog",
                json!({
                    "query": "reflected Mobius Liouville parity",
                    "family_id": "parity725-family-a",
                    "parity_class": "breaks_reflected_hN",
                    "shift_regime": "fixed_h",
                    "representation_kind": "dirichlet_conv",
                    "target_shift_regime": "reflected_all_even_N"
                }),
            ),
        )
        .await;
        assert_eq!(filtered["result"]["isError"], false);
        let payload = parse_tool(&filtered);
        assert_eq!(payload["schema_version"], 2);
        let entries = payload["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "parity-reflect-1");
        assert_eq!(entries[0]["representation_kind"], "dirichlet_conv");
        assert!(payload["uniformity_warning"].as_str().is_some());
        assert!(payload["barrier_hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["id"] == "F-SN-010"));

        // 3. only_importable=true never returns research_reference / literature_caveated.
        let importable = mcp_call(
            &app,
            "tok-ada",
            &tool_call(
                "search_toolkit_catalog",
                json!({"query": "reflected parity", "only_importable": true}),
            ),
        )
        .await;
        let importable_payload = parse_tool(&importable);
        let entries = importable_payload["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "parity-kit");
        for entry in entries {
            assert_ne!(entry["reuse_mode"], "research_reference");
            assert_ne!(entry["reuse_mode"], "literature_caveated");
        }

        // 4. check_route_barriers works for prover and admin and applies scope filtering.
        let barrier = mcp_call(
            &app,
            "tok-ada",
            &tool_call(
                "check_route_barriers",
                json!({
                    "route_description": "reflected Mobius Liouville parity",
                    "parity_class": "breaks_reflected_hN",
                    "shift_regime": "fixed_h"
                }),
            ),
        )
        .await;
        assert_eq!(barrier["result"]["isError"], false);
        let barrier_payload = parse_tool(&barrier);
        assert_eq!(barrier_payload["red_flag"], true);
        assert_eq!(
            barrier_payload["ledger_snapshot_sha256"],
            "f76f4d8c61116db5c91908e96638cf31bb3052b11461dcf8a200a432b492342c"
        );
        assert!(barrier_payload["barrier_hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["id"] == "F-SN-010"));
        let off_scope = mcp_call(
            &app,
            "tok-admin",
            &tool_call(
                "check_route_barriers",
                json!({
                    "route_description": "reflected Mobius Liouville parity",
                    "parity_class": "harman_type_ii",
                    "shift_regime": "fixed_h"
                }),
            ),
        )
        .await;
        let off_scope_payload = parse_tool(&off_scope);
        assert!(!off_scope_payload["barrier_hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["id"] == "F-SN-010"));
        assert!(off_scope_payload["filtered_out_by_scope"].as_u64().unwrap() > 0);

        // 5. Promotion validation: prover 403-equivalent, planner/admin get structured decisions,
        //    and R2 hollow reductions are rejected with machine-readable codes.
        let clean = json!({
            "candidate_id": "parity-candidate-clean",
            "family_id": "parity725-family-a",
            "parity_class": "harman_type_ii",
            "shift_regime": "reflected_all_even_N",
            "representation_kind": "dirichlet_conv",
            "source_sha256": "1".repeat(64),
            "config_sha256": "2".repeat(64),
            "report_sha256": "3".repeat(64),
            "lean_reduction_skeleton": "theorem reduction : True := trivial",
            "route_description": "finite combinatorial parallelogram identity for a rectangular grid",
            "missing_inputs": [{
                "text": "Classical Finset cardinality lemma",
                "tier": "R0_classical_established",
                "isolated": false
            }]
        });
        let denied = mcp_call(
            &app,
            "tok-ada",
            &tool_call("validate_parity_promotion", json!({"candidate": clean})),
        )
        .await;
        assert_eq!(denied["error"]["code"], -32003);

        let mut r2_hollow = clean.clone();
        r2_hollow["candidate_id"] = json!("parity-candidate-r2-hollow");
        r2_hollow["family_id"] = json!("parity725-family-r2");
        r2_hollow["parity_class"] = json!("breaks_reflected_hN");
        r2_hollow["shift_regime"] = json!("reflected_all_even_N");
        r2_hollow["route_description"] =
            json!("reflected Mobius Liouville fixed-shift parity reduction");
        r2_hollow["missing_inputs"] = json!([{
            "text": "Uniform reflected estimate for fixed shifts and all sufficiently large even N",
            "tier": "R2_open_or_unproved_conjecture",
            "isolated": false
        }]);
        let r2_reply = mcp_call(
            &app,
            "tok-plan",
            &tool_call("validate_parity_promotion", json!({"candidate": r2_hollow})),
        )
        .await;
        assert_eq!(r2_reply["result"]["isError"], false);
        let r2_payload = parse_tool(&r2_reply);
        assert_eq!(r2_payload["promoted"], false);
        assert_eq!(r2_payload["tier"], "insufficient_evidence");
        let codes: Vec<&str> = r2_payload["rejection_codes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(codes.contains(&"unisolated_r2_missing_input"), "{codes:?}");
        assert!(codes.contains(&"blocking_barrier_hits"), "{codes:?}");

        let planner_clean = mcp_call(
            &app,
            "tok-plan",
            &tool_call("validate_parity_promotion", json!({"candidate": clean})),
        )
        .await;
        let planner_payload = parse_tool(&planner_clean);
        assert_eq!(planner_payload["promoted"], true);
        assert_eq!(planner_payload["tier"], "R0_classical_established");
        assert_eq!(planner_payload["read_only"], true);

        let admin_clean = mcp_call(
            &app,
            "tok-admin",
            &tool_call(
                "validate_parity_promotion",
                json!({"candidate_json": clean.to_string()}),
            ),
        )
        .await;
        let admin_payload = parse_tool(&admin_clean);
        assert_eq!(admin_payload["promoted"], true);
        assert_eq!(
            admin_payload["ledger_snapshot_sha256"],
            "f76f4d8c61116db5c91908e96638cf31bb3052b11461dcf8a200a432b492342c"
        );
    }

    #[tokio::test]
    async fn host_mcp_success_case_search_chain_loads_env_index_and_masks_grh() {
        use pm_data::MockNodeWriteRepo;
        use pm_data::MockPlannerRepo;
        use pm_router::{build_router, AppState, McpControlService};
        use pm_service::auth::{AuthService, StaticMember, StaticTokenConfig};
        use pm_service::mcp::{SuccessCaseCorpus, SUCCESS_CASE_INDEX_ENV};
        use pm_service::McpService;
        use serde_json::{json, Value};

        let mut cfg = StaticTokenConfig {
            host_token: Some("tok-host".to_string()),
            ..Default::default()
        };
        for (key, member, role) in [
            ("tok-ada", "Ada", "prover"),
            ("tok-plan", "PlanA", "planner"),
            ("tok-admin", "Ops", "admin"),
        ] {
            cfg.members.insert(
                key.to_string(),
                StaticMember {
                    member_id: member.to_string(),
                    roles: vec![role.to_string()],
                },
            );
        }
        let info = runtime_info(&unwired_config());
        let auth_repo = pm_data::MockRepo::new(info);
        let auth_svc = Arc::new(AuthService::new(auth_repo, cfg));

        // Point PM_SUCCESS_CORPUS_INDEX at a fixture index, then build the MCP config
        // through the production wiring path (`load_mcp_config` -> McpConfig::default()).
        let path = std::env::temp_dir().join(format!(
            "pm-success-host-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, SuccessCaseCorpus::builtin_index_json()).expect("write env index");
        std::env::set_var(SUCCESS_CASE_INDEX_ENV, &path);
        let mut deployment = HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh",
        )]))
        .expect("deployment configuration");
        deployment.fallback_upstream = None;
        let mcp_config = load_mcp_config(&deployment).expect("mcp config");
        std::env::remove_var(SUCCESS_CASE_INDEX_ENV);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            mcp_config.success_cases.source,
            format!("env:{SUCCESS_CASE_INDEX_ENV}")
        );
        assert!(mcp_config.success_cases.warning.is_none());

        let mcp_svc = Arc::new(McpService::new(MockNodeWriteRepo::new(), mcp_config));
        let operator_settings = Arc::new(pm_service::AdminSettingsService::new(
            MockPlannerRepo::new(),
            true,
        ));
        let host_mcp: Arc<dyn McpControlService> =
            Arc::new(HostMcpService::new(auth_svc, mcp_svc, operator_settings));
        let read_service: Arc<dyn ReadService> = mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        );
        let app = build_router(
            AppState::new(read_service)
                .with_mcp_service(Some(host_mcp))
                .with_routes(RouteGroup::ALL.into_iter().collect()),
        );

        let tool_call = |name: &'static str, arguments: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
        };
        let parse_tool = |reply: &Value| -> Value {
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .expect("tool content text");
            serde_json::from_str(text).expect("tool JSON payload")
        };

        // 1. Every authenticated non-verifier role sees the new tool and its full schema.
        for token in ["tok-ada", "tok-plan", "tok-admin"] {
            let list = mcp_call(
                &app,
                token,
                &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            )
            .await;
            let tools = list["result"]["tools"].as_array().unwrap();
            let search = tools
                .iter()
                .find(|tool| tool["name"] == "search_success_cases")
                .unwrap_or_else(|| panic!("{token} must see search_success_cases"));
            for key in [
                "query",
                "techniques",
                "exclude_grh",
                "proof_role",
                "target_profile",
                "limit",
                "offset",
            ] {
                assert!(
                    search["inputSchema"]["properties"].get(key).is_some(),
                    "search_success_cases schema missing {key}"
                );
            }
            assert_eq!(search["inputSchema"]["properties"]["limit"]["maximum"], 50);
            assert_eq!(search["inputSchema"]["required"], json!([]));
        }
        let planner_list = mcp_call(
            &app,
            "tok-plan",
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        )
        .await;
        assert!(planner_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "validate_parity_promotion"));

        // 2. Prover call through POST /mcp: technique filter + exclude_grh=true zero leakage.
        let masked = mcp_call(
            &app,
            "tok-ada",
            &tool_call(
                "search_success_cases",
                json!({"techniques": ["selberg_sieve"], "exclude_grh": true, "limit": 50}),
            ),
        )
        .await;
        assert_eq!(masked["result"]["isError"], false, "{masked}");
        let payload = parse_tool(&masked);
        assert_eq!(
            payload["index_source"],
            format!("env:{SUCCESS_CASE_INDEX_ENV}")
        );
        assert_eq!(payload["using_builtin_fixture"], false);
        assert_eq!(payload["corpus"]["files_indexed"], 10);
        assert_eq!(payload["total_matches"], 3);
        for case in payload["cases"].as_array().unwrap() {
            assert_eq!(case["unconditional"], true);
            assert_eq!(case["assumes_grh"], false);
            assert_eq!(case["assumes_rh"], false);
            assert_eq!(case["assumes_eh"], false);
            assert!(!case["decl_name"]
                .as_str()
                .unwrap()
                .contains("elliott_halberstam"));
        }
        // Without the filter the EH-conditional Selberg case is visible.
        let unmasked = mcp_call(
            &app,
            "tok-ada",
            &tool_call(
                "search_success_cases",
                json!({"techniques": ["selberg_sieve"], "limit": 50}),
            ),
        )
        .await;
        let unmasked_payload = parse_tool(&unmasked);
        assert_eq!(unmasked_payload["total_matches"], 4);
        assert!(unmasked_payload["cases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|case| case["assumes_eh"] == true && case["unconditional"] == false));

        // 3. Target-profile ranking + query + exclude_grh through the planner token:
        //    GRH/RH-only Major-arc precedents must not leak.
        let conditional = mcp_call(
            &app,
            "tok-plan",
            &tool_call(
                "search_success_cases",
                json!({
                    "query": "siegel major arc",
                    "target_profile": "strong_goldbach_reflected_parity",
                    "limit": 50
                }),
            ),
        )
        .await;
        let conditional_payload = parse_tool(&conditional);
        assert!(conditional_payload["total_matches"].as_u64().unwrap() >= 2);
        let masked_major = mcp_call(
            &app,
            "tok-plan",
            &tool_call(
                "search_success_cases",
                json!({
                    "query": "siegel major arc",
                    "target_profile": "strong_goldbach_reflected_parity",
                    "exclude_grh": true,
                    "limit": 50
                }),
            ),
        )
        .await;
        let masked_major_payload = parse_tool(&masked_major);
        assert_eq!(masked_major_payload["total_matches"], 0);
        assert_eq!(masked_major_payload["cases"], json!([]));

        // 4. Admin token: ranked profiles keep only unconditional cases when masked.
        let ranked = mcp_call(
            &app,
            "tok-admin",
            &tool_call(
                "search_success_cases",
                json!({
                    "target_profile": "strong_goldbach_reflected_parity",
                    "exclude_grh": true,
                    "limit": 50
                }),
            ),
        )
        .await;
        let ranked_payload = parse_tool(&ranked);
        assert_eq!(ranked_payload["total_matches"], 13);
        let cases = ranked_payload["cases"].as_array().unwrap();
        assert_eq!(cases[0]["decl_name"], "vaughan_bilinear_large_sieve_energy");
        for case in cases {
            assert_eq!(case["unconditional"], true);
            assert_eq!(case["assumes_grh"], false);
            assert_eq!(case["assumes_rh"], false);
            assert_eq!(case["assumes_eh"], false);
        }

        // 5. Invalid technique names are tool errors over the full chain.
        let bad = mcp_call(
            &app,
            "tok-ada",
            &tool_call("search_success_cases", json!({"techniques": ["nope"]})),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
    }
}
