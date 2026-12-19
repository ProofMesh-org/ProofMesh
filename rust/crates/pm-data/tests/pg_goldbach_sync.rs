use pm_data::{
    goldbach_sync::{priority_tasks, Checkpoint},
    DataError, PgPoolConfig, PgPoolHandle,
};
use pm_domain::goldbach_sync::{Decision, Source, Tier, Update};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "pg_goldbach_sync/outbox.rs"]
mod outbox;
#[path = "pg_goldbach_sync/recovery.rs"]
mod recovery;

#[tokio::test]
async fn independent_sync_checkpoints_and_priority_selection() {
    isolated_schema(exercise).await;
}

async fn isolated_schema<F: std::future::Future<Output = ()> + 'static>(
    case: impl FnOnce(PgPoolConfig) -> F,
) {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    // Full schema migrations and DROP CASCADE each hold hundreds of PG locks.
    // Limit parallel schemas without serializing writers inside each scenario.
    static SCHEMAS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    static NEXT_SCHEMA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let _permit = SCHEMAS.acquire().await.unwrap();
    let seq = NEXT_SCHEMA.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let schema = format!(
        "pm_sync_{}_{}_{}",
        std::process::id(),
        seq,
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
    let task = local.spawn_local(case(config));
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
          VALUES('L-exp','L-exp',1,'identify','operator','goldbach-gateway:auto','[]',30,8000,'LEASED',8600,1);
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
    assert!(rows[2].focused && rows[5].grace_paused);
    assert_eq!((rows[3].priority, rows[4].priority), (60, 50));
    use std::cmp::Reverse;
    assert!(rows
        .iter()
        .map(|row| (
            Reverse(row.leased_nodes + row.leased_explorations),
            Reverse(row.focused),
            Reverse(row.priority),
            &row.task_id,
        ))
        .is_sorted());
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

    transitions(&pool, host).await;
    rotate(&config).await;
    catalogue_changes(&pool).await;
}

async fn transitions(pool: &PgPoolHandle, host: Checkpoint) {
    use pm_data::goldbach_sync::priority::reconcile;
    use pm_domain::goldbach_sync::Detail;
    use serde_json::json;
    let db = pool.pool();
    let status = |id: &str, state: &str| {
        Detail::parse(
            id,
            &json!({"id":id,"file":"lean/Synthetic.lean","statement":"fixture","status":state}),
        )
        .unwrap()
    };
    assert!(Detail::parse(
        "L-exp",
        &json!({"id":"L-other","module":"Synthetic","statement":"fixture","proved":true})
    )
    .is_none());
    assert!(Detail::parse(
        "L-exp",
        &json!({"id":"L-exp","module":"Synthetic","statement":"fixture","proved":"false"})
    )
    .is_none());
    sqlx::raw_sql("INSERT INTO runtime_settings(name,value,version) VALUES('policy','{\"enabled\":false}',1);
        INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,status,created_at)
        VALUES('L-exp',1,'synthetic','fixture','{}','QUEUED',1);
        INSERT INTO exploration_grants(credential,work_id,epoch,operator,parent_credential,handoff_until)
        SELECT 'synthetic',work_id,epoch,'fixture','parent',9000 FROM explorations WHERE task_id='L-exp';
        INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,operations,minutes,token_budget,status,expires_at,created_at)
        VALUES('L-exp','L-exp',1,'identify','operator','human','[]',30,8000,'LEASED',8600,1);").execute(db).await.unwrap();
    let mut changed = status("L-leased", "proved");
    changed.statement = "changed".into();
    assert!(matches!(
        reconcile(pool, host, vec![status("L-exp", "proved"), changed], 5100.).await,
        Err(DataError::Conflict(_))
    ));
    let mut tx = pool.begin_read_only().await.unwrap();
    let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(host.version(), 3);
    let read = |query: &'static str| sqlx::query_scalar::<_, String>(query).fetch_one(db);
    assert_eq!(
        read("SELECT status FROM explorations WHERE task_id='L-exp' AND planner_agent='goldbach-gateway:auto'")
            .await
            .unwrap(),
        "LEASED"
    );
    let host = reconcile(
        pool,
        host,
        vec![
            status("L-exp", "grace_period"),
            status("L-leased", "answer_review"),
        ],
        5200.,
    )
    .await
    .unwrap();
    assert_eq!(host.progress().grace_period_pauses, 2);
    assert_eq!(
        read("SELECT status FROM explorations WHERE task_id='L-exp' AND planner_agent='goldbach-gateway:auto'")
            .await
            .unwrap(),
        "FOCUS_PAUSED"
    );
    assert_eq!(
        read("SELECT status FROM explorations WHERE task_id='L-exp' AND planner_agent='human'")
            .await
            .unwrap(),
        "LEASED"
    );
    assert_eq!(
        read("SELECT status FROM nodes WHERE task_id='L-leased'")
            .await
            .unwrap(),
        "LEASED"
    );
    assert_eq!(
        sqlx::query_scalar::<_, f64>("SELECT handoff_until FROM exploration_grants")
            .fetch_one(db)
            .await
            .unwrap(),
        5500.
    );
    let host = reconcile(
        pool,
        host,
        vec![status("L-exp", "open"), status("L-leased", "answer_review")],
        5220.,
    )
    .await
    .unwrap();
    assert_eq!(host.progress().grace_period_pauses, 2);
    assert_eq!(
        read("SELECT status FROM tasks WHERE task_id='L-exp'")
            .await
            .unwrap(),
        "GOLDBACH_STANDBY"
    );
    sqlx::query("UPDATE runtime_settings SET value='{}',version=version+1 WHERE name='policy'")
        .execute(db)
        .await
        .unwrap();
    let host = reconcile(
        pool,
        host,
        vec![status("L-exp", "open"), status("L-leased", "unknown")],
        5240.,
    )
    .await
    .unwrap();
    assert_eq!(
        read("SELECT status FROM explorations WHERE task_id='L-exp' AND planner_agent='goldbach-gateway:auto'")
            .await
            .unwrap(),
        "OPEN"
    );
    assert_eq!(
        read("SELECT status FROM tasks WHERE task_id='L-leased'")
            .await
            .unwrap(),
        "GOLDBACH_STANDBY"
    );
    // Hold the same node lock as force_release_node. While retirement waits,
    // the Planner must still be able to check both tasks without a lock cycle.
    let mut planner = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE node_id='L-leased' FOR UPDATE")
        .execute(&mut *planner)
        .await
        .unwrap();
    let solved = || vec![status("L-exp", "proved"), status("L-leased", "resolved")];
    let retirement = reconcile(pool, host, solved(), 5260.);
    tokio::pin!(retirement);
    let waiting = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *planner)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = &mut retirement => panic!("retirement bypassed Planner lock: {:?}", result.err()),
        result = tokio::time::timeout(std::time::Duration::from_secs(4), waiting) => {
            result.expect("retirement did not wait for the node");
        }
    }
    sqlx::query("SELECT 1 FROM tasks WHERE task_id IN ('L-exp','L-leased') ORDER BY task_id FOR SHARE NOWAIT")
        .execute(&mut *planner)
        .await
        .expect("retirement locked a task before all nodes");
    planner.commit().await.unwrap();
    let host = retirement.await.unwrap();
    assert_eq!(host.progress().fast_retirements, 2);
    let host = reconcile(pool, host, solved(), 5280.).await.unwrap();
    assert_eq!(host.progress().fast_retirements, 2);
    assert_eq!(
        read("SELECT status FROM nodes WHERE task_id='L-leased'")
            .await
            .unwrap(),
        "OPEN"
    );
    assert_eq!(
        read("SELECT status FROM explorations WHERE task_id='L-exp' AND planner_agent='goldbach-gateway:auto'")
            .await
            .unwrap(),
        "GOLDBACH_PROVED"
    );
    assert_eq!(
        read("SELECT status FROM certificate_jobs WHERE task_id='L-exp'")
            .await
            .unwrap(),
        "FAILED"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM exploration_events WHERE kind='stopped'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM task_notes WHERE kind='goldbach_retired_from'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        2
    );
}

async fn rotate(config: &PgPoolConfig) {
    use pm_data::goldbach_sync::priority::Batch;
    use pm_domain::goldbach_sync::Detail;
    use serde_json::json;
    let pool = PgPoolHandle::connect(config).await.unwrap();
    let plan = Batch::plan(&pool, 6000., 2).await.unwrap();
    let first = plan.ids().to_vec();
    assert!(plan.apply(&pool, Vec::new(), 6000.).await.is_err());
    let retry = Batch::plan(&pool, 6000., 2).await.unwrap();
    assert_eq!(retry.ids(), first);
    retry.defer(&pool, 6100.).await.unwrap();
    assert!(Batch::plan(&pool, 6099., 2).await.is_err());
    let mut seen = std::collections::BTreeSet::new();
    for round in 0..3 {
        let fresh = PgPoolHandle::connect(config).await.unwrap();
        let at = 6100. + f64::from(round) * 15.;
        let batch = Batch::plan(&fresh, at, 2).await.unwrap();
        assert_eq!(batch.ids()[0], "L-focus");
        if round == 0 {
            assert_eq!(batch.ids(), first);
        }
        seen.insert(batch.ids()[1].clone());
        let details = batch
            .ids()
            .iter()
            .map(|id| {
                Detail::parse(
                    id,
                    &json!({"id":id,"module":"Synthetic","statement":"fixture"}),
                )
                .unwrap()
            })
            .collect();
        batch.apply(&fresh, details, at).await.unwrap();
        fresh.close().await;
    }
    assert_eq!(seen.len(), 3);
}

async fn catalogue_changes(pool: &PgPoolHandle) {
    use pm_data::goldbach_sync::catalogue::Scan;
    use pm_domain::goldbach_sync::Detail;
    use serde_json::json;
    let db = pool.pool();
    sqlx::raw_sql("INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at) VALUES
        ('L-exp','host','host','goldbach_retired_from','authoritative','GOLDBACH_PROVED',6100),
        ('L-leased','host','host','goldbach_created','authoritative','fixture',6100),
        ('L-leased','host','host','goldbach_focus_selected','authoritative','stale selection',6101);
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source)
        VALUES('L-legacy','Synthetic','fixture','[]','lean','GOLDBACH_PROVED','merged');").execute(db).await.unwrap();
    let scan = || Scan::start(pool, 7000.);
    let catalogue = json!({"gaps":[{"id":"L-exp","proved":false},{"id":"L-leased","proved":false},
        {"id":"L-legacy","proved":false},{"id":"L-low","proved":false},{"id":"L-missing","proved":false}]});
    let detail = |id: &str, state: &str| {
        Detail::parse(
            id,
            &json!({"id":id,"module":"Synthetic","statement":"fixture","status":state}),
        )
        .unwrap()
    };
    for gaps in [
        json!([{"id":"L-low","proved":"false"}]),
        json!([{"id":"L-low","proved":true},{"id":"L-low","proved":false}]),
    ] {
        assert!(scan()
            .await
            .unwrap()
            .plan(pool, &json!({"gaps":gaps}))
            .await
            .is_err());
    }
    let retry = || async { scan().await.unwrap().plan(pool, &catalogue).await.unwrap() };
    let batch = retry().await;
    assert_eq!(
        batch.ids().collect::<Vec<_>>(),
        ["L-exp", "L-leased", "L-legacy"]
    );
    assert_eq!(batch.missing(), ["L-missing"]);
    assert!(batch
        .apply(pool, vec![detail("L-exp", "open")], 7000.)
        .await
        .is_err());
    let details = || {
        vec![
            detail("L-exp", "grace_period"),
            detail("L-leased", "open"),
            detail("L-legacy", "open"),
        ]
    };
    let mut bad = details();
    bad[2].statement = "changed".into();
    assert!(retry().await.apply(pool, bad, 7000.).await.is_err());
    let statuses = || {
        sqlx::query_scalar::<_,String>("SELECT status FROM tasks WHERE task_id IN ('L-exp','L-leased','L-legacy') ORDER BY task_id").fetch_all(db)
    };
    assert_eq!(statuses().await.unwrap(), ["GOLDBACH_PROVED"; 3]);
    let stale = retry().await;
    let committed = retry().await.apply(pool, details(), 7000.).await.unwrap();
    assert_eq!(committed.progress().last_full_sync_at, 7000.);
    assert_eq!(committed.progress().last_priority_sync_at, 6130.);
    assert_eq!(
        statuses().await.unwrap(),
        ["GOLDBACH_STANDBY", "GOLDBACH_STANDBY", "MERGED"]
    );
    assert!(stale.apply(pool, details(), 7001.).await.is_err());
    let next = retry().await;
    assert_eq!(next.ids().collect::<Vec<_>>(), ["L-exp"]);
    next.apply(pool, vec![detail("L-exp", "open")], 7200.)
        .await
        .unwrap();
    assert_eq!(
        statuses().await.unwrap(),
        ["ACTIVE", "GOLDBACH_STANDBY", "MERGED"]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM task_notes WHERE kind='goldbach_reopened'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        3
    );
    // A stale catalogue cannot override a concurrent scheduler, and an empty
    // complete catalogue never implicitly retires local tasks.
    let empty = json!({"gaps":[]});
    let one = scan().await.unwrap().plan(pool, &empty).await.unwrap();
    let two = scan().await.unwrap().plan(pool, &empty).await.unwrap();
    let (a, b) = tokio::join!(
        one.apply(pool, vec![], 7250.),
        two.apply(pool, vec![], 7250.)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(
        statuses().await.unwrap(),
        ["ACTIVE", "GOLDBACH_STANDBY", "MERGED"]
    );
    let closed = json!({"gaps":[{"id":"L-exp","proved":true}]});
    let plan = scan().await.unwrap().plan(pool, &closed).await.unwrap();
    assert!(plan
        .apply(pool, vec![detail("L-exp", "open")], 7300.)
        .await
        .is_err());
    let plan = scan().await.unwrap().plan(pool, &closed).await.unwrap();
    let end = plan
        .apply(pool, vec![detail("L-exp", "resolved")], 7300.)
        .await
        .unwrap();
    assert_eq!(end.progress().fast_retirements, 3);
    assert_eq!(statuses().await.unwrap()[0], "GOLDBACH_PROVED");
}
