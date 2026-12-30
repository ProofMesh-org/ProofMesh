use super::*;

pub(super) async fn run_legacy_repair_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.base_schema)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.migration_table_sql)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.migration_table_upgrade_sql)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES(0,'base-ddl',1.0,'')")
        .execute(pool.pool()).await.unwrap();
    for migration in &bundle.migrations[..5] {
        sqlx::query(
            "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES($1,$2,1.0,$3)",
        )
        .bind(migration.version)
        .bind(&migration.name)
        .bind(&migration.checksum)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES('repair_task','Demo','True','[]','lean')")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status,version,claimed_by,lease_epoch,lease_expires_at,model_id,model_family,harness,harness_version) VALUES('repair_node','repair_task','True','[]','LEASED',3,'agent :session',7,9999999999,'model-x','family-x','codex','v1')")
        .execute(pool.pool()).await.unwrap();
    // Historical agent suffixes can exceed a B-tree entry. Migration 0041
    // must index this lease without imposing a new limit on claimed_by.
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_epoch,lease_expires_at)
         SELECT 'long_agent','repair_task','True','[]','LEASED',
                'member:' || string_agg(md5(i::text), '' ORDER BY i), 1, 1234.5
         FROM generate_series(1,256) AS ids(i)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES('repair_proposal','repair_task','repair_node','member','[]','by trivial','old version',2,1.0)")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES('repair_worker','worker-owner','lean',1.0)")
        .execute(pool.pool()).await.unwrap();
    let applied = apply_schema_migrations(&pool, bundle, 2.0).await.unwrap();
    assert_eq!(applied.applied_versions, versions_after(bundle, 5));
    let dropped_owner_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('verifier_worker_owners')::text")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(
        dropped_owner_table.is_none(),
        "migration 0026 must drop verifier_worker_owners after historical repair"
    );
    let proposal_status: String = sqlx::query_scalar(
        "SELECT status FROM replan_proposals WHERE proposal_id='repair_proposal'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(proposal_status, "SUPERSEDED");
    let session: (String, String, i32, String, String) = sqlx::query_as("SELECT agent_id,member_key,lease_epoch,model_family,harness FROM contribution_sessions WHERE node_id='repair_node' AND outcome='ACTIVE'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(
        session,
        (
            "agent :session".into(),
            "agent".into(),
            7,
            "family-x".into(),
            "codex".into()
        )
    );
    apply_schema_migrations(&pool, bundle, 3.0).await.unwrap();
    let session_count: i64 = sqlx::query_scalar("SELECT count(*) FROM contribution_sessions WHERE node_id='repair_node' AND lease_epoch=7 AND outcome='ACTIVE'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(session_count, 1, "repair migration must be idempotent");
    assert_leased_nodes_index(&pool, schema).await;
    pool.close().await;
}

async fn assert_leased_nodes_index(pool: &PgPoolHandle, schema: &str) {
    use pm_data::{queue_channel_for_schema, LeaseReclaimer, PgRepositories};

    // Check the physical key, predicate and absence of INCLUDE columns
    // independently of the planner's cost estimates on this tiny fixture.
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid AND indisready AND indnatts = 1
             AND pg_get_indexdef(indexrelid, 1, false) = 'node_id'
             AND pg_get_expr(indpred, indrelid) = '(status = ''LEASED''::text)'
         FROM pg_index
         WHERE indexrelid = 'nodes_leased_by_id'::regclass AND indrelid = 'nodes'::regclass",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(valid, "expected a partial index on leased node IDs only");

    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(schema)));
    for (now, expected) in [(1234.0, 0), (1234.5, 1), (1235.0, 0)] {
        let report = repo.reclaim_if_leader(now).await.unwrap();
        assert!(report.acquired_lock);
        assert_eq!(report.expired_nodes, expected);
    }
    let leased: Vec<String> =
        sqlx::query_scalar("SELECT node_id FROM nodes WHERE status = 'LEASED'")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(leased, ["repair_node"]);
}

pub(super) async fn run_task_pause_reason_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    let mut pre_0039 = bundle.clone();
    pre_0039.migrations.retain(|m| m.version <= 38);
    apply_schema_migrations(&pool, &pre_0039, 100.0)
        .await
        .expect("apply migrations <= 38");

    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,tags,dispatch_enabled) \
         VALUES('paused_task','Demo.Paused','True','[]','lean','[\"number-theory\", \"goldbach:catalogue-paused\"]',1), \
               ('active_task','Demo.Active','True','[]','lean','[\"number-theory\"]',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let upgraded = apply_schema_migrations(&pool, bundle, 101.0)
        .await
        .expect("upgrade through migration 0039");
    assert_eq!(upgraded.applied_versions, versions_after(bundle, 38));

    let paused: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'paused_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(paused.0, 0);
    assert_eq!(paused.1.as_deref(), Some("catalogue_paused"));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&paused.2).unwrap(),
        vec!["number-theory"]
    );

    let active: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'active_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active.0, 1);
    assert_eq!(active.1, None);
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&active.2).unwrap(),
        vec!["number-theory"]
    );

    // Re-running migration application and the 0039 SQL directly must both be idempotent.
    let rerun = apply_schema_migrations(&pool, bundle, 102.0)
        .await
        .expect("idempotent second migrate");
    assert!(rerun.applied_versions.is_empty());
    let sql_0039 = bundle
        .migrations
        .iter()
        .find(|m| m.version == 39)
        .expect("migration 39 present")
        .sql
        .as_str();
    sqlx::raw_sql(sql_0039)
        .execute(pool.pool())
        .await
        .expect("migration 0039 SQL is idempotent");

    let paused_after: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'paused_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(paused_after, paused);
    let active_after: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'active_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_after, active);

    pool.close().await;
}
