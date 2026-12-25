use super::*;
use pm_data::{migrate::check_schema_migrations, migration_checksum};
use pm_domain::SchemaMigrationBundle;

pub(super) async fn run(dsn: &str, current: &SchemaMigrationBundle, schema: &str, research: bool) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    ensure_migration_schema(&admin, schema).await.unwrap();
    admin.close().await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    // Rebuild the historical lineage from the original SQL (only its header changed).
    let mut dev = current.clone();
    let mut pause = dev
        .migrations
        .iter()
        .find(|m| m.version == 39)
        .unwrap()
        .clone();
    pause.sql = pause
        .sql
        .replacen("-- Migration 0039 ", "-- Migration 0033 ", 1);
    pause.version = 33;
    pause.checksum = migration_checksum(&pause.name, &pause.sql);
    dev.migrations.retain(|m| m.version < 33);
    dev.migrations.push(pause.clone());
    apply_schema_migrations(&pool, &dev, 1.5).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,dispatch_enabled,pause_reason)
         VALUES ('saved','Demo','True','[]','lean',0,'operator_hold');
         INSERT INTO exploration_settings(task_id,max_active,draft_limit) VALUES ('saved',2,3);
         INSERT INTO proposal_attempts(member_key,created_at) VALUES ('sample',4.0);"
    ).execute(pool.pool()).await.unwrap();
    if research {
        seed_research(&pool, current).await;
    }
    let original = recorded_versions(&pool).await;
    // The read-only preflight must continue to reject this lineage.
    assert!(matches!(
        check_schema_migrations(&pool, current, 5000).await,
        Err(MigrationError::Drift(_))
    ));
    assert_eq!(recorded_versions(&pool).await, original);
    check_drift(&pool, current, &pause.checksum).await;

    // Fail after the archival DDL, rekey and actual TTL migration.
    let mut mismatched = current.clone();
    mismatched
        .triggers
        .push_str("\nUPDATE schema_migrations SET name='wrong' WHERE version=39;");
    assert!(matches!(
        apply_schema_migrations(&pool, &mismatched, 2.).await,
        Err(MigrationError::Drift(_))
    ));
    assert_eq!(recorded_versions(&pool).await, original);

    let mut broken = current.clone();
    broken.triggers.push_str("\nSELECT 1 / 0;");
    assert!(matches!(
        apply_schema_migrations(&pool, &broken, 2.).await,
        Err(MigrationError::Execute(_))
    ));
    assert_eq!(recorded_versions(&pool).await, original);
    let intact: bool = sqlx::query_scalar(
        "SELECT to_regclass('pm_dev33_schema_migrations') IS NULL
         AND to_regclass('pm_dev33_proposal_attempts') IS NULL
         AND EXISTS (SELECT FROM proposal_attempts WHERE member_key = 'sample')
         AND NOT EXISTS (SELECT FROM pg_attribute WHERE attrelid = 'pm_project_dispatch_guards'::regclass
                         AND attname = 'expires_at' AND NOT attisdropped)"
    ).fetch_one(pool.pool()).await.unwrap();
    assert!(intact);

    let (a, b) = tokio::join!(
        apply_schema_migrations(&pool, current, 3.),
        apply_schema_migrations(&pool, current, 3.),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.applied_versions.is_empty() || b.applied_versions.is_empty());
    let expected: Vec<_> = versions_after(current, 32)
        .into_iter()
        .filter(|&v| v != 39)
        .collect();
    assert_eq!([a.applied_versions, b.applied_versions].concat(), expected);
    check_schema_migrations(&pool, current, 5000).await.unwrap();
    let archived: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT version, name, checksum FROM pm_dev33_schema_migrations ORDER BY version",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(archived, original);
    if research {
        let preserved: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM research_project_subscriptions WHERE project_id='project')
             AND (SELECT count(*) FROM pm_dev33_schema_migrations
                  WHERE version BETWEEN 13 AND 15 AND applied_at < 1) = 3
             AND NOT EXISTS (SELECT FROM schema_migrations WHERE version BETWEEN 13 AND 15)",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(preserved);
    }
    let preserved: bool = sqlx::query_scalar(
        "SELECT (SELECT applied_at = 1.5 FROM schema_migrations WHERE version = 39)
         AND (SELECT applied_at = 3. FROM schema_migrations WHERE version = 33)
         AND (SELECT checksum = $1 FROM pm_dev33_schema_migrations WHERE version = 33)
         AND EXISTS (SELECT FROM pg_attribute WHERE attrelid = 'pm_project_dispatch_guards'::regclass
                     AND attname = 'expires_at' AND NOT attisdropped)
         AND EXISTS (SELECT FROM tasks WHERE task_id = 'saved' AND dispatch_enabled = 0 AND pause_reason = 'operator_hold')
         AND to_regclass('proposal_attempts') IS NULL
         AND EXISTS (SELECT FROM pm_dev33_proposal_attempts WHERE member_key = 'sample')"
    ).bind(&pause.checksum).fetch_one(pool.pool()).await.unwrap();
    assert!(preserved);
    sqlx::query("DELETE FROM tasks WHERE task_id = 'saved'")
        .execute(pool.pool())
        .await
        .unwrap();
    let retained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pm_dev33_exploration_settings WHERE task_id = 'saved'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(retained, 1);
    pool.close().await;
}

async fn check_drift(pool: &PgPoolHandle, current: &SchemaMigrationBundle, old: &str) {
    for checksum in ["", "unknown"] {
        sqlx::query("UPDATE schema_migrations SET checksum = $1 WHERE version = 33")
            .bind(checksum)
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(matches!(
            apply_schema_migrations(pool, current, 2.).await,
            Err(MigrationError::Drift(_))
        ));
    }
    sqlx::query("UPDATE schema_migrations SET checksum = $1 WHERE version = 33")
        .bind(old)
        .execute(pool.pool())
        .await
        .unwrap();
    for (change, restore) in [
        ("UPDATE schema_migrations SET name='other' WHERE version=32",
         "UPDATE schema_migrations SET name='node-contributor-changes' WHERE version=32"),
        ("INSERT INTO schema_migrations(version,name,applied_at) VALUES (39,'task-pause-reason',1)",
         "DELETE FROM schema_migrations WHERE version=39"),
        ("ALTER TABLE tasks RENAME COLUMN pause_reason TO saved_reason",
         "ALTER TABLE tasks RENAME COLUMN saved_reason TO pause_reason"),
    ] {
        sqlx::query(change).execute(pool.pool()).await.unwrap();
        let before = recorded_versions(pool).await;
        assert!(matches!(
            apply_schema_migrations(pool, current, 2.).await,
            Err(MigrationError::Drift(_))
        ));
        assert_eq!(recorded_versions(pool).await, before);
        sqlx::query(restore).execute(pool.pool()).await.unwrap();
    }
    let mut changed = current.clone();
    let shifted = changed
        .migrations
        .iter_mut()
        .find(|m| m.version == 39)
        .unwrap();
    shifted.sql.push_str("\nSELECT 1;");
    shifted.checksum = migration_checksum(&shifted.name, &shifted.sql);
    assert!(matches!(
        apply_schema_migrations(pool, &changed, 2.).await,
        Err(MigrationError::Drift(_))
    ));
}

// Exercise the three archived ledger rows independently of the implementation
// constants (captured from the 66a610c9 release). No retired application SQL
// is required by the migrator.
async fn seed_research(pool: &PgPoolHandle, current: &SchemaMigrationBundle) {
    sqlx::raw_sql(
        "CREATE TABLE research_project_subscriptions (project_id text);
         INSERT INTO research_project_subscriptions VALUES ('project');
         INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES
         (13,'research-closeout-ledger',0.5,'59e807349c7f54021efeaeb1560cfce033f92b573f2e7baca9dfb6ea264df203'),
         (14,'research-closeout-hardening',0.6,'524c4b74f199795aaab3e32b204a7ea073b7bae737803aadbc7a9451373693bc');",
    ).execute(pool.pool()).await.unwrap();
    for change in [
        "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES
              (15,'research-closeout-extended',0.7,'unknown')",
        "UPDATE schema_migrations SET checksum='75998770400392298242a2d04b99fb29ed9334fde6e45612cdc378dd10c3d410',
              name='other' WHERE version=15",
        "UPDATE schema_migrations SET name='research-closeout-extended' WHERE version=15",
    ] {
        let before = recorded_versions(pool).await;
        let error = apply_schema_migrations(pool, current, 2.).await.unwrap_err();
        assert!(matches!(error, MigrationError::Drift(ref msg) if msg.contains("research migration 15")));
        assert_eq!(recorded_versions(pool).await, before);
        sqlx::query(change).execute(pool.pool()).await.unwrap();
    }
}
