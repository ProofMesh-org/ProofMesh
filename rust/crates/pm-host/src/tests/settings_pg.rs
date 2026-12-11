use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

const CONTROL: &str = "planner_can_create_tasks";
const FIXTURE_TOKEN: &str = "settings-test-admin";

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
        .body(json!({"key":key, "expected":expected, "value":value}).to_string())
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn settings_preserve_generations_and_gateway_state_in_postgres() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_settings_{}_{}",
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
        ("PROOFMESH_RUST_ROUTES", "admin-control"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Settings:settings-test-admin:admin",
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
    let initial = settings(&client, &url).await;
    assert!(initial.get("goldbach_outbox").is_none());
    for value in [json!(true), Value::Null] {
        assert!(change(&client, &url, "goldbach_outbox", 7, value)
            .await
            .is_client_error());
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
    let first = version(&settings(&client, &url).await);
    assert_eq!(
        change(&client, &url, CONTROL, first, Value::Null).await,
        StatusCode::OK
    );
    let restored = version(&settings(&client, &url).await);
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
    assert_eq!(settings(&client, &url).await, current);
    pool.close().await;
}
