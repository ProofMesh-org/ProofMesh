//! PostgreSQL regression coverage for bounded `pm-host --migrate` lock waits.

use pm_data::{MigrationError, PgPoolConfig, PgPoolHandle};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn migration_process(
    dsn: &str,
    schema: &str,
    mode: &str,
    lock_timeout_ms: &str,
) -> std::process::Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pm-host"));
    command.env_clear();
    // Winsock needs SystemRoot to load its providers. Without it the child
    // exits on connection failure before it can exercise the migration lock.
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
        .env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_RUST_PG_SCHEMA", schema)
        .env("PGAPPNAME", schema)
        .env("PROOFMESH_MIGRATION_LOCK_TIMEOUT_MS", lock_timeout_ms)
        .arg(mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start migration CLI")
}

async fn wait_bounded(mut child: std::process::Child) -> std::process::Output {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if child.try_wait().expect("poll migration CLI").is_some() {
            return child
                .wait_with_output()
                .expect("collect migration CLI output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("migration CLI hung beyond the test's 8s safety bound");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn migration_lock_timeout_fails_without_partial_ledger_then_retry_succeeds() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        eprintln!("Skipping migration lock test (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect PG16 test database");
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .expect("generate isolated schema name");
    let schema = format!("pm_migration_lock_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .expect("create isolated migration schema");

    let scoped = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .expect("connect scoped migration-lock holder");
    let mut lock_tx = scoped
        .begin_read_write()
        .await
        .expect("begin lock transaction");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
        .execute(&mut *lock_tx)
        .await
        .expect("hold the same schema-scoped advisory lock as the migrator");

    let blocked = migration_process(&dsn, &schema, "--migrate", "100");
    let failed = wait_bounded(blocked).await;
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("lock timeout") || stderr.contains("LockNotAvailable"),
        "{stderr}"
    );

    // The migrator takes the advisory lock before creating the migration ledger.
    let ledger_exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(format!("{schema}.schema_migrations"))
        .fetch_one(admin.pool())
        .await
        .expect("check migration ledger after timed-out attempt");
    assert!(!ledger_exists, "timed-out migration left a partial ledger");

    lock_tx.rollback().await.expect("release advisory lock");
    let empty = wait_bounded(migration_process(
        &dsn,
        &schema,
        "--check-migrations",
        "1000",
    ))
    .await;
    assert!(!empty.status.success());
    let retry = migration_process(&dsn, &schema, "--migrate", "1000");
    let succeeded = wait_bounded(retry).await;
    assert!(
        succeeded.status.success(),
        "{}",
        String::from_utf8_lossy(&succeeded.stderr)
    );
    let latest: i32 = sqlx::query_scalar(&format!(
        "SELECT max(version) FROM {schema}.schema_migrations"
    ))
    .fetch_one(admin.pool())
    .await
    .expect("read completed migration version");
    let bundle = pm_data::load_schema_bundle().unwrap();
    assert_eq!(latest, bundle.migrations.last().unwrap().version);

    // A plain DDL conflict must also time out after the advisory lock succeeds.
    let mut ddl = scoped.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE schema_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *ddl)
        .await
        .unwrap();
    let blocked = wait_bounded(migration_process(&dsn, &schema, "--migrate", "100")).await;
    assert_eq!(blocked.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("lock timeout"));
    ddl.rollback().await.unwrap();

    let check = || {
        wait_bounded(migration_process(
            &dsn,
            &schema,
            "--check-migrations",
            "1000",
        ))
    };
    assert!(check().await.status.success());
    // Put a populated schema second on the path, just as public would be in a
    // tenant connection. Do not create or modify anything in the real public schema.
    let empty_schema = format!("pm_empty_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {empty_schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let mut config = PgPoolConfig::new(&dsn).with_schema(&empty_schema);
    config.max_connections = 1;
    let fallback = PgPoolHandle::connect(&config).await.unwrap();
    // Each operation discards its session. Set up and prove the fallback on
    // the sole connection again before exercising the other entry point.
    let expose_ledger = || async {
        let mut conn = fallback.pool().acquire().await.unwrap();
        sqlx::query("SELECT set_config('search_path', $1, false)")
            .bind(format!("{empty_schema}, {schema}"))
            .execute(&mut *conn)
            .await
            .unwrap();
        let (current, visible): (String, i32) =
            sqlx::query_as("SELECT current_schema()::text, max(version) FROM schema_migrations")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(current, empty_schema);
        assert_eq!(visible, latest);
    };
    expose_ledger().await;
    let error = pm_data::migrate::check_schema_migrations(&fallback, &bundle, 1000)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, MigrationError::Execute(message) if message.contains("schema_migrations")),
        "expected the tenant ledger to be absent: {error}"
    );
    expose_ledger().await;
    let error = pm_data::migrate::prepare_lease_index(&fallback, &bundle, 1000)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, MigrationError::Drift(message) if message.contains("verified 0042 ledger")),
        "expected a missing 0042 ledger before the build: {error}"
    );
    fallback.close().await;
    // Reuse the empty tenant for the CLI path. Preparation must neither
    // bootstrap it nor claim completion of the subsequent migration.
    let prepare = || {
        wait_bounded(migration_process(
            &dsn,
            &empty_schema,
            "--prepare-lease-index",
            "5000",
        ))
    };
    assert_eq!(prepare().await.status.code(), Some(2));
    let upgrade = PgPoolHandle::connect_isolated(&config).await.unwrap();
    let mut previous = bundle.clone();
    previous.migrations.retain(|m| m.version <= 42);
    pm_data::apply_schema_migrations(&upgrade, &previous, 1.)
        .await
        .unwrap();
    // An ordinary staging upload runs this command while the old Host is live.
    // It must reject the pending migration without preparing or recording 0043.
    let preflight = wait_bounded(migration_process(
        &dsn,
        &empty_schema,
        "--check-migrations",
        "5000",
    ))
    .await;
    assert_eq!(preflight.status.code(), Some(2));
    let still_pending: bool = sqlx::query_scalar(
        "SELECT max(version)=42 AND to_regclass('nodes_leased_by_owner') IS NULL FROM schema_migrations",
    ).fetch_one(upgrade.pool()).await.unwrap();
    assert!(still_pending, "read-only check must leave 0043 pending");
    let ready = prepare().await;
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    let untouched: bool = sqlx::query_scalar(
        "SELECT max(version)=42 AND to_regclass('nodes_leased_by_owner') IS NOT NULL FROM schema_migrations",
    ).fetch_one(upgrade.pool()).await.unwrap();
    assert!(untouched, "standalone build must leave the ledger at 0042");
    let done = wait_bounded(migration_process(&dsn, &empty_schema, "--migrate", "5000")).await;
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    pm_data::migrate::check_schema_migrations(&upgrade, &bundle, 1000)
        .await
        .unwrap();
    upgrade.close().await;
    sqlx::query(&format!("DROP SCHEMA {empty_schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();

    // A reader waiting for the migration must see its commit. Synchronize on
    // the actual lock wait instead of guessing how long the CLI needs to start.
    let mut writer = scoped.begin_read_write().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query("UPDATE schema_migrations SET checksum='' WHERE version=$1")
        .bind(latest)
        .execute(&mut *writer)
        .await
        .unwrap();
    let waiting = migration_process(&dsn, &schema, "--check-migrations", "5000");
    let deadline = Instant::now() + Duration::from_secs(4);
    let blocked = loop {
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_stat_activity
             WHERE application_name=$1 AND datname=current_database()
             AND state='idle' AND xact_start IS NULL
             AND query LIKE '%pg_try_advisory_lock_shared%')",
        )
        .bind(&schema)
        .fetch_one(admin.pool())
        .await
        .unwrap()
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    writer.commit().await.unwrap();
    let result = wait_bounded(waiting).await;
    assert!(blocked, "preflight did not wait for the writer");
    assert_eq!(result.status.code(), Some(2));
    // A live check must never adopt a missing checksum, even though --migrate can.
    let checksum: String =
        sqlx::query_scalar("SELECT checksum FROM schema_migrations WHERE version=$1")
            .bind(latest)
            .fetch_one(scoped.pool())
            .await
            .unwrap();
    assert_eq!(checksum, "");
    let repair = wait_bounded(migration_process(&dsn, &schema, "--migrate", "1000")).await;
    assert!(repair.status.success());
    assert!(check().await.status.success());
    sqlx::query(
        "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES ($1,'future',1,'')",
    )
    .bind(latest + 1)
    .execute(scoped.pool())
    .await
    .unwrap();
    assert_eq!(check().await.status.code(), Some(2));
    scoped.close().await;

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop isolated migration schema");
    admin.close().await;
}
