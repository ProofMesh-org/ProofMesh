use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
async fn standalone_toolkit_search_observes_frozen_postgres_scope() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_toolkit_{}_{}",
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
    let host = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "mcp"),
        ("PROOFMESH_RUST_MEMBER_TOKENS", "Ada:toolkit-test:prover"),
        (
            "PROOFMESH_TOOLKIT_CATALOG",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/toolkit-catalog.json"
            ),
        ),
        (
            "PROOFMESH_IMPORT_SIGNATURE_INDEX",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/signature-index.json"
            ),
        ),
    ]))
    .unwrap();
    let fixture = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let test = local.spawn_local(check_scope(host, fixture));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_scope(host: HostConfig, fixture: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&fixture).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports,trusted_module_versions) VALUES
        ('allowed','Task.Allowed','True','[]','lean','["Mathlib"]','{}'),
        ('denied','Task.Denied','True','[]','lean','[]','{}'),
        ('pinned','Task.Pinned','True','[]','lean','["Mathlib"]','{"modules":{"Custom.Kit":{"version":"frozen"}}}')"#).execute(pool.pool()).await.unwrap();
    let url = format!(
        "{}/api/toolkit/search",
        spawn(build_host_router(&host).await.unwrap()).await
    );
    let client = Client::new();
    for (task, expected_count, sig_ready) in [
        ("allowed", 1, true),
        ("denied", 0, false),
        ("pinned", 1, false),
    ] {
        let response = client
            .get(&url)
            .query(&[
                ("query", "sieve"),
                ("task_id", task),
                ("only_importable", "true"),
            ])
            .bearer_auth("toolkit-test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(body["task_id"], task);
        let entries = body["entries"].as_array().unwrap();
        assert_eq!(entries.len(), expected_count);
        if let Some(kit) = entries.first() {
            assert_eq!(kit["importable_in_task"], true);
            assert_eq!(kit["signature_index_ready"], sig_ready);
            assert_eq!(kit["verifier_ready_observed"], false);
            assert_eq!(kit["verifier_ready"], false);
            assert_eq!(kit["reuse_mode"], "reference_or_request_import");
        }
    }
    pool.close().await;
}
