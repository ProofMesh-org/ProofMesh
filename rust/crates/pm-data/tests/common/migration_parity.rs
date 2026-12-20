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

pub async fn replay_indexes(pool: &PgPoolHandle, bundle: &SchemaMigrationBundle) {
    let db = pool.pool();
    let indexes = [
        ("vjobs_queued_claim", "verification_jobs", "QUEUED"),
        ("vjobs_queued_expires", "verification_jobs", "QUEUED"),
        (
            "certificate_jobs_queued_claim",
            "certificate_jobs",
            "QUEUED",
        ),
        (
            "certificate_jobs_claimed_lease",
            "certificate_jobs",
            "CLAIMED",
        ),
        (
            "module_build_jobs_queued_claim",
            "module_build_jobs",
            "QUEUED",
        ),
        (
            "module_build_jobs_claimed_lease",
            "module_build_jobs",
            "CLAIMED",
        ),
    ];
    let before = recorded_versions(pool).await;
    for pass in 0..2 {
        for (name, table, state) in indexes {
            let (actual, definition): (String, String) = sqlx::query_as(
                "SELECT tablename::text,indexdef FROM pg_indexes
                 WHERE schemaname=current_schema() AND indexname=$1",
            )
            .bind(name)
            .fetch_one(db)
            .await
            .unwrap();
            assert_eq!(actual, table);
            assert!(
                definition.contains("WHERE") && definition.contains(&format!("status = '{state}'")),
                "{definition}"
            );
        }
        for name in [
            "release_verifier_slot",
            "internal_score_events_append_only_trigger",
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
        if pass == 0 {
            for (name, _, _) in indexes {
                sqlx::query(&format!("DROP INDEX {name}"))
                    .execute(db)
                    .await
                    .unwrap();
            }
            sqlx::query("DELETE FROM schema_migrations WHERE version=1")
                .execute(db)
                .await
                .unwrap();
            let replay = apply_schema_migrations(pool, bundle, 2100.).await.unwrap();
            assert_eq!(replay.applied_versions, [1]);
            assert_eq!(recorded_versions(pool).await, before);
        }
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
         AND ((table_name='exploration_events' AND column_name IN ('model_id','harness')
              AND data_type='text' AND is_nullable='NO' AND column_default=$1)
           OR (table_name='verifier_workers' AND column_name IN ('hardware','hardware_at')))
         ORDER BY column_name",
    ).bind("'unknown'::text").fetch_all(&mut *conn).await.unwrap();
    assert_eq!(columns, ["hardware", "hardware_at", "harness", "model_id"]);
    let index: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname=current_schema()
         AND indexname='exploration_claim_attribution'",
    )
    .fetch_one(conn)
    .await
    .unwrap();
    assert!(index.contains("USING btree (work_id, epoch)"));
    assert!(index.contains("WHERE (kind = 'claimed'::text)"));
}

pub async fn upgrade_from_three(pool: &PgPoolHandle, bundle: &SchemaMigrationBundle) {
    let db = pool.pool();
    let before = recorded_versions(pool).await;
    sqlx::raw_sql(
        "DROP TABLE runtime_settings;
        ALTER TABLE verifier_workers DROP COLUMN hardware, DROP COLUMN hardware_at;
        ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness;
        DROP INDEX exploration_claim_attribution;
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
    for migration in pending {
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
    for migration in pending {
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
