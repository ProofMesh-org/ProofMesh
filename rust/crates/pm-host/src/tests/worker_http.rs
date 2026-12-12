use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
async fn rust_worker_http_roundtrip() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_worker_http_{}_{}",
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
        ("PROOFMESH_RUST_ROUTES", "verifiers,live"),
        ("PROOFMESH_RUST_PUBLIC_DASHBOARD", "1"),
        ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "60"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Alice:worker-fixture:draft_verifier",
        ),
    ]))
    .unwrap();
    let local = tokio::task::LocalSet::new();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let test = local.spawn_local(check_worker(config, fixture_config));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_worker(config: HostConfig, fixture_config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id,priority) VALUES
        ('mine','L1','lean','',1,'DRAFT','Alice',1),('other','L1','lean','',1,'DRAFT','Bob',10)")
        .execute(pool.pool()).await.unwrap();
    let router = build_host_router(&config).await.unwrap();
    let url = spawn(router.clone()).await;
    let notices = pool.clone();
    tokio::task::spawn_blocking(move || {
        use pm_worker::{transport::Host,Registration,Error,lease::State};
        use std::time::{Duration,Instant};
        let timeout=Duration::from_secs(15);
        let host=Host::new(&url,"worker-fixture",timeout).unwrap();
        let mut reg=Registration::new("rust-http".into()).unwrap();
        let env=format!("sha256:{}","c".repeat(64));
        let toolchain="leanprover/lean4:v4.36.0";
        let payload=|result:Value|json!({"backend":"lean","capabilities":{"modules":(0..16385).map(|i|format!("Http.M{i}")).collect::<Vec<_>>(),"toolchain":toolchain,"local_environment_id":env,"mathlib_available":true,"selfcheck":{"interval_seconds":1800,"result":result}}});
        let first=host.heartbeat(&mut reg,payload(Value::Null)).unwrap();
        assert!(matches!(host.claim_personal(&mut reg),Err(Error::NotReady)));
        let check=json!({"ok":true,"execution_class":null,"duration_ms":1,"local_environment_id":env,"lean_version":"4.36.0","reported_toolchain":toolchain});
        let result=json!({"id":first["selfcheck_challenge"]["id"],"checks":{"L1":check,"L1_MATHLIB":check}});
        let healthy = host.heartbeat(&mut reg,payload(result)).unwrap();
        let mut lease=host.claim_personal(&mut reg).unwrap().unwrap();
        assert_eq!(lease.job().job_id,"mine");
        host.renew(&mut lease).unwrap();
        host.complete(&mut lease,json!({"ok":false,"guard_ok":true,"compiler_checked":true,"backend":"lean","execution_class":"LEAN_DIAG","duration_ms":1})).unwrap();
        assert_eq!(lease.state(Instant::now()),State::Confirmed);
        assert!(matches!(host.renew(&mut lease),Err(Error::NotReady)));

        // A first failed follow-up keeps the Host healthy during its grace
        // period. The Worker already knows its local L1 check failed.
        let mut failed = check.clone();
        failed["ok"] = json!(false);
        failed["execution_class"] = json!("ENV_FAULT");
        let next = &healthy["selfcheck_challenge"]["id"];
        let result = json!({"id":next,"checks":{"L1":failed,"L1_MATHLIB":check}});
        let grace = host.heartbeat(&mut reg, payload(result)).unwrap();
        assert_eq!(grace["selfcheck_accepted"], *next);
        assert_eq!(grace["health_status"], "HEALTHY");
        assert!(matches!(host.claim_personal(&mut reg), Err(Error::NotReady)));

        let result = json!({"id":grace["selfcheck_challenge"]["id"],"checks":{"L1":check,"L1_MATHLIB":check}});
        host.heartbeat(&mut reg, payload(result)).unwrap();
        assert!(host.claim_personal(&mut reg).unwrap().is_none());

        // The Host must deliver schedule changes even with no new L1 result.
        let publish = |action: &str| {
            tokio::runtime::Handle::current().block_on(sqlx::query(
                "INSERT INTO global_notices(publisher, request_key, audience, body, level, public,
                   action, created_at, starts_at)
                 VALUES ('fixture', $1, 'agent', 'fixture', 'info', 0, $1, 1, 1)",
            ).bind(action).execute(notices.pool())).unwrap();
        };
        publish("pause");
        let paused = host.heartbeat(&mut reg, payload(Value::Null)).unwrap();
        assert_eq!(paused["broadcasts"]["schedule"]["mode"], "pause");
        assert!(matches!(host.claim_personal(&mut reg), Err(Error::NotReady)));
        publish("normal");
        let resumed = host.heartbeat(&mut reg, payload(Value::Null)).unwrap();
        assert_eq!(resumed["broadcasts"]["schedule"]["mode"], "normal");
        assert!(host.claim_personal(&mut reg).unwrap().is_none());
    }).await.unwrap();
    #[cfg(target_os = "linux")]
    {
        let (sample, at): (Value, f64) = sqlx::query_as(
            "SELECT hardware, hardware_at FROM verifier_workers WHERE worker_id='rust-http'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!((sample["collected_at"].as_f64().unwrap() - at).abs() < 1e-6);
        assert_eq!(sample["system"]["os"], "Linux");
        assert!(sample["cpu"]["logical_cores"].as_u64().unwrap() > 0);
    }
    // A changed version would appear on a fresh read. The second public request
    // must use the same sanitized snapshot even after a database update.
    let mut original = None;
    for _ in 0..2 {
        let (status, _, bytes) =
            super::call(router.clone(), super::request("/api/cluster/live?public=1")).await;
        assert_eq!(status, 200);
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let workers = payload["leaderboards"]["verifiers"].as_array().unwrap();
        assert_eq!(workers.len(), 1);
        assert!(workers[0].get("hardware").is_none());
        assert!(workers[0].get("hardware_at").is_none());
        if let Some(first) = original.as_ref() {
            assert_eq!(first, &payload);
        } else {
            original = Some(payload);
            sqlx::query(
                "UPDATE verifier_workers SET worker_version='0.0.1' WHERE worker_id='rust-http'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
        }
    }
    let jobs: Vec<(String, String)> =
        sqlx::query_as("SELECT job_id,status FROM verification_jobs ORDER BY job_id")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(
        jobs,
        vec![
            ("mine".into(), "FAILED".into()),
            ("other".into(), "QUEUED".into())
        ]
    );
    pool.close().await;
}
