//! Verify that a saturated dedicated read pool cannot delay primary-pool writes.

use pm_data::{PgPoolConfig, PgPoolHandle};
use sqlx::Row;
use std::{
    env,
    time::{Duration, Instant},
};

#[path = "common/test_schema.rs"]
mod test_schema;

#[tokio::test]
async fn saturated_read_pool_does_not_starve_read_write_transactions() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping PostgreSQL read/write pool isolation test");
        return;
    };

    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_rw_pool").await;
    let config = PgPoolConfig {
        max_connections: 2,
        read_max_connections: Some(2),
        acquire_timeout: Duration::from_millis(800),
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    };
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    assert!(pool.read_pool().is_some());

    let mut setup = pool.begin_read_write().await.unwrap();
    sqlx::query("CREATE TABLE rw_pool_probe(id INTEGER PRIMARY KEY, value INTEGER)")
        .execute(&mut *setup)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rw_pool_probe(id, value) VALUES (1, 1)")
        .execute(&mut *setup)
        .await
        .unwrap();
    setup.commit().await.unwrap();

    let mut read_a = pool.begin_read_only().await.unwrap();
    let read_b = pool.begin_read_only().await.unwrap();
    let read_settings = sqlx::query(
        "SELECT current_setting('search_path') AS search_path,
                current_setting('statement_timeout') AS statement_timeout",
    )
    .fetch_one(&mut *read_a)
    .await
    .unwrap();

    let mut writer = pool.begin_read_write().await.unwrap();
    let write_settings = sqlx::query(
        "SELECT current_setting('search_path') AS search_path,
                current_setting('statement_timeout') AS statement_timeout",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    assert_eq!(
        read_settings.get::<String, _>("search_path"),
        write_settings.get::<String, _>("search_path")
    );
    assert_eq!(
        read_settings.get::<String, _>("statement_timeout"),
        write_settings.get::<String, _>("statement_timeout")
    );
    sqlx::query("UPDATE rw_pool_probe SET value = 2 WHERE id = 1")
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();

    assert!(
        tokio::time::timeout(Duration::from_millis(200), pool.begin_read_only())
            .await
            .is_err(),
        "the third read transaction must wait while both read-pool connections are held"
    );
    pool.health_check().await.unwrap();

    let started = Instant::now();
    let mut writer = tokio::time::timeout(Duration::from_millis(400), pool.begin_read_write())
        .await
        .expect("a saturated read pool must not block primary-pool acquisition")
        .unwrap();
    sqlx::query("UPDATE rw_pool_probe SET value = 3 WHERE id = 1")
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "primary-pool write exceeded the read-pool isolation budget"
    );

    drop((read_a, read_b));
    pool.close().await;

    let shared_config = PgPoolConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(200),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    };
    let shared = PgPoolHandle::connect(&shared_config).await.unwrap();
    assert!(shared.read_pool().is_none());
    let held_read = shared.begin_read_only().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), shared.begin_read_write())
            .await
            .is_err(),
        "shared-pool mode must retain the existing read/write contention behavior"
    );
    drop(held_read);
    shared.close().await;
    admin.close().await;
    test_schema::drop(&dsn, &schema).await;
}
