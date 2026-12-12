use pm_data::{
    goldbach_sync::{priority_tasks, Checkpoint},
    DataError, PgPoolConfig, PgPoolHandle,
};
use pm_domain::goldbach_sync::{Decision, Source, Tier, Update};
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
async fn independent_sync_checkpoints_and_priority_selection() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_sync_{}_{}",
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
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let db = pool.pool();
    sqlx::raw_sql(r#"
        INSERT INTO runtime_settings(name,value,version) VALUES
          ('goldbach_sync_state','{"retry_after":99999}',8),
          ('goldbach_host_sync_state','{"schema_version":1,"priority_checks":4,"last_full_sync_at":4000.0}',2);
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority)
          SELECT 'L-'||id,'Synthetic','fixture','[]','lean',p FROM (VALUES
            ('leased',10),('exp',10),('focus',10),('grace',10),('high',60),('edge',50),('low',49)) AS sample(id,p);
        INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_expires_at)
          SELECT task_id,task_id,'fixture','[]',CASE WHEN task_id='L-leased' THEN 'LEASED' ELSE 'OPEN' END,8600 FROM tasks;
        INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES('L-exp',1,8,32);
        INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,operations,minutes,token_budget,status,expires_at,created_at)
          VALUES('L-exp','L-exp',1,'identify','operator','fixture','[]',30,8000,'LEASED',8600,1);
        INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at) VALUES
          ('L-focus','fixture','host','goldbach_focus_selected','fixture','synthetic',1),
          ('L-grace','fixture','host','goldbach_grace_period','fixture','synthetic',1);
    "#).execute(db).await.unwrap();
    let mut read = pool.begin_read_only().await.unwrap();
    let rows = priority_tasks(&mut read, 5000., 20).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.task_id.as_str()).collect::<Vec<_>>(),
        ["L-exp", "L-leased", "L-focus", "L-high", "L-edge", "L-grace"]
    );
    assert!(
        rows[0].research_enabled && rows[0].leased_explorations == 1 && rows[1].leased_nodes == 1
    );
    assert_eq!(
        priority_tasks(&mut read, 5000., 2).await.unwrap(),
        rows[..2]
    );
    assert_eq!(
        priority_tasks(&mut read, 8600., 20).await.unwrap(),
        rows[2..]
    );
    read.commit().await.unwrap();
    let mut one = pool.begin_read_write().await.unwrap();
    let mut two = pool.begin_read_write().await.unwrap();
    let first = Checkpoint::load(&mut one, Source::Host).await.unwrap();
    let stale = Checkpoint::load(&mut two, Source::Host).await.unwrap();
    let finish = Update::Finished {
        tier: Tier::Priority,
        at: 5000.,
        checked: 6,
        grace_pauses: 0,
        retirements: 0,
    };
    sqlx::query("UPDATE tasks SET priority=99 WHERE task_id='L-low'")
        .execute(&mut *two)
        .await
        .unwrap();
    let next = first.commit(one, finish).await.unwrap();
    assert_eq!(next.version(), 3);
    assert!(matches!(
        stale.commit(two, finish).await,
        Err(DataError::Conflict(_))
    ));
    let mut tx = pool.begin_read_write().await.unwrap();
    let gateway = Checkpoint::load(&mut tx, Source::Gateway).await.unwrap();
    gateway
        .commit(tx, Update::RateLimited { until: 6000. })
        .await
        .unwrap();
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut tx = pool.begin_read_only().await.unwrap();
    let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
    assert_eq!(host.progress().priority_checks, 10);
    assert_eq!(
        host.progress().due(5001., 300., 15.),
        Decision::Run(Tier::Full)
    );
    assert_eq!(
        Checkpoint::load(&mut tx, Source::Gateway)
            .await
            .unwrap()
            .progress()
            .due(5001., 300., 15.),
        Decision::Deferred(6000.)
    );
    assert_eq!(priority_tasks(&mut tx, 5001., 20).await.unwrap(), rows);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT version FROM runtime_settings WHERE name='goldbach_sync_state'"
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap(),
        8
    );
    tx.commit().await.unwrap();
}
