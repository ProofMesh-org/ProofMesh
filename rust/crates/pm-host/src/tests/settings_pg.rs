use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};

const CONTROL: &str = "planner_can_create_tasks";
const FIXTURE_TOKEN: &str = "settings-test-admin";
const PROVER_TOKEN: &str = "settings-test-prover";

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

async fn settings(client: &Client, url: &str) -> Value {
    let response = client
        .get(url)
        .bearer_auth(FIXTURE_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

async fn change(client: &Client, url: &str, key: &str, expected: i64, value: Value) -> StatusCode {
    client
        .post(url)
        .bearer_auth(FIXTURE_TOKEN)
        .header("content-type", "application/json")
        .body(json!({"key": key, "expected": expected, "value": value}).to_string())
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn settings_preserve_generations_and_gateway_state_in_postgres() {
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
    let schema = format!("pm_settings_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "admin-control"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Settings:settings-test-admin:admin;Ada:settings-test-prover:prover",
        ),
    ]))
    .unwrap();
    let local = tokio::task::LocalSet::new();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let test = local.spawn_local(check_settings(config, fixture_config));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_settings(config: HostConfig, fixture_config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES ('goldbach_outbox','{}',7)
                 ON CONFLICT(name) DO UPDATE SET value=excluded.value, version=excluded.version",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let url = format!(
        "{}/api/admin/settings",
        spawn(build_host_router(&config).await.unwrap()).await
    );
    let client = Client::new();

    // Anonymous and non-admin callers are rejected before any storage access.
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(&url)
            .bearer_auth(PROVER_TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    let initial = settings(&client, &url).await;
    assert!(initial.get("goldbach_outbox").is_none());
    assert_eq!(
        initial[CONTROL],
        json!({"value": true, "startup": true, "overridden": false, "version": 0})
    );
    for value in [json!(true), Value::Null] {
        assert_eq!(
            change(&client, &url, "goldbach_outbox", 7, value).await,
            StatusCode::BAD_REQUEST
        );
    }
    let internal: (String, i64) =
        sqlx::query_as("SELECT value,version FROM runtime_settings WHERE name='goldbach_outbox'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(internal, ("{}".into(), 7));

    let version = |doc: &Value| doc[CONTROL]["version"].as_i64().unwrap();
    assert_eq!(
        change(&client, &url, CONTROL, version(&initial), json!(false)).await,
        StatusCode::OK
    );
    assert_eq!(
        change(&client, &url, CONTROL, version(&initial), json!(true)).await,
        StatusCode::CONFLICT
    );
    let first = version(&settings(&client, &url).await);
    assert_eq!(
        change(&client, &url, CONTROL, first, Value::Null).await,
        StatusCode::OK
    );
    let restored_doc = settings(&client, &url).await;
    assert_eq!(
        restored_doc[CONTROL],
        json!({"value": true, "startup": true, "overridden": false, "version": 2})
    );
    let restored = version(&restored_doc);
    assert!(restored > first);
    assert_eq!(
        change(&client, &url, CONTROL, restored, json!(true)).await,
        StatusCode::OK
    );
    let current = settings(&client, &url).await;
    assert!(version(&current) > restored);
    for value in [json!(false), Value::Null] {
        assert_eq!(
            change(&client, &url, CONTROL, first, value).await,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        change(&client, &url, CONTROL, version(&current), json!("false")).await,
        StatusCode::BAD_REQUEST
    );
    let missing_value = client
        .post(&url)
        .bearer_auth(FIXTURE_TOKEN)
        .header("content-type", "application/json")
        .body(json!({"key": CONTROL, "expected": version(&current)}).to_string())
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(missing_value, StatusCode::BAD_REQUEST);
    assert_eq!(settings(&client, &url).await, current);
    pool.close().await;
}
