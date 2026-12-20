use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use pm_data::{queue_channel_for_schema, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_router::RouterTelemetry;
use serde_json::{json, Value};
use tokio::sync::watch;

use super::{build_host_router, call, lookup, HostConfig};
use crate::background::{spawn_reclaimer_loop, BackgroundTasks, HostTelemetry};

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn verifier_control_plane_end_to_end_and_route_toggle_rollback() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_verifier_host_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();

    let enabled = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "verifiers,metrics"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "0"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "alice:tok-verifier:trusted_verifier;\
             bob:tok-replica:trusted_verifier;\
             ops:tok-admin:admin",
        ),
    ]))
    .unwrap();
    let rolled_back = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "runtime"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "0"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "alice:tok-verifier:trusted_verifier",
        ),
    ]))
    .unwrap();
    let fixture = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let test = local.spawn_local(check_verifier_control_plane(enabled, rolled_back, fixture));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_verifier_control_plane(
    enabled: HostConfig,
    rolled_back: HostConfig,
    fixture: PgPoolConfig,
) {
    let pool = PgPoolHandle::connect(&fixture).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, status, job_class, memory_tier, source,
             required_replicas, max_attempts, trust_tier, created_at
         ) VALUES (
             'vj_e2e_1', 'L1', 'lean', 'QUEUED', 'SHORT', '8g',
             'theorem demo : True := trivial', 2, 3, 'AUTHORITATIVE', 100.0
         )",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Phase 2 enabled (`verifiers,metrics`): full worker lifecycle served natively in Rust.
    let enabled_app = build_host_router(&enabled).await.unwrap();

    for (worker, token, duration_ms, expected_status) in [
        ("w-e2e", "tok-verifier", 88, "QUEUED"),
        ("w-e2e-replica", "tok-replica", 131, "DONE"),
    ] {
        let post = |uri: &str, body: Value| {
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
            json!({
                "worker_id": worker,
                "backend": "lean",
                "worker_version": "2.14.0",
                "max_concurrency": 2,
                "capabilities": {"protocol_version": 2, "kinds": ["L1", "AXIOMS"]}
            }),
        );
        let (status, _, body) = call(enabled_app.clone(), heartbeat).await;
        assert_eq!(status, StatusCode::OK);
        let hb: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(hb["worker_id"], worker);
        assert_eq!(hb["ok"], true);
        let claim = post(
            "/api/verifiers/jobs/claim",
            json!({
                "worker_id": worker,
                "backend": "lean",
                "kinds": ["L1"],
                "classes": ["SHORT"]
            }),
        );
        let (status, _, body) = call(enabled_app.clone(), claim).await;
        assert_eq!(status, StatusCode::OK);
        let claimed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(claimed["job"]["job_id"], "vj_e2e_1");
        let complete = post(
            "/api/verifiers/jobs/vj_e2e_1/complete",
            json!({
                "worker_id": worker,
                "lease_epoch": claimed["job"]["lease_epoch"],
                "artifact_sha256": "a".repeat(64),
                "result": {
                    "ok": true,
                    "guard_ok": true,
                    "backend": "lean",
                    "compiler_checked": true,
                    "duration_ms": duration_ms,
                    "peak_rss_mb": duration_ms + 100
                }
            }),
        );
        let (status, _, body) = call(enabled_app.clone(), complete).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["ok"], true);

        let (job_status, replicas_raw): (String, String) = sqlx::query_as(
            "SELECT status, replicas FROM verification_jobs WHERE job_id = 'vj_e2e_1'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(job_status, expected_status);
        let replicas: Vec<Value> = serde_json::from_str(&replicas_raw).unwrap();
        assert_eq!(replicas.last().unwrap()["artifact_sha256"], "a".repeat(64));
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
    assert!(text.contains("proofmesh_verification_jobs{memory_tier=\"8g\",status=\"DONE\"} 1"));
    assert!(text.contains("proofmesh_verifier_workers{state=\"online\"} 2"));
    assert!(text.contains("proofmesh_rust_http_requests_total "));

    // 2. Disabling `verifiers` leaves `/api/verifiers/heartbeat` unregistered (404).
    let rolled_back_app = build_host_router(&rolled_back).await.unwrap();
    let hb_disabled = Request::builder()
        .method("POST")
        .uri("/api/verifiers/heartbeat")
        .header(header::AUTHORIZATION, "Bearer tok-verifier")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"worker_id": "w-e2e", "backend": "lean"}).to_string(),
        ))
        .expect("hb disabled req");
    let (status, _, _) = call(rolled_back_app, hb_disabled).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    pool.close().await;
}

#[tokio::test]
async fn background_reclaimer_reclaims_expired_job_and_shuts_down_gracefully() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_bg_reclaim_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.0,
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO verifier_workers(
             worker_id, trusted, member_id, backend, max_concurrency, active_jobs, last_heartbeat_at
         ) VALUES ('w-dead', 1, 'alice', 'lean', 2, 1, 1.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, status, source, worker_id, lease_epoch,
             lease_expires_at, attempts, max_attempts, created_at, started_at
         ) VALUES (
             'vj_expired_bg', 'L1', 'lean', 'CLAIMED', 'theorem bg : True := trivial',
             'w-dead', 1, 1.0, 1, 3, 1.0, 1.0
         )",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_attempts(job_id, epoch, worker_id, wait_seconds, retry)
         VALUES ('vj_expired_bg', 1, 'w-dead', 0.0, 0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let telemetry = Arc::new(HostTelemetry::new(Arc::new(RouterTelemetry::new()), None));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = spawn_reclaimer_loop(
        repo,
        Duration::from_millis(20),
        telemetry.clone(),
        shutdown_rx,
    );
    let tasks = BackgroundTasks::new(shutdown_tx, vec![handle]);

    tokio::time::timeout(Duration::from_secs(5), async {
        while telemetry.snapshot().reclaimed_items_total == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background reclaimer should reclaim expired job");

    let snap = telemetry.snapshot();
    assert!(snap.reclaim_leader_runs_total >= 1);
    assert_eq!(snap.reclaimed_items_total, 1);

    let reclaimed_status: String =
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id = 'vj_expired_bg'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(reclaimed_status, "QUEUED");
    let active_jobs: i32 =
        sqlx::query_scalar("SELECT active_jobs FROM verifier_workers WHERE worker_id = 'w-dead'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(active_jobs, 0);

    tokio::time::timeout(Duration::from_secs(2), tasks.shutdown())
        .await
        .expect("background reclaimer should shut down cleanly");

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
