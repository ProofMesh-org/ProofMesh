mod gateway_pg;
mod github_account_pg;
#[cfg(unix)]
mod goldbach_sync_backoff;
mod mcp_planner_pg;
mod oauth_pg;
mod settings_pg;
mod toolkit_pg;
mod worker_http;

use std::collections::{BTreeMap, BTreeSet};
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
        signature_index: None,
        toolkit_catalog: None,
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
    let mut first = None;
    while let Some(reply) = requests.join_next().await {
        let (item, hit) = reply.unwrap();
        assert_eq!(item.etag, snapshot(1).etag);
        let bytes = item.json_bytes().unwrap();
        let original = first.get_or_insert_with(|| bytes.clone());
        assert_eq!(bytes.as_ptr(), original.as_ptr());
        assert_eq!(bytes.as_ref(), br#"{"online":{"total_nodes":1}}"#);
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
async fn anonymous_live_expiry_changes_bytes_even_when_weak_etag_matches() {
    let cache = SnapshotCache::new(Duration::from_millis(10));
    let view = |time| {
        let payload = serde_json::json!({"runtime":{"server_time":time}});
        LiveSnapshot {
            etag: pm_service::live::snapshot_etag(&payload, true),
            payload,
        }
    };
    let (first, _) = cache.get_or_load(async { Ok(view(1)) }).await.unwrap();
    let retained = first.json_bytes().unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    let (next, hit) = cache.get_or_load(async { Ok(view(2)) }).await.unwrap();
    assert!(!hit);
    assert_eq!(first.etag, next.etag);
    assert_eq!(retained.as_ref(), br#"{"runtime":{"server_time":1}}"#);
    assert_eq!(
        next.json_bytes().unwrap().as_ref(),
        br#"{"runtime":{"server_time":2}}"#
    );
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
        let payload: serde_json::Value =
            serde_json::from_slice(&live.json_bytes().unwrap()).unwrap();
        assert_eq!(payload["runtime"]["server_time"], expected);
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
    let payload: serde_json::Value = serde_json::from_slice(&online.json_bytes().unwrap()).unwrap();
    assert!(payload.get("runtime").is_none());
    assert!(payload.get("online").is_some());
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
            .get_or_load(async { Err(pm_domain::DomainError::ServiceUnavailable("retry".into())) })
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
fn native_decomposition_requires_the_worker_runner() {
    let mut host = unwired_config();
    host.background_tasks = true;
    assert!(!host.runs_native_verification());
    assert!(!load_mcp_config(&host).unwrap().native_decomposition);
    host.database_url = Some("postgresql:///proofmesh".into());
    host.background_tasks = false;
    assert!(!host.runs_native_verification());
    assert!(!load_mcp_config(&host).unwrap().native_decomposition);
    host.background_tasks = true;
    assert!(host.runs_native_verification());
    assert!(load_mcp_config(&host).unwrap().native_decomposition);

    assert!(HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
        ("PROOFMESH_RUST_NATIVE_VERIFICATION", "1"),
    ]))
    .is_err());
    assert!(HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_RUST_ALLOW_UNWIRED", "1"),
        ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "1"),
        ("PROOFMESH_RUST_NATIVE_VERIFICATION", "1"),
    ]))
    .is_err());
    assert!(HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "1"),
        ("PROOFMESH_RUST_NATIVE_VERIFICATION", "1"),
    ]))
    .is_ok());
    assert!(HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "1"),
        ("PROOFMESH_RUST_NATIVE_VERIFICATION", "  "),
    ]))
    .is_ok());
    for raw in ["0", "false", "no", "off", "enabled"] {
        let err = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_BACKGROUND_TASKS", "1"),
            ("PROOFMESH_RUST_NATIVE_VERIFICATION", raw),
        ]))
        .expect_err("disabling or invalid native verification flag must be rejected");
        assert!(
            err.contains("PROOFMESH_RUST_NATIVE_VERIFICATION"),
            "unexpected error for {raw:?}: {err}"
        );
    }
}

#[test]
fn catalog_loading_rejects_missing_signature_index() {
    let mut host = unwired_config();
    assert!(load_mcp_config(&host).is_ok());
    host.signature_index = Some("missing-signatures.json".into());
    assert!(load_mcp_config(&host).is_err());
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
// The route set is parsed at startup; this pins "the set decides which
// handler serves", not runtime hot-switching.
async fn route_set_decides_which_handler_serves() {
    let taken_over = {
        let mut config = unwired_config();
        config.routes = [RouteGroup::Health].into_iter().collect();
        build_host_router(&config).await.expect("router")
    };
    let (status, _, _) = call(taken_over, request("/api/health")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let disabled = {
        let mut config = unwired_config();
        config.routes = BTreeSet::new();
        build_host_router(&config).await.expect("router")
    };
    let (status, _, body) = call(disabled, request("/api/health")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(payload["error"], "route_not_taken_over");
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
        build_router, AppState, MetricsService, RouterTelemetry, VerifierControlService,
    };
    use pm_service::auth::AuthService;
    use pm_service::VerifierService;

    use crate::background::HostTelemetry;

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

    // 1. Phase 2 enabled (`verifiers,metrics`): full worker lifecycle served natively in Rust.
    let enabled_app = build_router(
        AppState::new(read_service.clone())
            .with_metrics_service(Some(metrics_svc.clone()))
            .with_verifier_service(Some(verifier_ctrl.clone()))
            .with_telemetry(router_telemetry.clone())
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
                serde_json::from_str::<serde_json::Value>(job.replicas.last().unwrap()).unwrap()
                    ["artifact_sha256"],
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
    assert!(text.contains("proofmesh_verification_jobs{memory_tier=\"8g\",status=\"QUEUED\"} 1"));
    assert!(text.contains("proofmesh_verifier_workers{state=\"online\"} 2"));
    assert!(text.contains("proofmesh_rust_http_requests_total "));

    // 2. Disabling `verifiers` leaves `/api/verifiers/heartbeat` unregistered (404).
    let rolled_back_app = build_router(
        AppState::new(read_service)
            .with_metrics_service(Some(metrics_svc))
            .with_verifier_service(Some(verifier_ctrl))
            .with_telemetry(router_telemetry)
            .with_routes(RouteGroup::PHASE_ONE.into_iter().collect()),
    );
    let hb_disabled = Request::builder()
        .method("POST")
        .uri("/api/verifiers/heartbeat")
        .header(header::AUTHORIZATION, "Bearer tok-verifier")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"worker_id": "w-e2e", "backend": "lean"}).to_string(),
        ))
        .expect("hb disabled req");
    let (status, _, _) = call(rolled_back_app, hb_disabled).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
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
async fn admin_settings_route_fails_closed_when_unwired_or_disabled() {
    use axum::http::header;
    use pm_router::{build_router, AppState};
    use pm_service::auth::{StaticMember, StaticTokenConfig};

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
    let get = |token: &str| {
        Request::builder()
            .uri("/api/admin/settings")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("get request")
    };

    // Without a wired settings service the route fails closed with 503.
    let unwired_app = build_router(
        AppState::new(read_service).with_routes([RouteGroup::AdminControl].into_iter().collect()),
    );
    let (status, _, _) = call(unwired_app, get("tok-admin")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Dropping the AdminControl group leaves the route unregistered (404).
    let rolled_back_app = build_router(
        AppState::new(mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "remote".to_string(),
                unsafe_host_l1: false,
                metacognition: false,
            },
        ))
        .with_routes(RouteGroup::PHASE_ONE.into_iter().collect()),
    );
    let (status, _, _) = call(rolled_back_app, get("tok-admin")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
