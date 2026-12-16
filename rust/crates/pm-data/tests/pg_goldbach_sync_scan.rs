//! #726 slice 1: Real PostgreSQL 16 integration contract for the Goldbach
//! gap-discovery scan — catalogue diff, tiered staging snapshot, first-seen
//! tracking, health read with rolling-window counters, and failure recording.
//! Mirrors the mock contract in the `scan` unit tests but exercises the
//! production `PgRepositories` SQL. The scan is read-only against business
//! rows: task creation stays on the authenticated selective-import path.

use pm_data::{
    goldbach_sync::scan::{
        record_goldbach_sync_error, run_goldbach_sync_scan, GoldbachSyncHealthRepository,
        STAGE_CANDIDATE, STAGE_OBSERVE,
    },
    DataError, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

fn catalogue() -> serde_json::Value {
    json!({
        "catalogue_revision": "rev-726",
        "gaps": [
            {"id": "L-goldbach-a", "proved": false, "statement_sha256": "aa"},
            {"id": "L-goldbach-b", "proved": false, "statement_sha256": "bb"},
            {"id": "L-goldbach-c", "proved": true}
        ]
    })
}

#[tokio::test]
async fn postgres_goldbach_sync_scan_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_syncscan_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_secs(10)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());

    // Seed one imported Goldbach task plus its lifecycle notes so the rolling
    // counters have content. `L-goldbach-b` stays absent: it is the discovered
    // gap under test.
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status) \
         VALUES('L-goldbach-a','M','stmt-L','[]','lean','ACTIVE')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let first_scan_at = 1_700_000_000.;
    for kind in ["goldbach_created", "goldbach_grace_period"] {
        sqlx::query(
            "INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at) \
             VALUES('L-goldbach-a','goldbach-gateway:auto','host','authoritative',$1,'x',$2)",
        )
        .bind(kind)
        .bind(first_scan_at - 10.)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let allow = vec!["L-goldbach-".to_string()];

    // 1. First scan: a is imported, c is proved, b is the discovered gap and
    //    matches the staging allow-list.
    let report = run_goldbach_sync_scan(&pool, &catalogue(), first_scan_at, &allow)
        .await
        .unwrap();
    assert_eq!(report.catalogue_revision.as_deref(), Some("rev-726"));
    assert_eq!(report.open_gaps, 2);
    assert_eq!(report.imported_gaps, 1);
    assert_eq!(report.missing_total, 1);
    assert_eq!(report.candidates, 1);
    assert_eq!(report.invalid_skipped, 0);
    assert!(!report.truncated);
    assert_eq!(report.persisted_items, 1);

    // The scan is read-only against business rows.
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(tasks, 1, "scan must not create tasks");

    // 2. Health read surfaces the snapshot plus rolling-window counters.
    let health = repo
        .goldbach_sync_health(first_scan_at + 50.)
        .await
        .unwrap();
    assert_eq!(health["schema_version"], json!(1));
    assert_eq!(health["catalogue_revision"], json!("rev-726"));
    assert_eq!(health["open_gaps"], json!(2));
    assert_eq!(health["imported_gaps"], json!(1));
    assert_eq!(health["missing_total"], json!(1));
    assert_eq!(health["candidates"], json!(1));
    assert_eq!(health["created_last_24h"], json!(1));
    assert_eq!(health["paused_last_24h"], json!(1));
    assert_eq!(health["scanned_age_seconds"], json!(50.));
    assert_eq!(health["missing_items"][0]["id"], json!("L-goldbach-b"));
    assert_eq!(health["missing_items"][0]["stage"], json!(STAGE_CANDIDATE));
    assert_eq!(
        health["missing_items"][0]["first_seen_at"],
        json!(first_scan_at)
    );

    // 3. A second scan keeps `first_seen_at` and refreshes `last_seen_at`; a
    //    gap outside the allow-list stays observation-only.
    let allow_empty: Vec<String> = Vec::new();
    let report2 = run_goldbach_sync_scan(&pool, &catalogue(), first_scan_at + 100., &allow_empty)
        .await
        .unwrap();
    assert_eq!(report2.missing_total, 1);
    assert_eq!(report2.candidates, 0);
    let health2 = repo
        .goldbach_sync_health(first_scan_at + 100.)
        .await
        .unwrap();
    assert_eq!(
        health2["missing_items"][0]["first_seen_at"],
        json!(first_scan_at)
    );
    assert_eq!(
        health2["missing_items"][0]["last_seen_at"],
        json!(first_scan_at + 100.)
    );
    assert_eq!(health2["missing_items"][0]["stage"], json!(STAGE_OBSERVE));

    // 4. A failed scan records the error without moving the last good counts.
    record_goldbach_sync_error(
        &pool,
        "rate_limited",
        first_scan_at + 300.,
        first_scan_at + 150.,
    )
    .await
    .unwrap();
    let health3 = repo
        .goldbach_sync_health(first_scan_at + 150.)
        .await
        .unwrap();
    assert_eq!(health3["last_error"], json!("rate_limited"));
    assert_eq!(health3["retry_after"], json!(first_scan_at + 300.));
    assert_eq!(health3["scanned_at"], json!(first_scan_at + 100.));
    assert_eq!(health3["missing_total"], json!(1));

    // Out-of-order direct writes must preserve the active deadline as well.
    for started in [
        first_scan_at + 125.,
        first_scan_at + 150.,
        first_scan_at + 200.,
    ] {
        let stale = run_goldbach_sync_scan(&pool, &json!({"gaps":[]}), started, &allow).await;
        assert!(matches!(stale, Err(DataError::Conflict(_))));
        record_goldbach_sync_error(&pool, "late", 0., started)
            .await
            .unwrap();
    }
    assert_eq!(
        repo.goldbach_sync_health(first_scan_at + 150.)
            .await
            .unwrap(),
        health3
    );

    // 5. An unknown snapshot version is rejected, not silently merged.
    sqlx::query(
        "UPDATE runtime_settings SET value='{\"schema_version\":99}' WHERE name='goldbach_sync_health'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let err = repo
        .goldbach_sync_health(first_scan_at + 200.)
        .await
        .expect_err("unknown snapshot version must be rejected");
    assert!(
        matches!(err, DataError::Decode(_)),
        "unexpected error: {err:?}"
    );

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
