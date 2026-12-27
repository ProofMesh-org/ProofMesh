use super::*;

#[tokio::test]
async fn upgrade_preserves_active_member_identity_and_is_idempotent() {
    let Some(dsn) = dsn_or_skip() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_upgrade_cooldown").await;
    admin.close().await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let mut bundle = load_schema_bundle().unwrap();
    bundle.migrations.retain(|m| m.version <= 46);
    let mut previous = bundle.clone();
    previous.migrations.retain(|m| m.version <= 45);
    apply_schema_migrations(&pool, &previous, 1.).await.unwrap();
    let db = pool.pool();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_epoch,claimed_by,lease_expires_at)
         VALUES ('a','t','True','[]','LEASED',2,'team:Ada:1',1000),
                ('b','t','True','[]','LEASED',1,'Bob:1',1000),
                ('c','t','True','[]','OPEN',0,NULL,NULL);
         INSERT INTO contribution_sessions(task_id,node_id,lease_epoch,agent_id,member_key,started_at,last_activity_at)
         VALUES ('t','a',2,'team:Ada:1','team:Ada',1,1), ('t','a',1,'team:Ada:1','stale',1,1);"
    ).execute(db).await.unwrap();
    apply_schema_migrations(&pool, &bundle, 2.).await.unwrap();
    let migration = bundle.migrations.iter().find(|m| m.version == 46).unwrap();
    sqlx::raw_sql(&migration.sql).execute(db).await.unwrap();
    let rows: Vec<(Option<String>, Option<f64>, i32)> = sqlx::query_as(
        "SELECT lease_member_key,lease_released_at,lease_epoch FROM nodes ORDER BY node_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (Some("team:Ada".into()), None, 2),
            (Some("Bob".into()), None, 1),
            (None, None, 0)
        ]
    );
    pool.close().await;
    cleanup_schema(&dsn, &schema).await;
}
