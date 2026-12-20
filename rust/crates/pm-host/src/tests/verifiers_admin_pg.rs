use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{header, Client, StatusCode};
use serde_json::{json, Value};

const HOST_SECRET: &str = "pm_host_secret_1003_do_not_leak_0123456789abcdef";
const ADMIN_SECRET: &str = "pm_admin_secret_1003_do_not_leak_0123456789abcde";
const ADA_SECRET: &str = "pm_ada_secret_1003_do_not_leak_0123456789abcdefg";
const BOB_SECRET: &str = "pm_bob_secret_1003_do_not_leak_0123456789abcdefg";
const PLANNER_SECRET: &str = "pm_plan_secret_1003_do_not_leak_0123456789abcdef";
const VERIFIER_SECRET: &str = "pm_verif_secret_1003_do_not_leak_0123456789abcde";
const GH_CLIENT_ID: &str = "Iv1.testclient1003";
const GH_CLIENT_SECRET: &str = "ghs_oauth_client_secret_1003_must_never_leak";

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

fn assert_no_secrets_leaked(body: &str, dsn: &str) {
    for secret in [
        dsn,
        HOST_SECRET,
        ADMIN_SECRET,
        ADA_SECRET,
        BOB_SECRET,
        PLANNER_SECRET,
        VERIFIER_SECRET,
        GH_CLIENT_SECRET,
        "req_credential_hash_secret",
    ] {
        assert!(
            !body.contains(secret),
            "response body leaked configured secret or credential hash"
        );
    }
}

#[tokio::test]
async fn verifiers_and_admin_overview_pg_contract_and_redaction() {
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
    let schema = format!("pm_1003_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();

    let member_tokens = format!(
        "Ops:{ADMIN_SECRET}:admin;Ada:{ADA_SECRET}:prover;Bob:{BOB_SECRET}:prover;\
         PlanA:{PLANNER_SECRET}:planner;Vera:{VERIFIER_SECRET}:verifier"
    );
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "verifiers,admin-control"),
        ("PROOFMESH_TOKEN", HOST_SECRET),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &member_tokens),
        ("PROOFMESH_RUST_METACOGNITION", "1"),
        ("PROOFMESH_RUST_GITHUB_LOGIN", "1"),
        ("PROOFMESH_GITHUB_CLIENT_ID", GH_CLIENT_ID),
        ("PROOFMESH_GITHUB_CLIENT_SECRET", GH_CLIENT_SECRET),
    ]))
    .unwrap();

    let local = tokio::task::LocalSet::new();
    let fixture_config = PgPoolConfig::new(dsn.clone()).with_schema(&schema);
    let test = local.spawn_local(run_contract_checks(config, fixture_config, dsn));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn run_contract_checks(config: HostConfig, fixture_config: PgPoolConfig, dsn: String) {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    let now = pm_router::now_seconds();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), now)
        .await
        .unwrap();

    // Seed two workers: w-ada (online, large module inventory + internal selfcheck key + hardware)
    // and w-bob (stale, manual cooldown + hardware).
    let modules: Vec<String> = (0..120).map(|i| format!("Mathlib.Mod{i}")).collect();
    let overlays: Vec<String> = (0..12).map(|i| format!("overlay-{i}")).collect();
    let ada_caps = json!({
        "protocol_version": 1,
        "kinds": ["L1", "AXIOMS"],
        "toolchain": "leanprover/lean4:v4.18.0",
        "modules": modules,
        "cached_overlays": overlays,
        "participant_shared_drafts": true,
        "selfcheck_sandbox": "docker-internal-detail",
    })
    .to_string();
    let ada_hw = json!({
        "collected_at": now,
        "cpu": {"model": "EPYC", "logical_cores": 16},
        "memory": {"total_bytes": 68_719_476_736_i64},
    });
    let bob_hw = json!({
        "collected_at": now - 600.0,
        "cpu": {"model": "Xeon", "logical_cores": 8},
        "memory": {"total_bytes": 34_359_738_368_i64},
    });

    sqlx::query(
        "INSERT INTO verifier_workers (
             worker_id, trusted, member_id, backend, worker_version, max_concurrency,
             active_jobs, capabilities, last_heartbeat_at, memory_tier,
             hardware, hardware_at, jobs_completed, jobs_failed, total_compile_ms
         ) VALUES
             ('w-ada', 1, 'Ada', 'lean', '3.3.0', 4, 1, $1, $2, '16g', $3, $2, 5, 1, 12500),
             ('w-bob', 0, 'Bob', 'lean', '3.3.0', 2, 0, '{}', $4, '8g', $5, $4, 2, 0, 3000)",
    )
    .bind(&ada_caps)
    .bind(now)
    .bind(&ada_hw)
    .bind(now - 600.0)
    .bind(&bob_hw)
    .execute(pool.pool())
    .await
    .unwrap();

    sqlx::query(
        "UPDATE verifier_workers SET manual_cooldown_until = $1, cooldown_reason = 'MANUAL'
         WHERE worker_id = 'w-bob'",
    )
    .bind(now + 600.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed verification jobs across QUEUED, DONE, and FAILED_ENV.
    sqlx::query(
        "INSERT INTO verification_jobs (job_id, kind, backend, status, source, created_at, execution_class)
         VALUES
             ('vj_1003_queued', 'L1', 'lean', 'QUEUED', 'theorem t : True := trivial', $1, NULL),
             ('vj_1003_done', 'L1', 'lean', 'DONE', 'theorem t : True := trivial', $1, 'PASS'),
             ('vj_1003_env', 'L1', 'lean', 'FAILED', 'theorem t : True := trivial', $1, 'ENV_FAULT')",
    )
    .bind(now - 10.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed a task + leased node so outcomes and broadcasts.leases are non-empty.
    sqlx::query(
        "INSERT INTO tasks (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled)
         VALUES ('L-demo', 'Conjectures.Demo', 'theorem demo : True', '[]', 'lean', 'ACTIVE', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes (node_id, task_id, statement, imports, version, status, claimed_by, lease_expires_at)
         VALUES ('n-demo', 'L-demo', 'theorem demo : True', '[]', 1, 'LEASED', 'Ada:slot1', $1)",
    )
    .bind(now + 600.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed global_notices + global_receipts (delivered=2, acknowledged=1).
    let notice_id: i64 = sqlx::query_scalar(
        "INSERT INTO global_notices (
             publisher, request_key, audience, body, level, public, action, created_at, starts_at
         ) VALUES ('Ops', 'rk-1003', 'human', 'scheduled upgrade notice', 'info', 1, 'inform', $1, $1)
         RETURNING id",
    )
    .bind(now - 30.0)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO global_receipts (notice_id, member, delivered_at, acknowledged_at)
         VALUES ($1, 'Ada', $2, $2), ($1, 'Bob', $2, NULL)",
    )
    .bind(notice_id)
    .bind(now - 10.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed runtime_settings (Goldbach pool + planner_can_create_tasks).
    sqlx::query(
        "INSERT INTO runtime_settings (name, value, version)
         VALUES ('pool', $1, 3), ('planner_can_create_tasks', 'false', 2)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value, version = excluded.version",
    )
    .bind(json!({"focus_limit": 5, "ids": ["L-demo"]}).to_string())
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed GitHub members, pending request, and audit log.
    sqlx::query(
        "INSERT INTO github_members (github_id, login, member_id, roles, joined_at)
         VALUES (1001, 'ops-gh', 'Ops', '[\"admin\"]', $1)",
    )
    .bind(now - 100.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_requests (github_id, login, member_id, credential_hash, requested_at, request_id, roles)
         VALUES (2002, 'ada-gh', 'Ada', 'req_credential_hash_secret', $1, 'req-1003', '[\"prover\"]')",
    )
    .bind(now - 50.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_audit (actor, action, github_id, member_id, at)
         VALUES ('Ops', 'bind', 1001, 'Ops', $1)",
    )
    .bind(now - 20.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed host_maintenance row (disabled).
    sqlx::query(
        "INSERT INTO host_maintenance (singleton, enabled, updated_at)
         VALUES (1, 0, $1)
         ON CONFLICT (singleton) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
    )
    .bind(now - 100.0)
    .execute(pool.pool())
    .await
    .unwrap();

    let base = spawn(build_host_router(&config).await.unwrap()).await;
    let verifiers_url = format!("{base}/api/verifiers");
    let overview_url = format!("{base}/api/admin/overview");
    let client = Client::new();

    // -----------------------------------------------------------------------
    // 1. GET /api/verifiers — auth, schema, hardware visibility, bounds, ETag
    // -----------------------------------------------------------------------
    assert_eq!(
        client.get(&verifiers_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Member Ada: sees own worker hardware (w-ada) but NOT Bob's worker hardware (w-bob).
    let ada_resp = client
        .get(&verifiers_url)
        .bearer_auth(ADA_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(ada_resp.status(), StatusCode::OK);
    let ada_etag = ada_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("ETag on GET /api/verifiers")
        .to_owned();
    let ada_body = ada_resp.text().await.unwrap();
    assert_no_secrets_leaked(&ada_body, &dsn);
    let ada_pool: Value = serde_json::from_str(&ada_body).unwrap();
    assert_eq!(ada_pool["verifier_mode"], "remote");
    assert_eq!(ada_pool["backend"], "lean");
    assert_eq!(ada_pool["jobs"]["QUEUED"], 1);
    assert_eq!(ada_pool["jobs"]["DONE"], 1);
    assert_eq!(ada_pool["jobs"]["FAILED_ENV"], 1);

    let workers = ada_pool["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 2);
    let w_ada = workers.iter().find(|w| w["worker_id"] == "w-ada").unwrap();
    let w_bob = workers.iter().find(|w| w["worker_id"] == "w-bob").unwrap();
    assert_eq!(w_ada["status"], "ONLINE");
    assert_eq!(w_ada["jobs_completed"], 5);
    assert_eq!(w_ada["total_compile_ms"], 12500);
    assert_eq!(w_ada["hardware"]["cpu"]["logical_cores"], 16);
    assert!(w_ada.get("hardware_at").is_some());
    assert!(
        w_ada["capabilities"].get("modules").is_none(),
        "unbounded modules inventory array must be compacted out of GET /api/verifiers"
    );
    assert_eq!(w_ada["capabilities"]["module_count"], 120);
    assert!(w_ada["capabilities"].get("selfcheck_sandbox").is_none());
    assert_eq!(w_ada["capabilities"]["cached_overlay_count"], 12);
    let cached_overlays = w_ada["capabilities"]["cached_overlays"].as_array().unwrap();
    assert_eq!(cached_overlays.len(), 8);
    assert_eq!(w_ada["capabilities"]["participant_shared_drafts"], true);
    assert_eq!(w_bob["status"], "STALE");
    assert!(
        w_bob.get("hardware").is_none() && w_bob.get("hardware_at").is_none(),
        "non-admin member must not see another member's worker hardware"
    );

    // Conditional poll with If-None-Match hits 304 Not Modified.
    let resp_304 = client
        .get(&verifiers_url)
        .bearer_auth(ADA_SECRET)
        .header(header::IF_NONE_MATCH, &ada_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);

    // Verifier role is allowed to read GET /api/verifiers (without others' hardware).
    let verif_resp = client
        .get(&verifiers_url)
        .bearer_auth(VERIFIER_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(verif_resp.status(), StatusCode::OK);
    let verif_pool: Value = serde_json::from_str(&verif_resp.text().await.unwrap()).unwrap();
    for w in verif_pool["workers"].as_array().unwrap() {
        assert!(w.get("hardware").is_none());
    }

    // Admin sees hardware for ALL workers.
    let admin_pool_resp = client
        .get(&verifiers_url)
        .bearer_auth(ADMIN_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_pool_resp.status(), StatusCode::OK);
    let admin_pool: Value = serde_json::from_str(&admin_pool_resp.text().await.unwrap()).unwrap();
    for w in admin_pool["workers"].as_array().unwrap() {
        assert!(w["hardware"]["cpu"]["logical_cores"].is_number());
    }

    // -----------------------------------------------------------------------
    // 2. GET /api/admin/overview — strict admin auth, full contract, zero secrets
    // -----------------------------------------------------------------------
    assert_eq!(
        client.get(&overview_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    for forbidden in [ADA_SECRET, PLANNER_SECRET, VERIFIER_SECRET] {
        assert_eq!(
            client
                .get(&overview_url)
                .bearer_auth(forbidden)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // Host token is also authorized as admin.
    assert_eq!(
        client
            .get(&overview_url)
            .bearer_auth(HOST_SECRET)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let overview_resp = client
        .get(&overview_url)
        .bearer_auth(ADMIN_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(overview_resp.status(), StatusCode::OK);
    let overview_body = overview_resp.text().await.unwrap();
    assert_no_secrets_leaked(&overview_body, &dsn);
    let overview: Value = serde_json::from_str(&overview_body).unwrap();

    // config section
    assert_eq!(overview["config"]["reload_supported"], false);
    assert_eq!(overview["config"]["reload_status"], "unsupported");
    assert_eq!(overview["config"]["persistent"], true);
    assert_eq!(overview["config"]["metacognition"], true);
    assert_eq!(overview["config"]["goldbach_focus"]["registered"], true);
    assert_eq!(
        overview["config"]["goldbach_focus"]["candidates"],
        json!(["L-demo"])
    );
    let controls = overview["config"]["controls"].as_array().unwrap();
    let planner_ctrl = controls
        .iter()
        .find(|c| c["key"] == "planner_can_create_tasks")
        .expect("planner_can_create_tasks control");
    assert_eq!(planner_ctrl["value"], false);
    assert_eq!(planner_ctrl["overridden"], true);
    let deployment = overview["config"]["deployment"].as_array().unwrap();
    assert!(!deployment.is_empty());

    // live section (workers deliberately omit hardware fields)
    assert!(overview["live"]["runtime"]["version"].is_string());
    assert_eq!(overview["live"]["online"]["verifiers"]["jobs"]["QUEUED"], 1);
    assert_eq!(overview["live"]["outcomes"]["tasks_total"], 1);
    assert!(overview["live"]["alerts"].is_array());
    let live_workers = overview["live"]["workers"].as_array().unwrap();
    assert_eq!(live_workers.len(), 2);
    for w in live_workers {
        assert!(
            w.get("hardware").is_none() && w.get("hardware_at").is_none(),
            "AdminOverview.live.workers must not expose hardware fields"
        );
    }
    let live_bob = live_workers
        .iter()
        .find(|w| w["worker_id"] == "w-bob")
        .unwrap();
    assert_eq!(live_bob["health_status"], "COOLDOWN");
    assert_eq!(live_bob["cooldown_reason"], "MANUAL");

    // broadcasts section
    assert_eq!(overview["broadcasts"]["schedule"]["mode"], "normal");
    let notices = overview["broadcasts"]["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["id"], notice_id);
    assert_eq!(notices[0]["delivered"], 2);
    assert_eq!(notices[0]["acknowledged"], 1);
    let leases = overview["broadcasts"]["leases"].as_array().unwrap();
    let has_node_lease = leases
        .iter()
        .any(|l| l["queue"] == "nodes" && l["holder"] == "Ada:slot1");
    assert!(has_node_lease);

    // github section
    assert_eq!(overview["github"]["members"].as_array().unwrap().len(), 1);
    assert_eq!(overview["github"]["requests"].as_array().unwrap().len(), 1);
    let pending_req = &overview["github"]["requests"][0];
    assert!(pending_req.get("credential_hash").is_none());
    assert_eq!(overview["github"]["audit"].as_array().unwrap().len(), 1);
    assert!(!overview["github"]["legacy"].as_array().unwrap().is_empty());

    // maintenance section
    assert_eq!(overview["maintenance"]["enabled"], false);
    assert!(overview["maintenance"]["updated_at"].is_number());

    pool.close().await;
}
