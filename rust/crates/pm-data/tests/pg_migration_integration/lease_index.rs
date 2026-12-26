//! Exercise actual concurrent builds and retries against PostgreSQL 16.
use super::{cleanup_schema, dsn_or_skip, recorded_versions, test_schema};
use pm_data::{
    apply_schema_migrations, apply_schema_migrations_with_lock_timeout, load_schema_bundle,
    migrate::{check_schema_migrations, prepare_lease_index},
    MigrationError, PgPoolConfig, PgPoolHandle,
};
use std::time::Duration;

// A concurrent index validation can wait on the virtual transaction of
// either lock waiter. Observe the actual connections while the lock is busy.
async fn assert_waiters_outside_transactions(
    check: &PgPoolHandle,
    writers: &PgPoolHandle,
    config: &PgPoolConfig,
    schema: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
) {
    let bootstrap = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..config.clone()
    })
    .await
    .unwrap();
    let mut holder = writers.begin_read_write().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(schema)
        .execute(&mut *holder)
        .await
        .unwrap();
    let mut pids = Vec::new();
    for handle in [check, &bootstrap] {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(handle.pool())
            .await
            .unwrap();
        pids.push(pid);
    }
    let observer = async {
        for pid in pids {
            loop {
                let idle: Option<bool> = sqlx::query_scalar(
                    "SELECT xact_start IS NULL FROM pg_stat_activity
                     WHERE pid=$1 AND state LIKE 'idle%' AND query LIKE '%pg_try_advisory%'",
                )
                .bind(pid)
                .fetch_optional(writers.pool())
                .await
                .unwrap();
                if let Some(outside_tx) = idle {
                    assert!(
                        outside_tx,
                        "lock waiter retained a transaction between probes"
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        holder.rollback().await.unwrap();
    };
    let (checked, created, observed) = tokio::join!(
        check_schema_migrations(check, bundle, 5000),
        pm_data::ensure_migration_schema_with_lock_timeout(&bootstrap, schema, Some(5000)),
        tokio::time::timeout(Duration::from_secs(4), observer),
    );
    observed.expect("did not observe the two schema lock waiters");
    checked.unwrap();
    created.unwrap();
    bootstrap.close().await;
}

async fn contract(dsn: &str, schema: &str) {
    let config = PgPoolConfig::new(dsn).with_schema(schema);
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..config.clone()
    })
    .await
    .unwrap();
    let writers = PgPoolHandle::connect(&config).await.unwrap();
    let db = writers.pool();
    let mut bundle = load_schema_bundle().unwrap();
    bundle.migrations.retain(|m| m.version <= 43);
    let mut previous = bundle.clone();
    previous.migrations.retain(|m| m.version <= 42);
    let prepare = || prepare_lease_index(&pool, &bundle, 5000);
    let apply = || apply_schema_migrations_with_lock_timeout(&pool, &bundle, 2., Some(5000));

    assert!(matches!(prepare().await, Err(MigrationError::Drift(_))));
    apply_schema_migrations(&pool, &previous, 1.).await.unwrap();
    let before = recorded_versions(&pool).await;
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
             VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_expires_at)
             VALUES ('n','t','True','[]','LEASED','member:slot',1000.)",
    )
    .execute(db)
    .await
    .unwrap();

    // Neither a mismatching ledger nor a name collision permits online DDL.
    sqlx::query("UPDATE schema_migrations SET checksum='broken' WHERE version=42")
        .execute(db)
        .await
        .unwrap();
    assert!(matches!(apply().await, Err(MigrationError::Drift(_))));
    assert!(matches!(prepare().await, Err(MigrationError::Drift(_))));
    sqlx::query("UPDATE schema_migrations SET checksum=$1 WHERE version=42")
        .bind(&before.last().unwrap().2)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("CREATE INDEX nodes_leased_by_owner ON nodes(node_id)")
        .execute(db)
        .await
        .unwrap();
    assert!(matches!(prepare().await, Err(MigrationError::Drift(_))));
    assert!(matches!(apply().await, Err(MigrationError::Drift(_))));
    sqlx::query("DROP INDEX nodes_leased_by_owner")
        .execute(db)
        .await
        .unwrap();

    // A real interrupted build leaves an INVALID index, never a ledger row.
    let mut blocker = writers.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE nodes IN ROW EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let error = apply_schema_migrations_with_lock_timeout(&pool, &bundle, 2., Some(250))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("lock timeout"), "{error}");
    blocker.rollback().await.unwrap();
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid='nodes_leased_by_owner'::regclass",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(!valid);
    assert_eq!(recorded_versions(&pool).await, before);

    // Do not enqueue a DROP behind unrelated maintenance or another
    // concurrent builder temporarily exposing an invalid entry.
    let mut maintenance = writers.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE nodes IN SHARE UPDATE EXCLUSIVE MODE")
        .execute(&mut *maintenance)
        .await
        .unwrap();
    let busy = prepare().await.unwrap_err();
    assert!(busy.to_string().contains("maintenance"), "{busy}");
    maintenance.rollback().await.unwrap();

    // Retry through the standalone step. Its second run must reuse the same
    // index. The preflight must still reject the pending version.
    prepare().await.unwrap();
    let oid = || {
        sqlx::query_scalar::<_, i64>("SELECT 'nodes_leased_by_owner'::regclass::oid::bigint")
            .fetch_one(db)
    };
    let built = oid().await.unwrap();
    prepare().await.unwrap();
    assert_eq!(oid().await.unwrap(), built);
    assert_eq!(recorded_versions(&pool).await, before);
    assert!(matches!(
        check_schema_migrations(&pool, &bundle, 1000).await,
        Err(MigrationError::Drift(_))
    ));

    // A failed transaction must leave only the prepared index. Even an
    // ordinary IF NOT EXISTS would wait for this writer and time out.
    let mut blocker = writers.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE nodes IN ROW EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let mut failing = bundle.clone();
    failing.triggers = "SELECT 1/0".into();
    let error = apply_schema_migrations_with_lock_timeout(&pool, &failing, 2., Some(1000))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("division by zero"), "{error}");
    assert_eq!(recorded_versions(&pool).await, before);
    assert_eq!(apply().await.unwrap().applied_versions, [43]);
    blocker.rollback().await.unwrap();
    assert_eq!(oid().await.unwrap(), built);
    check_schema_migrations(&pool, &bundle, 1000).await.unwrap();

    assert_waiters_outside_transactions(&pool, &writers, &config, schema, &bundle).await;

    // Simulate physical drift, then reset this disposable schema to 0042.
    sqlx::query("DROP INDEX nodes_leased_by_owner")
        .execute(db)
        .await
        .unwrap();
    assert!(matches!(
        check_schema_migrations(&pool, &bundle, 1000).await,
        Err(MigrationError::Drift(_))
    ));
    assert!(matches!(apply().await, Err(MigrationError::Drift(_))));
    sqlx::query("DELETE FROM schema_migrations WHERE version=43")
        .execute(db)
        .await
        .unwrap();

    let mut blocker = writers.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE nodes IN ROW EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let during_build = async {
        // Synchronize on the actual progress view, not a fixed sleep.
        tokio::time::timeout(Duration::from_secs(4), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM pg_stat_progress_create_index
                 WHERE relid='nodes'::regclass AND command='CREATE INDEX CONCURRENTLY'
                   AND datid=(SELECT oid FROM pg_database WHERE datname=current_database()))",
            )
            .fetch_one(db)
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("online upgrade did not reach concurrent build");
        let (checked, bootstrapped, ()) = tokio::join!(
            check_schema_migrations(&writers, &bundle, 5000),
            pm_data::ensure_migration_schema_with_lock_timeout(&writers, schema, Some(5000)),
            async {
                let mut writer = writers.begin_read_write().await.unwrap();
                sqlx::query("SET LOCAL lock_timeout='1s'")
                    .execute(&mut *writer)
                    .await
                    .unwrap();
                let changed = sqlx::query(
                    "UPDATE nodes SET lease_expires_at=2000 WHERE node_id='n'
                                  AND claimed_by='member:slot' AND status='LEASED'",
                )
                .execute(&mut *writer)
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
                writer.commit().await.unwrap();
                blocker.rollback().await.unwrap();
            }
        );
        checked.unwrap();
        bootstrapped.unwrap();
    };
    let (first, second, ()) = tokio::join!(
        apply(),
        apply_schema_migrations_with_lock_timeout(&writers, &bundle, 3., Some(5000)),
        during_build,
    );
    let mut applied = first.unwrap().applied_versions;
    applied.extend(second.unwrap().applied_versions);
    assert_eq!(applied, [43]);
    assert_eq!(
        sqlx::query_scalar::<_, f64>("SELECT lease_expires_at FROM nodes WHERE node_id='n'")
            .fetch_one(db)
            .await
            .unwrap(),
        2000.
    );
    check_schema_migrations(&pool, &bundle, 1000).await.unwrap();
    prepare().await.unwrap();
    pool.close().await;
    writers.close().await;
}

#[test]
fn online_lease_index_upgrade() {
    let Some(dsn) = dsn_or_skip() else { return };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let schema = runtime.block_on(async {
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        let schema = test_schema::create(&admin, "pm_lease_index").await;
        admin.close().await;
        schema
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(contract(&dsn, &schema));
    }));
    runtime.block_on(cleanup_schema(&dsn, &schema));
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}
