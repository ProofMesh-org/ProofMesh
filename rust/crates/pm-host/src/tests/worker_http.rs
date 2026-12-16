use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_worker::inventory::{Heartbeat, LocalInventory, SelfCheck};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
async fn rust_worker_http_roundtrip() {
    with_schema(check_worker).await;
}

#[tokio::test]
async fn rust_worker_inventory_http_pg16() {
    with_schema(check_inventory).await;
}

pub(super) async fn with_schema<F: std::future::Future<Output = ()> + 'static>(
    check: fn(HostConfig, PgPoolConfig) -> F,
) {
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
    let test = local.spawn_local(check(config, fixture_config));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

pub(super) async fn migrated_pool(fixture_config: PgPoolConfig) -> PgPoolHandle {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    pool
}

#[tokio::test]
async fn github_verifier_promotion_keeps_device_and_prover_sessions() {
    with_schema(check_promotion).await;
}

async fn check_promotion(mut config: HostConfig, fixture_config: PgPoolConfig) {
    use pm_service::auth::sha256_bearer;
    use reqwest::StatusCode;

    let pool = migrated_pool(fixture_config).await;
    config.github_login = true;
    config.routes.insert(pm_router::RouteGroup::ProverAgents);
    config.routes.insert(pm_router::RouteGroup::AdminControl);
    let url = spawn(build_host_router(&config).await.unwrap()).await;
    let admin = format!("pm_web_{}", "a".repeat(43));
    let device = format!("pm_device_{}", "v".repeat(43));
    let prover = format!("pm_device_{}", "p".repeat(43));
    sqlx::query(
        r#"INSERT INTO github_members(github_id, login, member_id, roles, joined_at) VALUES
        (1,'admin','Admin','["admin"]',1),(2,'user','User','["draft_verifier","prover"]',1),
        (3,'other','Other','["draft_verifier"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO github_sessions VALUES ($1,1,'admin',$2)")
        .bind(sha256_bearer(&admin))
        .bind(pm_router::now_seconds() + 600.0)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO github_devices(github_id,name,role,token_hash) VALUES
        (2,'desk','draft_verifier',$1),(2,'desk','prover',$2),
        (2,'laptop','draft_verifier','second'),(3,'desk','draft_verifier','other')",
    )
    .bind(sha256_bearer(&device))
    .bind(sha256_bearer(&prover))
    .execute(pool.pool())
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let agents = format!("{url}/api/me/agents");
    let snapshot = client
        .get(&agents)
        .bearer_auth(&prover)
        .send()
        .await
        .unwrap();
    assert_eq!(snapshot.status(), StatusCode::OK);
    let attach = client
        .post(format!("{agents}/attach"))
        .bearer_auth(&prover)
        .header("content-type", "application/json")
        .body(r#"{"slot":1}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(attach.status(), StatusCode::CREATED);
    let instance: pm_domain::ProverAttachResult =
        serde_json::from_str(&attach.text().await.unwrap()).unwrap();
    let heartbeat = || {
        client
            .post(format!("{url}/api/verifiers/heartbeat"))
            .bearer_auth(&device)
            .header("content-type", "application/json")
            .body(
                json!({
                    "worker_id": "desk",
                    "backend": "lean",
                    "worker_version": "2.14.0",
                    "capabilities": {"only_own": true}
                })
                .to_string(),
            )
            .send()
    };
    let promote = |roles: Value| {
        client
            .post(format!("{url}/api/admin/github/promote-verifier"))
            .header("cookie", format!("__Host-proofmesh_session={admin}"))
            .header("content-type", "application/json")
            .body(json!({"github_id":2,"member_id":"User","expected_roles":roles}).to_string())
            .send()
    };
    let worker = || {
        sqlx::query_as::<_, (i32, bool)>(
            "SELECT trusted, (capabilities::jsonb->>'only_own')::boolean
             FROM verifier_workers WHERE worker_id='desk'",
        )
        .fetch_one(pool.pool())
    };
    assert_eq!(heartbeat().await.unwrap().status(), StatusCode::OK);
    assert_eq!(worker().await.unwrap(), (0, true));
    assert_eq!(
        promote(json!(["draft_verifier"])).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let roles = json!(["draft_verifier", "prover"]);
    let (first, second) = tokio::join!(promote(roles.clone()), promote(roles));
    let mut statuses = [first.unwrap().status(), second.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    assert_eq!(worker().await.unwrap(), (0, true));
    assert_eq!(heartbeat().await.unwrap().status(), StatusCode::OK);
    assert_eq!(worker().await.unwrap(), (1, true));
    let devices: Vec<(String, String)> = sqlx::query_as(
        "SELECT token_hash, role FROM github_devices
         WHERE token_hash IN ('second','other') ORDER BY token_hash",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        devices,
        vec![
            ("other".into(), "draft_verifier".into()),
            ("second".into(), "trusted_verifier".into())
        ]
    );
    let pulse = client
        .post(format!("{agents}/heartbeat"))
        .bearer_auth(&instance.token)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(pulse.status(), StatusCode::OK);
    let result: pm_domain::ProverPulseResult =
        serde_json::from_str(&pulse.text().await.unwrap()).unwrap();
    assert!(!result.stop);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM github_audit
         WHERE github_id=2 AND actor='Admin' AND action='promote_verifier'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(audits, 1);
    pool.close().await;
}

async fn check_worker(config: HostConfig, fixture_config: PgPoolConfig) {
    let pool = migrated_pool(fixture_config).await;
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
        let toolchain = "leanprover/lean4:v4.36.0";
        let names: Vec<_> = (0..16_385).map(|i| format!("Http.M{i:05}")).collect();
        let inventory = LocalInventory {
            toolchain: Some(toolchain),
            mathlib_available: Some(true),
            modules: Some(&names),
            ..Default::default()
        };
        let env = inventory.environment_id().unwrap();
        let send = |reg: &mut Registration, result: Option<&Value>| {
            let mut heartbeat = Heartbeat::for_registration(reg, "none");
            heartbeat.inventory = Some(inventory);
            heartbeat.selfcheck.as_mut().unwrap().result = result;
            let payload = heartbeat.payload().unwrap();
            host.heartbeat(reg, payload).unwrap()
        };
        let first = send(&mut reg, None);
        assert_eq!(first["health_status"], "SELFCHECK_PENDING");
        assert_eq!(first["selfcheck_challenge"]["environments"]["L1"]["environment_id"], env);
        assert!(matches!(host.claim_personal(&mut reg),Err(Error::NotReady)));
        let check=json!({"ok":true,"execution_class":null,"duration_ms":1,"local_environment_id":env,"lean_version":"4.36.0","reported_toolchain":toolchain});
        let result=json!({"id":first["selfcheck_challenge"]["id"],"checks":{"L1":check,"L1_MATHLIB":check}});
        let healthy = send(&mut reg, Some(&result));
        assert_eq!(healthy["selfcheck_accepted"], result["id"]);
        assert_eq!(healthy["health_status"], "HEALTHY");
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
        let grace = send(&mut reg, Some(&result));
        assert_eq!(grace["selfcheck_accepted"], *next);
        assert_eq!(grace["health_status"], "HEALTHY");
        assert!(matches!(host.claim_personal(&mut reg), Err(Error::NotReady)));

        let result = json!({"id":grace["selfcheck_challenge"]["id"],"checks":{"L1":check,"L1_MATHLIB":check}});
        let recovered = send(&mut reg, Some(&result));
        assert_eq!(recovered["selfcheck_accepted"], result["id"]);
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
        let paused = send(&mut reg, None);
        assert_eq!(paused["broadcasts"]["schedule"]["mode"], "pause");
        assert!(matches!(host.claim_personal(&mut reg), Err(Error::NotReady)));
        publish("normal");
        let resumed = send(&mut reg, None);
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

async fn check_inventory(mut config: HostConfig, fixture_config: PgPoolConfig) {
    use axum::{body::Body, http::Request};
    const WORKER: &str = "inventory-http";
    const TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";
    let pool = migrated_pool(fixture_config).await;
    config.background_tasks = false;
    let router = build_host_router(&config).await.unwrap();

    // Batteries is absent from the final page. The probe plan must see the merged lists.
    let mut names = vec!["Batteries".to_owned()];
    names.extend((0..16_384).map(|i| format!("Toy.M{i:05}")));
    let builds = [format!("Batteries@{}", "a".repeat(64))];
    let inventory = LocalInventory {
        toolchain: Some(TOOLCHAIN),
        mathlib_available: Some(true),
        modules: Some(&names),
        module_builds: Some(&builds),
        ..Default::default()
    };
    let env = inventory.environment_id().unwrap();
    let pass = json!({"ok":true, "execution_class":null, "duration_ms":1,
        "local_environment_id":env, "lean_version":"4.36.0", "reported_toolchain":TOOLCHAIN});
    let mut fail = pass.clone();
    fail["ok"] = json!(false);
    fail["execution_class"] = json!("ENV_FAULT");
    let mut other = pass.clone();
    other["local_environment_id"] = json!(format!("sha256:{}", "f".repeat(64)));
    let mut challenge = Value::Null;
    // A foreign environment gets no receipt. A matching failure gets a receipt
    // even during grace, before the second failure changes the health status.
    for (round, (l1, accepted, health)) in [
        (None, false, "SELFCHECK_PENDING"),
        (Some(&other), false, "SELFCHECK_PENDING"),
        (Some(&pass), true, "HEALTHY"),
        (Some(&fail), true, "HEALTHY"),
        (Some(&fail), true, "SELFCHECK_FAILED"),
        (Some(&pass), true, "HEALTHY"),
    ]
    .into_iter()
    .enumerate()
    {
        let result = l1.map(|check| {
            json!({"id": challenge, "checks": {
                "L1": check, "L1_MATHLIB": pass, "L2": pass, "CERTIFICATE": pass
            }})
        });
        let heartbeat = Heartbeat {
            image_tier: "heavy",
            admission: true,
            selfcheck: Some(SelfCheck {
                instance: "00112233445566778899aabbccddeeff",
                sandbox: "none",
                interval_seconds: 1800.0,
                start: false,
                result: result.as_ref(),
            }),
            inventory: Some(inventory),
            ..Heartbeat::new(WORKER)
        };
        let batch = format!("{:032x}", round + 1);
        let pages = heartbeat.pages(&batch).unwrap();
        let total = pages.len();
        assert_eq!(total, 4);
        for (index, page) in pages.enumerate() {
            let request = Request::post("/api/verifiers/heartbeat")
                .header("authorization", "Bearer worker-fixture")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&page).unwrap()))
                .unwrap();
            let (status, _, body) = super::call(router.clone(), request).await;
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            let reply: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["ok"], true);
            assert_eq!(reply["worker_id"], WORKER);
            let (parts, published, current, state): (
                i64,
                Option<i32>,
                Option<String>,
                Option<Value>,
            ) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM verifier_inventory_parts WHERE worker_id = $1),
                            jsonb_array_length(capabilities::jsonb -> 'modules'),
                            selfcheck_challenge::jsonb ->> 'id', selfcheck_state::jsonb -> 'L1'
                     FROM verifier_workers WHERE worker_id = $1",
            )
            .bind(WORKER)
            .fetch_one(pool.pool())
            .await
            .unwrap();
            if index + 1 < total {
                assert_eq!(reply["inventory_batch"], batch);
                assert!(reply.get("selfcheck_accepted").is_none());
                assert!(reply.get("selfcheck_challenge").is_none());
                assert_eq!(parts, (index + 1) as i64);
                assert_eq!(published, (!challenge.is_null()).then_some(16_385));
                assert_eq!(current.as_deref(), challenge.as_str());
                continue;
            }
            assert_eq!(parts, 0);
            assert_eq!(published, Some(16_385));
            assert!(reply.get("inventory_batch").is_none());
            assert_eq!(reply["health_status"], health);
            assert_eq!(reply["selfcheck_generation"], 1);
            assert_eq!(
                reply.get("selfcheck_accepted"),
                accepted.then_some(&challenge)
            );
            let state = state.unwrap();
            if accepted {
                assert_eq!(&state["last"], l1.unwrap());
                assert_eq!(state["ok"], health == "HEALTHY");
            } else {
                assert!(state.get("last").is_none());
            }
            let next = &reply["selfcheck_challenge"];
            assert_eq!(next["id"], current.unwrap());
            for path in ["L1_MATHLIB", "L2", "CERTIFICATE"] {
                let plan = &next["environments"][path];
                assert_eq!(plan["environment_id"], env);
                assert_eq!(plan["imports"], json!(["Lean", "Batteries", "Mathlib"]));
            }
            challenge = next["id"].clone();
        }
    }
    let caps: Value =
        sqlx::query_scalar("SELECT capabilities::jsonb FROM verifier_workers WHERE worker_id = $1")
            .bind(WORKER)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(caps["local_environment_id"], env);
    assert!(caps["profile_inventory_at"].is_number());
    assert!(caps.get("inventory_batch").is_none());
    for field in pm_domain::INVENTORY_FIELDS {
        let expected: &[String] = if field.ends_with("_builds") {
            &builds
        } else {
            &names
        };
        let stored = caps[field].as_array().unwrap();
        assert!(
            stored
                .iter()
                .map(|v| v.as_str().unwrap())
                .eq(expected.iter().map(String::as_str)),
            "{field}"
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn rust_worker_offline_receipt_pg16() {
    with_schema(check_offline_receipt).await;
}

// Exercise the Worker state machines against the real router without a socket.
// The separate rust_worker_http_roundtrip test covers the reqwest transport.
async fn check_offline_receipt(mut config: HostConfig, fixture_config: PgPoolConfig) {
    use axum::{body::Body, http::Request};
    use pm_worker::{lease::State, Error, Registration};
    use std::time::Instant;
    let pool = migrated_pool(fixture_config).await;
    config.background_tasks = false;
    sqlx::query("INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id,priority) VALUES
        ('local','L1','lean','',1,'DRAFT','Alice',1),('wire','L1','lean','',1,'DRAFT','Alice',0),('foreign','L1','lean','',1,'DRAFT','Bob',10)")
        .execute(pool.pool()).await.unwrap();
    let router = build_host_router(&config).await.unwrap();
    tokio::task::spawn_blocking(move || {
        let post = |path:&str, body:&Value| {
            let request = Request::post(format!("/api/verifiers/{path}"))
                .header("authorization", "Bearer worker-fixture")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap())).unwrap();
            let (status,_,bytes)=tokio::runtime::Handle::current().block_on(super::call(router.clone(),request));
            assert_eq!(status,200);
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let mut reg=Registration::new("offline-test".into()).unwrap();
        let toolchain="leanprover/lean4:v4.36.0";
        let modules = ["Lean".to_string()];
        let inventory=LocalInventory{toolchain:Some(toolchain),modules:Some(&modules),mathlib_available:Some(false),..Default::default()};
        let send=|reg:&mut Registration,result:Option<&Value>| {
            let mut h=Heartbeat::for_registration(reg,"none");
            h.inventory=Some(inventory);
            h.selfcheck.as_mut().unwrap().result=result;
            let payload=h.payload().unwrap();
            reg.heartbeat(payload,|page|Ok(post("heartbeat",page))).unwrap()
        };
        let first=send(&mut reg,None);
        assert!(matches!(reg.personal_claim(),Err(Error::NotReady)));
        let check=json!({"ok":true,"execution_class":null,"duration_ms":1,"local_environment_id":inventory.environment_id().unwrap(),"lean_version":"4.36.0","reported_toolchain":toolchain});
        let result=json!({"id":first["selfcheck_challenge"]["id"],"checks":{"L1":check}});
        let healthy=send(&mut reg,Some(&result));
        assert_eq!(healthy["selfcheck_accepted"],result["id"]);
        let start=Instant::now();
        let claim=post("jobs/claim",&reg.personal_claim().unwrap());
        let mut lease=reg.accept_claim(&claim,start,Instant::now()).unwrap().unwrap();
        assert_eq!(lease.job().job_id,"local");
        let failed=json!({"ok":false,"guard_ok":true,"compiler_checked":true,"backend":"lean","execution_class":"LEAN_DIAG","duration_ms":1});
        let body=lease.begin_completion(Instant::now(),failed.clone()).unwrap();
        let receipt=post("jobs/local/complete",&body);
        assert_eq!(lease.state(Instant::now()),State::Unconfirmed);
        lease.acknowledge(&receipt).unwrap();
        lease.acknowledge(&receipt).unwrap();
        assert_eq!(lease.state(Instant::now()),State::Confirmed);
        assert!(lease.begin_completion(Instant::now(),failed).is_err());
        let start=Instant::now();
        let claim=post("jobs/claim",&reg.personal_claim().unwrap());
        let mut wire=reg.accept_claim(&claim,start,Instant::now()).unwrap().unwrap();
        assert_eq!(wire.job().job_id,"wire");
        let failed=json!({"ok":false,"backend":"lean","guard_ok":true,"compiler_checked":false,
            "execution_class":"TRANSPORT","retryable":true,"counts_toward_job_outcome":false,
            "duration_ms":0,"failure_stage":"wire","failure_source":"worker",
            "diagnostic":"unsupported or malformed verification input: required_modules"});
        let body=wire.begin_completion(Instant::now(),failed).unwrap();
        assert_eq!(body["environment_verified"],false);
        wire.acknowledge(&post("jobs/wire/complete",&body)).unwrap();
    }).await.unwrap();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT job_id,status FROM verification_jobs ORDER BY job_id")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            ("foreign".into(), "QUEUED".into()),
            ("local".into(), "FAILED".into()),
            ("wire".into(), "QUEUED".into())
        ]
    );
    pool.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires PM_WORKER_BINARY, PM_EXECUTOR_LEAN_BIN and disposable PG16"]
async fn standalone_personal_worker_real_lean() {
    with_schema(standalone).await;
}

#[cfg(target_os = "linux")]
async fn standalone(mut config: HostConfig, fixture_config: PgPoolConfig) {
    use std::{
        env, fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
        process::Command,
    };
    let binary = PathBuf::from(env::var_os("PM_WORKER_BINARY").unwrap());
    let bin = PathBuf::from(env::var_os("PM_EXECUTOR_LEAN_BIN").unwrap());
    let pool = migrated_pool(fixture_config).await;
    let root = env::temp_dir().join(format!(
        "pm_node_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let project = root.join("project");
    let state = root.join("state");
    let token = root.join("device");
    fs::create_dir(&project).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    fs::write(&token, "worker-fixture").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let pin = "leanprover/lean4:v4.36.0";
    let revision = "a".repeat(40);
    fs::write(project.join("lean-toolchain"), pin).unwrap();
    fs::write(project.join(".proofmesh-revision"), &revision).unwrap();
    fs::write(
        project.join("lakefile.toml"),
        "name = 'fixture'\nversion = '0.0.1'\n",
    )
    .unwrap();
    assert!(Command::new(bin.join("lake"))
        .current_dir(&project)
        .arg("update")
        .status()
        .unwrap()
        .success());
    let manifest = Command::new("sha256sum")
        .arg(project.join("lake-manifest.json"))
        .output()
        .unwrap();
    assert!(manifest.status.success());
    let digest = String::from_utf8(manifest.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    sqlx::query("INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,allow_sorry,created_at,trust_tier,preferred_member_id,priority) VALUES
    ('ok','L1','lean','theorem goal : True := by trivial','theorem goal : True',0,1,'DRAFT','Alice',3),
    ('bad','L1','lean','theorem goal : False := by trivial','theorem goal : False',0,1,'DRAFT','Alice',2),
    ('template','L1','lean','theorem goal : True := by sorry','theorem goal : True',1,1,'DRAFT','Alice',1),
    ('other','L1','lean','','',0,1,'DRAFT','Bob',20),('official','L1','lean','','',0,1,'AUTHORITATIVE','Alice',30)").execute(pool.pool()).await.unwrap();
    config.background_tasks = false;
    let url = spawn(build_host_router(&config).await.unwrap()).await;
    tokio::task::spawn_blocking(move || {
        for expected in ["confirmed", "confirmed", "confirmed", "idle"] {
            let output = Command::new(&binary)
                .args(["--personal", "--once"])
                .env_clear()
                .env("PROOFMESH_WORKER_MODE", "isolated-personal")
                .env("PROOFMESH_URL", &url)
                .env("PROOFMESH_WORKER_ID", "fixture-personal")
                .env("PROOFMESH_WORKER_STATE", &state)
                .env("PROOFMESH_TOKEN_FILE", &token)
                .env("PROOFMESH_LEAN_PROJECT", &project)
                .env("PROOFMESH_LEAN_BIN", &bin)
                .env("PROOFMESH_LEAN_TOOLCHAIN", pin)
                .env("PROOFMESH_LAKE_MANIFEST_SHA256", &digest)
                .env("PROOFMESH_PROJECT_REVISION", &revision)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
        }
    })
    .await
    .unwrap();
    let rows: Vec<(String, String, i32, Option<String>)> = sqlx::query_as(
        "SELECT job_id,status,attempts,result_json FROM verification_jobs ORDER BY job_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 5);
    for (id, status, attempts, raw) in rows {
        if matches!(id.as_str(), "official" | "other") {
            assert_eq!(status, "QUEUED");
            assert_eq!(attempts, 0);
            continue;
        }
        assert_eq!(attempts, 1);
        assert_eq!(status, if id == "bad" { "FAILED" } else { "DONE" });
        let receipt: Value = serde_json::from_str(&raw.unwrap()).unwrap();
        assert_eq!(receipt["compiler_checked"], true);
        assert_eq!(receipt["guard_ok"], true);
        assert_eq!(receipt["ok"], id != "bad");
        if id == "template" {
            assert!(receipt["verifiable_fact"]
                .as_str()
                .unwrap()
                .contains("placeholders"));
        }
        if id == "bad" {
            assert_eq!(receipt["execution_class"], "LEAN_DIAG");
        }
    }
    pool.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires PM_WORKER_BINARY, PM_EXECUTOR_LEAN_BIN and pinned PM_WORKER_MATHLIB_PROJECT"]
async fn standalone_shared_drafts_real_mathlib() {
    with_schema(shared_node).await;
}

#[cfg(target_os = "linux")]
async fn shared_node(mut config: HostConfig, fixture_config: PgPoolConfig) {
    use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};
    let pool = migrated_pool(fixture_config).await;
    let db = pool.pool();
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,dispatch_enabled) VALUES('demo','Demo','fixture','[]','lean','ACTIVE',1)").execute(db).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status) VALUES('demo_root','demo','fixture','[]','VERIFIED')").execute(db).await.unwrap();
    sqlx::query(r#"INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,allowed_imports,requires_mathlib,created_at,trust_tier,preferred_member_id,submission_member_id,submission_operation,task_id,node_id,priority) VALUES
    ('shared','L1','lean','import Mathlib
theorem goal : Nat.Prime 2 := Nat.prime_two','theorem goal : Nat.Prime 2','["Mathlib"]',1,1,'DRAFT','Bob','Bob','verify_draft','demo','demo_root',1),
    ('invalid','L1','lean','theorem bad : False := by trivial','theorem bad : False','[]',0,1,'DRAFT','Bob','Bob','verify_draft','demo','demo_root',2),
    ('formal','L1','lean','','','[]',0,1,'AUTHORITATIVE','Alice',NULL,NULL,NULL,NULL,100),
    ('private','L1','lean','','','[]',0,1,'DRAFT','Bob',NULL,NULL,NULL,NULL,100)"#).execute(db).await.unwrap();
    config.background_tasks = false;
    let url = spawn(build_host_router(&config).await.unwrap()).await;
    tokio::task::spawn_blocking(move || {
        let state = env::temp_dir().join(format!(
            "pm_shared_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let token = state.join("device");
        fs::write(&token, "worker-fixture").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let mut command = Command::new(env::var_os("PM_WORKER_BINARY").unwrap());
        command
            .args(["--shared-drafts", "--once"])
            .env_clear()
            .env("PROOFMESH_WORKER_MODE", "isolated-shared-drafts")
            .env("PROOFMESH_SHARED_SLOT_MEMORY", "16g")
            .env("PROOFMESH_URL", url)
            .env("PROOFMESH_WORKER_ID", "fixture-shared")
            .env("PROOFMESH_WORKER_STATE", &state)
            .env("PROOFMESH_TOKEN_FILE", token)
            .env(
                "PROOFMESH_LEAN_PROJECT",
                env::var_os("PM_WORKER_MATHLIB_PROJECT").unwrap(),
            )
            .env(
                "PROOFMESH_LEAN_BIN",
                env::var_os("PM_EXECUTOR_LEAN_BIN").unwrap(),
            )
            .env("PROOFMESH_LEAN_TOOLCHAIN", "leanprover/lean4:v4.36.0")
            .env(
                "PROOFMESH_LAKE_MANIFEST_SHA256",
                "11887e45895bc6c521059db7957e78e9fd7aec1884e8c931db4a42be6c1af9b5",
            )
            .env(
                "PROOFMESH_PROJECT_REVISION",
                "fc4f59e577feb1a4956671bc04ac18aaaf8cd842",
            );
        for (key, invalid, valid) in [
            (
                "PROOFMESH_WORKER_MODE",
                "isolated-personal",
                "isolated-shared-drafts",
            ),
            ("PROOFMESH_SHARED_SLOT_MEMORY", "8g", "16g"),
            (
                "PROOFMESH_LEAN_TOOLCHAIN",
                "leanprover/lean4:v4.35.0",
                "leanprover/lean4:v4.36.0",
            ),
        ] {
            let out = command.env(key, invalid).output().unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("configuration")
                    || String::from_utf8_lossy(&out.stderr).contains("credentials")
            );
            command.env(key, valid);
        }
        for expected in ["confirmed", "confirmed", "idle"] {
            let out = command.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
        }
        fs::remove_dir_all(state).unwrap();
    })
    .await
    .unwrap();
    let checks: Value = sqlx::query_scalar(
        "SELECT selfcheck_state::jsonb FROM verifier_workers
         WHERE worker_id='fixture-shared' AND trusted=0 AND member_id='Alice'
         AND capabilities::jsonb->>'participant_shared_drafts'='true'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    for name in ["L1", "L1_MATHLIB"] {
        assert_eq!(checks[name]["ok"], true, "{checks}");
    }
    let rows: Vec<(String, String, i32, Option<String>)> = sqlx::query_as(
        "SELECT job_id,status,attempts,result_json FROM verification_jobs ORDER BY job_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 4);
    for (id, status, attempts, raw) in rows {
        if matches!(id.as_str(), "shared" | "invalid") {
            assert_eq!(
                status,
                if id == "shared" { "DONE" } else { "FAILED" },
                "{raw:?}"
            );
            assert_eq!(attempts, 1);
            let result: Value = serde_json::from_str(&raw.unwrap()).unwrap();
            assert_eq!(result["compiler_checked"], true);
            assert_eq!(result["guard_ok"], true);
            if id == "invalid" {
                assert_eq!(result["execution_class"], "LEAN_DIAG");
            }
        } else {
            assert_eq!(status, "QUEUED");
            assert_eq!(attempts, 0);
        }
    }
    pool.close().await;
}

#[tokio::test]
async fn queue_notifications_do_not_bypass_reclaim_interval() {
    with_schema(check_queue_isolation).await;
}

async fn check_queue_isolation(mut config: HostConfig, fixture: PgPoolConfig) {
    use std::time::Duration;

    let pool = migrated_pool(fixture).await;
    let channel = pm_data::queue_channel_for_schema(config.pg_schema.as_deref());
    config.routes.insert(pm_router::RouteGroup::Metrics);
    config.member_tokens = crate::config::parse_member_tokens("Ops:metrics-fixture:admin").unwrap();
    config.background_tasks = true;
    config.reclaim_interval = Duration::from_secs(120);
    config.queue_poll_interval = Duration::from_millis(50);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    for slots in [1, 2, 3] {
        config.pg_max_connections = slots;
        let host = super::build_host_runtime(
            &config,
            #[cfg(unix)]
            None,
        )
        .await
        .unwrap();
        let url = spawn(host.router).await;
        let metrics = || async {
            let response = client
                .get(format!("{url}/metrics"))
                .bearer_auth("metrics-fixture")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            response.text().await.unwrap()
        };
        let leader = "proofmesh_rust_reclaim_runs_total{outcome=\"leader\"} 1";
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let before = metrics().await;
                if before.lines().any(|line| line == leader) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timer-driven reclaim must leave the pool available");
        // Allow several fallback polls and actual notifications to reach the Host.
        let mut received = false;
        for _ in 0..8 {
            sqlx::query("SELECT pg_notify($1,'reclaimed')")
                .bind(&channel)
                .execute(pool.pool())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let text = metrics().await;
            assert!(
                text.lines().any(|line| line == leader),
                "queue event triggered a sweep"
            );
            let notifications = text
                .lines()
                .find_map(|line| line.strip_prefix("proofmesh_rust_queue_notify_events_total "))
                .expect("notification counter")
                .parse::<u64>()
                .unwrap();
            received |= notifications > 0;
        }
        assert_eq!(received, slots > 1);
        tokio::time::timeout(Duration::from_secs(5), host.background.shutdown())
            .await
            .unwrap();
    }
    pool.close().await;
}
