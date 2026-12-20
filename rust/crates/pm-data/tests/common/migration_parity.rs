//! PG16 counterparts of the historical migration and summary trigger tests.
use super::{apply_schema_migrations, recorded_versions, PgPoolHandle};
use pm_domain::SchemaMigrationBundle;
use std::time::Duration;

pub async fn summary_cursor(pool: &PgPoolHandle, failure_first: bool) {
    let db = pool.pool();
    let id = if failure_first {
        "failure-first"
    } else {
        "node-first"
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ($1,$1,'True','[]','lean')",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports) VALUES ($1,$1,'True','[]')")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    {
        let mut init_tx = db.begin().await.unwrap();
        pm_data::summary_changes::touch_node_summary_change(&mut init_tx, id, id)
            .await
            .unwrap();
        init_tx.commit().await.unwrap();
    }
    let summary = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT change_id FROM node_summary_changes WHERE node_id=$1 AND task_id=$1",
        )
        .bind(id)
    };
    let initial = summary().fetch_one(db).await.unwrap();
    let node = "UPDATE nodes SET version=version+1 WHERE node_id=$1";
    let failure = "INSERT INTO negative_cache(
        node_id,version,failure_class,strategy_fingerprint,tried_approach,lean_error_digest,
        verifiable_fact,recommended_action,model_family,compiler_fact,compiler_digest)
        VALUES ($1,1,'LOCAL_STUCK','','','','','','','','')";
    let (a, b) = if failure_first {
        (failure, node)
    } else {
        (node, failure)
    };
    let mut first = db.begin().await.unwrap();
    let mut second = db.begin().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout='10s'")
        .execute(&mut *second)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *second)
        .await
        .unwrap();
    sqlx::query(a).bind(id).execute(&mut *first).await.unwrap();
    pm_data::summary_changes::touch_node_summary_change_by_id(&mut first, id)
        .await
        .unwrap();
    let intermediate = summary().fetch_one(&mut *first).await.unwrap();
    assert!(intermediate > initial);
    // Observe the actual lock dependency instead of guessing the scheduler order.
    let release = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))",
            )
            .bind(pid)
            .fetch_one(&mut *first)
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("second writer never waited for the first");
        first.commit().await.unwrap();
    };
    let write = async {
        sqlx::query(b).bind(id).execute(&mut *second).await.unwrap();
        pm_data::summary_changes::touch_node_summary_change_by_id(&mut second, id)
            .await
            .unwrap();
        second.commit().await.unwrap();
    };
    tokio::join!(release, write);
    let latest = summary().fetch_all(db).await.unwrap();
    assert_eq!(latest.len(), 1);
    assert!(latest[0] > intermediate);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT version::bigint, (SELECT count(*) FROM negative_cache WHERE node_id=$1)
         FROM nodes WHERE node_id=$1",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(counts, (2, 1));
}

pub async fn replay_indexes(pool: &PgPoolHandle, _bundle: &SchemaMigrationBundle) {
    let db = pool.pool();
    for name in [
        "internal_score_events_append_only_trigger",
        "internal_score_events_no_truncate_trigger",
    ] {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
             JOIN pg_namespace n ON n.oid=c.relnamespace
             WHERE n.nspname=current_schema() AND NOT t.tgisinternal AND t.tgname=$1)",
        )
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap();
        assert!(found, "missing {name}");
    }
    for retired in [
        "clear_participant_budget",
        "summary_on_insert",
        "summary_on_update",
        "summary_on_failure",
        "summary_on_failure_update",
        "release_certificate_slot",
        "remove_certificate_slot",
        "release_verifier_slot",
        "release_build_slot",
    ] {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
             JOIN pg_namespace n ON n.oid=c.relnamespace
             WHERE n.nspname=current_schema() AND NOT t.tgisinternal AND t.tgname=$1)",
        )
        .bind(retired)
        .fetch_one(db)
        .await
        .unwrap();
        assert!(!found, "retired trigger {retired} must be dropped");
    }
}

async fn check_upgrade_shape(conn: &mut sqlx::PgConnection) {
    let settings: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns
         WHERE table_schema=current_schema() AND table_name='runtime_settings' ORDER BY ordinal_position",
    ).fetch_all(&mut *conn).await.unwrap();
    assert_eq!(settings, ["name", "value", "version"]);
    let constraints: Vec<(String, String)> = sqlx::query_as(
        "SELECT conname::text,pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conrelid=(current_schema() || '.runtime_settings')::regclass",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    for (name, definition) in [
        ("runtime_settings_pkey", "PRIMARY KEY (name)"),
        ("runtime_settings_version_check", "CHECK ((version > 0))"),
    ] {
        assert!(
            constraints.contains(&(name.into(), definition.into())),
            "{constraints:?}"
        );
    }
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns WHERE table_schema=current_schema()
         AND table_name='exploration_events' AND column_name IN ('model_id','harness')
         AND data_type='text' AND is_nullable='NO' AND column_default=$1
         ORDER BY column_name",
    )
    .bind("'unknown'::text")
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert_eq!(columns, ["harness", "model_id"]);
    let index: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname=current_schema()
         AND indexname='exploration_claim_attribution'",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert!(index.contains("USING btree (work_id, epoch)"));
    assert!(index.contains("WHERE (kind = 'claimed'::text)"));
    for dropped_table in ["verifier_workers", "patrol_candidates"] {
        let dropped: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(dropped_table)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert!(
            dropped.is_none(),
            "post-cutover migrations must drop {dropped_table}"
        );
    }
}

pub async fn upgrade_from_three(pool: &PgPoolHandle, bundle: &SchemaMigrationBundle) {
    let db = pool.pool();
    let before = recorded_versions(pool).await;
    // Recreate a clean v3 snapshot so historical migrations 0004..0026 execute
    // against their original base DDL before migrations 0025/0026 drop retired tables.
    sqlx::raw_sql(&bundle.base_schema)
        .execute(db)
        .await
        .unwrap();
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS runtime_settings;
        ALTER TABLE IF EXISTS verifier_workers DROP COLUMN IF EXISTS hardware, DROP COLUMN IF EXISTS hardware_at;
        ALTER TABLE IF EXISTS exploration_events DROP COLUMN IF EXISTS model_id, DROP COLUMN IF EXISTS harness;
        DROP INDEX IF EXISTS exploration_claim_attribution;
        DELETE FROM schema_migrations WHERE version>3;",
    )
    .execute(db)
    .await
    .unwrap();
    assert_eq!(recorded_versions(pool).await, before[..4]);
    let pending = &bundle.migrations[bundle.migrations.partition_point(|m| m.version <= 3)..];
    let names: Vec<_> = pending
        .iter()
        .map(|m| (m.version, m.name.as_str()))
        .collect();
    // This is the historical fixture prefix. Later migrations must run too.
    assert!(
        names.starts_with(&[
            (4, "runtime-settings"),
            (5, "exploration-attribution"),
            (6, "bootstrap-data-repair"),
            (7, "verifier-hardware"),
            (8, "event-outbox"),
            (9, "event-results")
        ]),
        "changed historical migration sequence: {names:?}"
    );

    // Prove the upgrade SQL works without the current base DDL repairing objects first.
    let mut trial = db.begin().await.unwrap();
    for migration in pending.iter().filter(|m| m.version < 25) {
        sqlx::raw_sql(&migration.sql)
            .execute(&mut *trial)
            .await
            .unwrap();
    }
    // Re-running pre-cutover migrations before migration 0025 drops verifier tables
    // must remain idempotent.
    for migration in pending.iter().filter(|m| m.version < 25) {
        sqlx::raw_sql(&migration.sql)
            .execute(&mut *trial)
            .await
            .unwrap();
    }
    for migration in pending.iter().filter(|m| m.version >= 25) {
        sqlx::raw_sql(&migration.sql)
            .execute(&mut *trial)
            .await
            .unwrap();
    }
    check_upgrade_shape(&mut trial).await;
    trial.rollback().await.unwrap();

    let applied = apply_schema_migrations(pool, bundle, 2200.).await.unwrap();
    assert_eq!(applied.applied_versions, super::versions_after(bundle, 3));
    check_upgrade_shape(&mut db.acquire().await.unwrap()).await;
    let again = apply_schema_migrations(pool, bundle, 2300.).await.unwrap();
    assert!(again.applied_versions.is_empty());
    assert_eq!(recorded_versions(pool).await, before);
    sqlx::query("INSERT INTO runtime_settings VALUES ('policy','{}',3)")
        .execute(db)
        .await
        .unwrap();
    // Re-running runtime-settings (0004) and post-cutover migrations (0025+)
    // preserves existing rows and constraints without reviving dropped verifier tables.
    for migration in pending.iter().filter(|m| m.version == 4 || m.version >= 25) {
        sqlx::raw_sql(&migration.sql).execute(db).await.unwrap();
    }
    let error = sqlx::query("INSERT INTO runtime_settings VALUES ('zero','{}',0)")
        .execute(db)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    sqlx::query("INSERT INTO runtime_settings VALUES ('one','{}',1)")
        .execute(db)
        .await
        .unwrap();
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, version FROM runtime_settings ORDER BY name")
            .fetch_all(db)
            .await
            .unwrap();
    assert_eq!(rows, [("one".into(), 1), ("policy".into(), 3)]);
}
