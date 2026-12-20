use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, StatusCode};
use serde_json::Value;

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
async fn standalone_toolkit_search_observes_frozen_postgres_scope() {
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
    let schema = format!("pm_toolkit_{suffix}");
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

async fn check_scope(mut host: HostConfig, fixture: PgPoolConfig) {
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

    let unscoped = client
        .get(&url)
        .query(&[("query", "sieve")])
        .bearer_auth("toolkit-test")
        .send()
        .await
        .unwrap();
    assert_eq!(unscoped.status(), StatusCode::OK);
    let unscoped_body: Value = serde_json::from_str(&unscoped.text().await.unwrap()).unwrap();
    let kit = &unscoped_body["entries"][0];
    assert_eq!(kit["id"], "sieve-kit");
    assert_eq!(kit["importable_in_task"], false);
    assert_eq!(kit["verifier_ready_observed"], false);
    assert_eq!(kit["reuse_mode"], "reference_or_request_import");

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
            assert_eq!(kit["id"], "sieve-kit");
            assert_eq!(kit["importable_in_task"], true);
            assert_eq!(kit["signature_index_ready"], sig_ready);
            assert_eq!(kit["verifier_ready_observed"], false);
            assert_eq!(kit["verifier_ready"], false);
            assert_eq!(kit["reuse_mode"], "reference_or_request_import");
        }
    }

    let absent = client
        .get(format!("{url}?query=sieve&task_id=absent"))
        .bearer_auth("toolkit-test")
        .send()
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);

    for bad in [
        "task_id=bad%0Aname",
        "task_id=%20",
        "limit=0&task_id=allowed",
        "offset=-1&task_id=allowed",
        "kind=unknown&task_id=allowed",
        "only_importable=maybe",
        "task_id=T&task_id=U",
    ] {
        let status = client
            .get(format!("{url}?query=sieve&{bad}"))
            .bearer_auth("toolkit-test")
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let credential_query = format!("{url}?query=pm_{}&task_id=allowed", "x".repeat(43));
    let credential_status = client
        .get(&credential_query)
        .bearer_auth("toolkit-test")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(credential_status, StatusCode::BAD_REQUEST);

    host.toolkit_catalog = None;
    let unavailable = format!(
        "{}/api/toolkit/search",
        spawn(build_host_router(&host).await.unwrap()).await
    );
    let response = client
        .get(&unavailable)
        .query(&[
            ("query", "sieve"),
            ("task_id", "allowed"),
            ("only_importable", "true"),
        ])
        .bearer_auth("toolkit-test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["available"], false);
    assert_eq!(body["task_id"], "allowed");

    pool.close().await;
}
