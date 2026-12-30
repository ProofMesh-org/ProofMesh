mod admin_node_pg;
mod catalog_leaderboard;
mod count_counterexample_pg;
mod github_account_pg;
mod lease_clock_pg;
mod live_singleflight;
mod model_tiers_pg;
mod multi_merge_pg;
mod presence_pg;
mod proof_tree_pages;
mod task_http;
mod tier_reload_pg;
mod verifiers_admin_pg;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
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

pub(crate) async fn create_test_schema(admin: &pm_data::PgPoolHandle, prefix: &str) -> String {
    const MAX_PG_IDENT_LEN: usize = 63;
    // `queue_channel_for_schema` prepends `"pmq_"` (4 bytes) and falls back to the global
    // channel when `schema.len() + 4 > MAX_PG_IDENT_LEN`.
    const MAX_SCHEMA_LEN: usize = MAX_PG_IDENT_LEN - 4;
    // `prefix` + `'_'` + 32-char UUID hex must fit inside `MAX_SCHEMA_LEN` (59 bytes).
    const MAX_PREFIX_LEN: usize = 26;

    let mut bytes = prefix.bytes();
    assert!(
        !prefix.is_empty()
            && prefix.len() <= MAX_PREFIX_LEN
            && bytes
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "invalid PostgreSQL test schema prefix (must be 1..={MAX_PREFIX_LEN} lowercase ASCII/digit/underscore): {prefix:?}"
    );
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("{prefix}_{suffix}");
    assert!(
        schema.len() <= MAX_SCHEMA_LEN,
        "schema exceeds {MAX_SCHEMA_LEN} bytes (leaves room for pmq_ channel prefix): {schema}"
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    schema
}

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
        trust_proxy_hops: 0,
        routes: RouteGroup::PHASE_ONE.into_iter().collect(),
        timeout: Duration::from_secs(5),
        traffic: Default::default(),
        public_live_cache: Duration::from_secs(2),
        private_live_cache: Duration::from_secs(2),
        l1_sandbox: "remote".to_string(),
        unsafe_host_l1: false,
        tier_overrides: Vec::new(),
        member_tier_overrides: BTreeMap::new(),
        tier_overrides_file: None,
        allow_unwired: true,
        metacognition: false,
        client_artifacts_hosted: false,
        installer_origin: None,
        installer_channel: None,
        build_commit: None,
        deployed_at: None,
        github_login: false,
        open_registration: false,
        github_client_id: None,
        github_origin: None,
        github_client_secret: None,
        public_dashboard: true,
        host_token: None,
        member_tokens: Vec::new(),
        pg_schema: None,
        pg_max_connections: 8,
        pg_read_max_connections: None,
        pg_statement_timeout: None,
        backend: "lean".to_string(),
        reclaim_interval: Duration::from_secs(5),
        background_tasks: false,
        background_lock_file: None,
        mcp_lease_ttl: Duration::from_secs(1800),
        lease_reclaim_cooldown_secs: 300,
        lease_preemption_enabled: false,
        lease_preemption_hold_threshold_secs: 3600,
        lease_preemption_grace_secs: 1800,
        lease_preemption_claim_window_secs: 1800,
        dispatch_guard_ttl: Some(Duration::from_secs(
            pm_domain::projects::DEFAULT_DISPATCH_GUARD_TTL_SECS,
        )),
        max_active_leases_per_member: None,
        max_active_leases_per_planner: None,
        release_after_submit: false,
        planner_can_create_tasks: true,
        scoring_mode: Default::default(),
        points_service_url: None,
        points_service_token: None,
        pmev_settlement_token: None,
        pmev_max_member_large_inflight: pm_domain::DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT,
        pmev_max_global_dag_inflight: pm_domain::DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT,
        external_verifier: None,
        delivery_verifiers: Vec::new(),
        verifier_stats_pools: Default::default(),
        verifier_quarantine_token: None,
        verifier_router_terminal_token: None,
        formal_compute: None,
        multi_merge: None,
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
        via_pat: false,
    }
}

async fn run_with_pg_pool<F, Fut>(prefix: &str, f: F)
where
    F: FnOnce(pm_data::PgPoolHandle, pm_data::PgPoolConfig) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    use pm_data::{PgPoolConfig, PgPoolHandle};

    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    let dsn = match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => dsn,
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => return,
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("{prefix}_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
            pm_data::apply_schema_migrations(
                &pool,
                &pm_data::load_schema_bundle().unwrap(),
                pm_router::now_seconds(),
            )
            .await
            .unwrap();
            f(pool.clone(), fixture_config).await;
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

fn pg_registry_service(
    pool: pm_data::PgPoolHandle,
    ttl: Duration,
    health_extras: HealthExtras,
) -> Arc<RegistryService<pm_data::PgRepositories, pm_data::PgSystemRepository>> {
    let info = runtime_info(&unwired_config());
    let registry = ServiceRegistry::new(
        pm_data::PgRepositories::new(pool.clone()),
        pm_data::PgSystemRepository::new(pool, info),
        token_config(&unwired_config()),
        TierConfig::default(),
    );
    Arc::new(RegistryService::new(Arc::new(registry), ttl, health_extras))
}

#[tokio::test]
async fn health_reports_verifier_extras() {
    run_with_pg_pool("pm_host_health", |pool, _| async move {
        let service = pg_registry_service(
            pool,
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
    })
    .await;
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

    cache.invalidate();
    let (updated, hit) = cache.get_or_load(async { Ok(snapshot(2)) }).await.unwrap();
    assert!(!hit);
    assert_eq!(updated.etag, snapshot(2).etag);

    let disabled = SnapshotCache::new(Duration::ZERO);
    for n in 1..=2 {
        let (fresh, hit) = disabled
            .get_or_load(async move { Ok(snapshot(n)) })
            .await
            .unwrap();
        assert!(!hit);
        assert_eq!(fresh.etag, snapshot(n).etag);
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
    assert_eq!(config.private_live_cache, Duration::from_secs(2));
    assert!(!config.unsafe_host_l1);
    assert!(config.tier_overrides.is_empty());
    assert!(config.member_tier_overrides.is_empty());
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
        "/api/web/bootstrap",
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
async fn startup_schema_migrations_check_passes_healthy_and_fails_fast_on_missing_or_drift() {
    use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};

    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    let dsn = match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => dsn,
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => return,
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_host_mig_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
            pm_data::apply_schema_migrations(
                &pool,
                &pm_data::load_schema_bundle().unwrap(),
                pm_router::now_seconds(),
            )
            .await
            .unwrap();
            let repo = PgRepositories::new(pool.clone());

            sqlx::query("DELETE FROM schema_migrations")
                .execute(pool.pool())
                .await
                .unwrap();
            let err = verify_startup_schema_migrations(repo.clone())
                .await
                .unwrap_err();
            assert!(err.contains("baseline"));

            let definitions = pm_data::load_schema_bundle().unwrap().migrations;
            sqlx::query(
                "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
                 VALUES (0, $1, 10.0, '')",
            )
            .bind(pm_domain::SCHEMA_MIGRATION_BASELINE_NAME)
            .execute(pool.pool())
            .await
            .unwrap();
            let err = verify_startup_schema_migrations(repo.clone())
                .await
                .unwrap_err();
            assert!(err.contains("missing required versions"));

            for def in &definitions {
                sqlx::query(
                    "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
                     VALUES ($1, $2, 11.0, $3)",
                )
                .bind(def.version)
                .bind(&def.name)
                .bind(pm_service::account::migration_checksum(&def.name, &def.sql))
                .execute(pool.pool())
                .await
                .unwrap();
            }
            let report = verify_startup_schema_migrations(repo.clone())
                .await
                .expect("healthy migrations");
            assert_eq!(report.recorded.len(), definitions.len() + 1);

            sqlx::query("UPDATE schema_migrations SET checksum = 'drifted' WHERE version = 1")
                .execute(pool.pool())
                .await
                .unwrap();
            let err = verify_startup_schema_migrations(repo).await.unwrap_err();
            assert!(err.contains("version 1"));
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
