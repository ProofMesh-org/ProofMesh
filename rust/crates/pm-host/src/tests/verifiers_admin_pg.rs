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
        ("PROOFMESH_RUST_ROUTES", "live,admin-control"),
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

    // Seed a task + leased node so outcomes and broadcasts.leases are non-empty.
    // Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
    // dropped in migration 0026 (#1018), so both `/api/verifiers` and
    // `/api/admin/overview` report empty built-in worker/job projections cleanly.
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
    sqlx::query(
        "INSERT INTO nodes (node_id, task_id, statement, imports, version, status, difficulty, contributor, model_id, verified_body, verified_helpers)
         VALUES ('n-done', 'L-demo', 'theorem done : True', '[]', 2, 'VERIFIED', 'hard', 'Ada:slot1', 'model-x', E'by\\n  trivial', '')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions (task_id, node_id, node_version, lease_epoch, agent_id, member_key, model_id, harness, started_at, last_activity_at, ended_at, active_seconds, saved_checkpoint, reported_total_tokens, outcome)
         VALUES
           ('L-demo', 'n-done', 2, 1, 'Bob:1', 'Bob', 'model-x', 'codex', $1 - 120, $1 - 60, $1 - 60, 60.0, 1, 500, 'CHECKPOINT'),
           ('L-demo', 'n-done', 1, 2, 'Bob:1', 'Bob', 'model-x', 'codex', $1 - 240, $1 - 180, $1 - 180, 30.0, 0, 200, 'FAILED_FALSE'),
           ('L-demo', 'n-done', 2, 3, 'Ada:1', 'Ada', 'model-x', 'codex', $1 - 50, $1 - 10, $1 - 10, 30.0, 0, 300, 'VERIFIED')",
    )
    .bind(now)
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

    // Seed runtime_settings (planner_can_create_tasks).
    sqlx::query(
        "INSERT INTO runtime_settings (name, value, version)
         VALUES ('planner_can_create_tasks', 'false', 2)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value, version = excluded.version",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Seed GitHub member.
    sqlx::query(
        "INSERT INTO github_members (github_id, login, member_id, roles, joined_at)
         VALUES (1001, 'ops-gh', 'Ops', '[\"admin\"]', $1)",
    )
    .bind(now - 100.0)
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
    // 1. GET /api/verifiers — auth, post-0026 empty pool schema, ETag
    // -----------------------------------------------------------------------
    assert_eq!(
        client.get(&verifiers_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Member Ada receives the bounded empty built-in pool snapshot + weak ETag.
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
    assert_eq!(ada_pool["jobs"]["QUEUED"], 0);
    assert_eq!(ada_pool["jobs"]["DONE"], 0);
    assert_eq!(ada_pool["jobs"]["FAILED_ENV"], 0);
    assert!(ada_pool["workers"].as_array().unwrap().is_empty());

    // Conditional poll with If-None-Match hits 304 Not Modified.
    let resp_304 = client
        .get(&verifiers_url)
        .bearer_auth(ADA_SECRET)
        .header(header::IF_NONE_MATCH, &ada_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);

    // Verifier and admin roles are allowed to read GET /api/verifiers.
    for token in [VERIFIER_SECRET, ADMIN_SECRET] {
        let resp = client
            .get(&verifiers_url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let pool_json: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert!(pool_json["workers"].as_array().unwrap().is_empty());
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
    assert!(overview["config"].get("goldbach_focus").is_none());
    assert!(overview["gateway"].is_null());
    let controls = overview["config"]["controls"].as_array().unwrap();
    let planner_ctrl = controls
        .iter()
        .find(|c| c["key"] == "planner_can_create_tasks")
        .expect("planner_can_create_tasks control");
    assert_eq!(planner_ctrl["value"], false);
    assert_eq!(planner_ctrl["overridden"], true);
    let deployment = overview["config"]["deployment"].as_array().unwrap();
    assert!(!deployment.is_empty());

    // live section (built-in verifier tables retired in migration 0026)
    assert!(overview["live"]["runtime"]["version"].is_string());
    assert_eq!(overview["live"]["online"]["verifiers"]["jobs"]["QUEUED"], 0);
    assert_eq!(overview["live"]["outcomes"]["tasks_total"], 1);
    assert_eq!(overview["live"]["outcomes"]["verified_leaves"], 1);
    assert_eq!(overview["live"]["outcomes"]["verified_lines"], 2);
    assert_eq!(overview["live"]["outcomes"]["assisted_handoffs"], 1);
    assert_eq!(overview["live"]["outcomes"]["useful_replan_triggers"], 1);
    assert_eq!(overview["live"]["runtime"]["total_active_minutes"], 2.0);
    assert!(overview["live"]["alerts"].is_array());
    assert!(overview["live"]["workers"].as_array().unwrap().is_empty());

    // AdminOverview.live outcomes and active minutes must exactly match GET /api/cluster/live.
    let cluster_live: Value = serde_json::from_str(
        &client
            .get(format!("{base}/api/cluster/live?public=0"))
            .bearer_auth(ADMIN_SECRET)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(overview["live"]["outcomes"], cluster_live["outcomes"]);
    assert_eq!(
        overview["live"]["runtime"]["total_active_minutes"],
        cluster_live["runtime"]["total_active_minutes"]
    );

    // Mutating maintenance must appear immediately on GET /api/admin/overview even while
    // AdminOverview.live stays served from the short private live cache.
    sqlx::query("UPDATE host_maintenance SET enabled = 1 WHERE singleton = 1")
        .execute(pool.pool())
        .await
        .unwrap();
    let overview_after_maint: Value = serde_json::from_str(
        &client
            .get(&overview_url)
            .bearer_auth(ADMIN_SECRET)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(overview_after_maint["maintenance"]["enabled"], true);
    assert_eq!(
        overview_after_maint["live"]["outcomes"],
        overview["live"]["outcomes"]
    );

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
    assert!(overview["github"]["deadline"].is_null());
    assert_eq!(overview["github"]["members"].as_array().unwrap().len(), 1);
    assert_eq!(overview["github"]["requests"], json!([]));
    assert_eq!(overview["github"]["audit"], json!([]));
    assert_eq!(overview["github"]["legacy"], json!([]));

    // maintenance section
    assert_eq!(overview["maintenance"]["enabled"], false);
    assert!(overview["maintenance"]["updated_at"].is_number());

    pool.close().await;
}
