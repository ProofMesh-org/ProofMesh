use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
async fn gateway_evidence_matches_authorized_merge_in_postgres() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_evidence_{}_{}",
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
        ("PROOFMESH_RUST_ROUTES", "planner"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Ops:gateway-admin:admin;Alice:gateway-owner:planner;Bob:gateway-other:planner;Eve:gateway-reader:prover",
        ),
    ]))
    .unwrap();
    let local = tokio::task::LocalSet::new();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let test = local.spawn_local(check_gateway(config, fixture_config));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_gateway(config: HostConfig, fixture_config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    let db = pool.pool();
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,merged_source,merge_version) VALUES('L-demo','Demo','fixture','[]','lean','Alice','synthetic',2)").execute(db).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status,contributor,model_id,harness) VALUES('root','L-demo','fixture','[]','VERIFIED','Eve','model','client')").execute(db).await.unwrap();
    let base = spawn(build_host_router(&config).await.unwrap()).await;
    let client = Client::new();
    let report = format!("{base}/api/admin/goldbach/report");
    for (token, status) in [
        ("gateway-admin", StatusCode::OK),
        ("gateway-owner", StatusCode::OK),
        ("gateway-reader", StatusCode::FORBIDDEN),
    ] {
        let response = client
            .post(&report)
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(json!({"jobs":[]}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let get = |path: &str, token: &str| {
        client
            .get(format!("{base}/api/tasks/L-demo/{path}"))
            .bearer_auth(token)
            .send()
    };
    let credits = get("credits", "gateway-reader").await.unwrap();
    assert_eq!(credits.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&credits.text().await.unwrap()).unwrap();
    assert_eq!(value["primary_model"], "model");
    assert_eq!(value["primary_harness"], "client");
    let download = "certificate?download=1";
    let empty = get(download, "gateway-owner").await.unwrap();
    assert_eq!(empty.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&empty.text().await.unwrap()).unwrap()["status"],
        "NOT_QUEUED"
    );
    sqlx::query("INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,status,created_at,artifact,artifact_sha256,dependency_json)
        VALUES ('L-demo',2,encode(sha256(convert_to('synthetic','UTF8')),'hex'),'fixture','{}','READY',1,$1,encode(sha256($1),'hex'),'[]')")
        .bind(b"KPRF\x01fixture".as_slice()).execute(db).await.unwrap();
    for denied in ["gateway-other", "gateway-reader"] {
        assert_eq!(
            get(download, denied).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    for (path, body) in [("certificate", false), (download, true)] {
        let response = get(path, "gateway-owner").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(data["status"], "READY");
        assert_eq!(data["merge_version"], 2);
        for field in ["lean", "statement", "kproof", "overlays"] {
            assert_eq!(data.get(field).is_some(), body);
        }
    }
    sqlx::query("UPDATE tasks SET merge_version=3 WHERE task_id='L-demo'")
        .execute(db)
        .await
        .unwrap();
    let stale = get(download, "gateway-admin").await.unwrap();
    let data: Value = serde_json::from_str(&stale.text().await.unwrap()).unwrap();
    assert_eq!(data["status"], "NOT_QUEUED");
    assert!(data.get("kproof").is_none());
}
