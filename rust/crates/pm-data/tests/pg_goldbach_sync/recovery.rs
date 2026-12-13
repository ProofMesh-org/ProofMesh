//! Alternate the native full and priority paths against simulated public replies.
use super::isolated_schema;
use pm_data::{
    goldbach_sync::{
        catalogue::{Plan, Scan},
        priority::Batch,
        Checkpoint,
    },
    PgPoolConfig, PgPoolHandle,
};
use pm_domain::goldbach_sync::{Decision, Detail, Source, Tier, Update};
use serde_json::{json, Value};

const TARGET: &str = "L-target";

pub(super) async fn setup(config: &PgPoolConfig) -> PgPoolHandle {
    let pool = PgPoolHandle::connect(config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority)
        VALUES ('L-target','Synthetic','fixture','[]','lean',60),
               ('L-idle','Synthetic','fixture','[]','lean',10);
        INSERT INTO nodes(node_id,task_id,statement,imports,status)
        SELECT task_id,task_id,'fixture','[]','OPEN' FROM tasks;",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pool
}

fn detail(id: &str, mut fields: Value) -> Detail {
    fields["id"] = json!(id);
    fields["module"] = json!("Synthetic");
    fields["statement"] = json!("fixture");
    Detail::parse(id, &fields).unwrap()
}

async fn full(pool: &PgPoolHandle, now: f64, mut entry: Value) -> Plan {
    entry["id"] = json!(TARGET);
    entry["proved"] = json!(false);
    let catalogue = json!({"gaps":[entry,{"id":"L-idle","proved":false}]});
    let plan = Scan::start(pool, now)
        .await
        .unwrap()
        .plan(pool, &catalogue)
        .await
        .unwrap();
    // A steady-state idle task must never trigger a detail fetch.
    assert_eq!(plan.ids().collect::<Vec<_>>(), [TARGET]);
    plan
}

async fn priority(pool: &PgPoolHandle, now: f64, fields: Value) -> Checkpoint {
    let batch = Batch::plan(pool, now, 20).await.unwrap();
    assert_eq!(batch.ids(), [TARGET]);
    batch
        .apply(pool, vec![detail(TARGET, fields)], now)
        .await
        .unwrap()
}

async fn assert_task(pool: &PgPoolHandle, status: &str, notes: &[&str]) {
    let actual: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id=$1")
        .bind(TARGET)
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(actual, status);
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM task_notes WHERE task_id=$1 ORDER BY note_id")
            .bind(TARGET)
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(kinds, notes);
}

#[tokio::test]
async fn terminal_verdict_survives_alternating_tiers_until_confirmed_withdrawal() {
    for verdict in [
        json!({"refutation":true}),
        json!({"resolved":true}),
        json!({"status":" CLOSED "}),
    ] {
        isolated_schema(|config| async move {
            let pool = setup(&config).await;
            let mut reply = verdict.clone();
            reply["proved"] = json!(false);
            let retired = if verdict.get("status").is_some() {
                full(&pool, 6000., verdict)
                    .await
                    .apply(&pool, vec![detail(TARGET, reply.clone())], 6000.)
                    .await
                    .unwrap()
            } else {
                priority(&pool, 6000., reply.clone()).await
            };
            assert_eq!(retired.progress().fast_retirements, 1);
            pool.close().await;
            let pool = PgPoolHandle::connect(&config).await.unwrap();
            let history = &["goldbach_retired_from"];
            for now in [6300., 6600.] {
                full(&pool, now, json!({}))
                    .await
                    .apply(&pool, vec![detail(TARGET, reply.clone())], now)
                    .await
                    .unwrap();
                let batch = Batch::plan(&pool, now + 15., 20).await.unwrap();
                assert!(batch.ids().is_empty());
                let checkpoint = batch.apply(&pool, vec![], now + 15.).await.unwrap();
                assert_eq!(checkpoint.progress().fast_retirements, 1);
                assert_task(&pool, "GOLDBACH_PROVED", history).await;
            }
            let mut changed = detail(TARGET, json!({"proved":false}));
            changed.statement = "changed".into();
            // A mismatched contract and a missing response both reject the batch.
            for details in [vec![changed], vec![]] {
                assert!(full(&pool, 6900., json!({}))
                    .await
                    .apply(&pool, details, 6900.)
                    .await
                    .is_err());
                assert_task(&pool, "GOLDBACH_PROVED", history).await;
            }
            let unknown = detail(TARGET, json!({"proved":false,"status":"unknown"}));
            full(&pool, 6900., json!({}))
                .await
                .apply(&pool, vec![unknown], 6900.)
                .await
                .unwrap();
            assert_task(&pool, "GOLDBACH_PROVED", history).await;
            let grace = detail(TARGET, json!({"proved":false,"grace_period":true}));
            full(&pool, 7000., json!({}))
                .await
                .apply(&pool, vec![grace], 7000.)
                .await
                .unwrap();
            assert_task(
                &pool,
                "GOLDBACH_STANDBY",
                &[
                    "goldbach_retired_from",
                    "goldbach_reopened",
                    "goldbach_grace_period",
                    "goldbach_focus_paused",
                ],
            )
            .await;
            let legacy_open = detail(TARGET, json!({"proved":false}));
            full(&pool, 7200., json!({}))
                .await
                .apply(&pool, vec![legacy_open], 7200.)
                .await
                .unwrap();
            assert_task(
                &pool,
                "ACTIVE",
                &["goldbach_retired_from", "goldbach_reopened"],
            )
            .await;
        })
        .await;
    }
}

#[tokio::test]
async fn full_sync_recovers_duplicate_retirement_history() {
    for prior in [Some("GOLDBACH_STANDBY"), None] {
        isolated_schema(|config| recover_history(config, prior)).await;
    }
}

async fn recover_history(config: PgPoolConfig, prior: Option<&str>) {
    let pool = setup(&config).await;
    sqlx::query("UPDATE tasks SET status='GOLDBACH_PROVED' WHERE task_id=$1")
        .bind(TARGET)
        .execute(pool.pool())
        .await
        .unwrap();
    for (kind, content) in [
        ("goldbach_retired_from", prior),
        ("goldbach_retired_from", Some("GOLDBACH_PROVED")),
        (
            "goldbach_reopened",
            Some("Goldbach withdrew the proved verdict."),
        ),
    ] {
        if let Some(content) = content {
            sqlx::query("INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
                        VALUES($1,'host','host',$2,'authoritative',$3,1)").bind(TARGET).bind(kind).bind(content).execute(pool.pool()).await.unwrap();
        }
    }
    let open = detail(TARGET, json!({"status":"open","proved":false}));
    full(&pool, 6000., json!({}))
        .await
        .apply(&pool, vec![open], 6000.)
        .await
        .unwrap();
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    // A second scan must see the repair and skip both steady-state tasks.
    let catalogue = json!({"gaps":[{"id":TARGET,"proved":false},{"id":"L-idle","proved":false}]});
    let next = Scan::start(&pool, 6300.)
        .await
        .unwrap()
        .plan(&pool, &catalogue)
        .await
        .unwrap();
    assert!(next.ids().next().is_none());
    let committed = next.apply(&pool, vec![], 6300.).await.unwrap();
    assert_eq!(committed.progress().full_sync_runs, 2);
    let mut notes = vec![
        "goldbach_retired_from",
        "goldbach_reopened",
        "goldbach_reopened",
    ];
    if prior.is_some() {
        notes.insert(0, "goldbach_retired_from");
    }
    assert_task(&pool, prior.unwrap_or("ACTIVE"), &notes).await;
}

const PAUSED_NOTES: &[&str] = &[
    "goldbach_created",
    "goldbach_grace_period",
    "goldbach_focus_paused",
];

async fn focus_task(pool: &PgPoolHandle) {
    sqlx::raw_sql("INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES('L-target',0,8,32);
        INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
        VALUES('L-target','host','host','goldbach_created','authoritative','fixture',1);")
        .execute(pool.pool()).await.unwrap();
}

#[tokio::test]
async fn alternating_tiers_preserve_paused_focus_and_leased_node() {
    for pause in [
        json!({"grace_period":true}),
        json!({"status":"answer_review"}),
        json!({"claims_closed":true}),
    ] {
        isolated_schema(|config| preserve_focus(config, pause)).await;
    }
}

async fn preserve_focus(config: PgPoolConfig, mut pause: Value) {
    let pool = setup(&config).await;
    focus_task(&pool).await;
    // Start at the local state after selection. No official checkout is involved.
    sqlx::raw_sql("UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=9600 WHERE task_id='L-target';
                UPDATE tasks SET priority=10 WHERE task_id='L-target';
                INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
                VALUES('L-target','host','host','goldbach_focus_selected','authoritative','fixture',6000);")
                .execute(pool.pool()).await.unwrap();
    pause["proved"] = json!(false);
    let catalogue = if pause["claims_closed"] == true {
        full(&pool, 6015., pause.clone())
            .await
            .apply(&pool, vec![detail(TARGET, pause.clone())], 6015.)
            .await
            .unwrap();
        pause.clone()
    } else {
        priority(&pool, 6015., pause.clone()).await;
        json!({})
    };
    assert_task(&pool, "GOLDBACH_STANDBY", PAUSED_NOTES).await;
    for now in [6300., 6600.] {
        full(&pool, now, catalogue.clone())
            .await
            .apply(&pool, vec![detail(TARGET, pause.clone())], now)
            .await
            .unwrap();
        let checkpoint = priority(&pool, now + 15., pause.clone()).await;
        assert_eq!(
            checkpoint.progress().grace_period_pauses,
            u64::from(pause["claims_closed"] != true)
        );
        assert_task(&pool, "GOLDBACH_STANDBY", PAUSED_NOTES).await;
    }
    assert!(full(&pool, 6900., catalogue)
        .await
        .apply(&pool, vec![], 6900.)
        .await
        .is_err());
    priority(&pool, 6915., json!({})).await;
    assert_task(&pool, "GOLDBACH_STANDBY", PAUSED_NOTES).await;
    let lease: (String, String, f64) =
        sqlx::query_as("SELECT status,claimed_by,lease_expires_at FROM nodes WHERE task_id=$1")
            .bind(TARGET)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(lease, ("LEASED".into(), "alice".into(), 9600.));
    let open = detail(TARGET, json!({"proved":false,"status":"open"}));
    full(&pool, 7200., json!({}))
        .await
        .apply(&pool, vec![open], 7200.)
        .await
        .unwrap();
    assert_task(&pool, "ACTIVE", &["goldbach_created"]).await;
}

#[tokio::test]
async fn disabled_focus_blocks_both_tiers_until_policy_reenabled() {
    isolated_schema(disabled_focus).await;
}

async fn disabled_focus(config: PgPoolConfig) {
    let pool = setup(&config).await;
    focus_task(&pool).await;
    sqlx::raw_sql(r#"INSERT INTO runtime_settings(name,value,version) VALUES('policy','{"enabled":false}',1);
            UPDATE tasks SET priority=60;
            UPDATE exploration_settings SET enabled=1;
            INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,operations,minutes,token_budget,status,created_at)
            VALUES('L-target','L-target',1,'identify','operator','goldbach-gateway:auto','[]',30,8000,'OPEN',1);"#)
            .execute(pool.pool()).await.unwrap();
    let batch = Batch::plan(&pool, 6000., 20).await.unwrap();
    let result = batch
        .apply(
            &pool,
            vec![
                detail(TARGET, json!({"proved":false,"status":"grace_period"})),
                detail("L-idle", json!({"proved":true,"status":"proved"})),
            ],
            6000.,
        )
        .await
        .unwrap();
    assert_eq!(result.progress().fast_retirements, 1);
    assert_eq!(result.progress().grace_period_pauses, 1);
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let catalogue = json!({"gaps":[{"id":TARGET,"proved":false},{"id":"L-idle","proved":true}]});
    let plan = Scan::start(&pool, 6300.)
        .await
        .unwrap()
        .plan(&pool, &catalogue)
        .await
        .unwrap();
    assert_eq!(plan.ids().collect::<Vec<_>>(), [TARGET]);
    let open = json!({"proved":false,"status":"open"});
    plan.apply(&pool, vec![detail(TARGET, open.clone())], 6300.)
        .await
        .unwrap();
    assert_task(&pool, "GOLDBACH_STANDBY", PAUSED_NOTES).await;
    priority(&pool, 6315., open.clone()).await;
    assert_task(&pool, "GOLDBACH_STANDBY", PAUSED_NOTES).await;
    let exploration = || {
        sqlx::query_scalar::<_, String>("SELECT status FROM explorations WHERE task_id='L-target'")
            .fetch_one(pool.pool())
    };
    assert_eq!(exploration().await.unwrap(), "FOCUS_PAUSED");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM tasks WHERE task_id='L-idle'")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        "GOLDBACH_PROVED"
    );
    sqlx::query(r#"UPDATE runtime_settings SET value='{"enabled":true}',version=version+1 WHERE name='policy'"#).execute(pool.pool()).await.unwrap();
    priority(&pool, 6330., open).await;
    assert_task(&pool, "ACTIVE", &["goldbach_created"]).await;
    assert_eq!(exploration().await.unwrap(), "OPEN");
}

#[tokio::test]
async fn concurrent_retirement_commits_one_prior_status() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let other = PgPoolHandle::connect(&config).await.unwrap();
        let first = Batch::plan(&pool, 6000., 20).await.unwrap();
        let second = full(&other, 6000., json!({"status":"closed"})).await;
        let solved = || vec![detail(TARGET, json!({"proved":true}))];
        let (a, b) = tokio::join!(
            first.apply(&pool, solved(), 6000.),
            second.apply(&other, solved(), 6000.)
        );
        let (winner, loser) = if a.is_ok() { (a, b) } else { (b, a) };
        assert_eq!(winner.unwrap().progress().fast_retirements, 1);
        assert!(matches!(loser, Err(pm_data::DataError::Conflict(_))));
        assert_task(&pool, "GOLDBACH_PROVED", &["goldbach_retired_from"]).await;
        let prior: String = sqlx::query_scalar(
            "SELECT content FROM task_notes WHERE task_id=$1 AND kind='goldbach_retired_from'",
        )
        .bind(TARGET)
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(prior, "ACTIVE");
    })
    .await;
}

pub(super) async fn record(pool: &PgPoolHandle, source: Source, update: Update) {
    let mut tx = pool.begin_read_write().await.unwrap();
    Checkpoint::load(&mut tx, source)
        .await
        .unwrap()
        .commit(tx, update)
        .await
        .unwrap();
}

#[tokio::test]
async fn gateway_interval_and_host_backoff_survive_reconnect_independently() {
    isolated_schema(independent_intervals).await;
}

async fn independent_intervals(config: PgPoolConfig) {
    let pool = setup(&config).await;
    sqlx::query(r#"INSERT INTO runtime_settings(name,value,version) VALUES('goldbach_sync_state','{"retry_after":99999}',8)"#)
        .execute(pool.pool()).await.unwrap();
    let finished = |tier, at| Update::Finished {
        tier,
        at,
        checked: 0,
        grace_pauses: 0,
        retirements: 0,
    };
    record(&pool, Source::Host, finished(Tier::Full, 5600.)).await;
    record(&pool, Source::Host, finished(Tier::Priority, 5620.)).await;
    record(&pool, Source::Host, Update::RateLimited { until: 6700. }).await;
    record(&pool, Source::Gateway, finished(Tier::Full, 6000.)).await;
    record(&pool, Source::Gateway, finished(Tier::Priority, 6005.)).await;
    record(&pool, Source::Gateway, Update::RateLimited { until: 6600. }).await;
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut tx = pool.begin_read_write().await.unwrap();
    let gateway = Checkpoint::load(&mut tx, Source::Gateway).await.unwrap();
    assert_eq!(
        gateway.progress().due(6010., 7200., 3600.),
        Decision::Deferred(6600.)
    );
    gateway
        .commit(tx, finished(Tier::Full, 6600.))
        .await
        .unwrap();
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut tx = pool.begin_read_only().await.unwrap();
    let gateway = Checkpoint::load(&mut tx, Source::Gateway).await.unwrap();
    let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
    assert_eq!(host.progress().last_full_sync_at, 5600.);
    assert_eq!(host.progress().last_priority_sync_at, 5620.);
    assert_eq!(
        host.progress().due(6601., 300., 15.),
        Decision::Deferred(6700.)
    );
    assert_eq!(gateway.progress().last_full_sync_at, 6600.);
    assert_eq!(gateway.progress().last_priority_sync_at, 6005.);
    assert_eq!(gateway.progress().retry_after, 0.);
    assert_eq!(gateway.progress().due(9604., 7200., 3600.), Decision::Idle);
    assert_eq!(
        gateway.progress().due(9605., 7200., 3600.),
        Decision::Run(Tier::Priority)
    );
    let legacy: (String, i64) = sqlx::query_as(
        "SELECT value,version FROM runtime_settings WHERE name='goldbach_sync_state'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(legacy, (r#"{"retry_after":99999}"#.into(), 8));
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn retirement_waits_for_task_row_and_rechecks_winner() {
    for commit in [true, false] {
        isolated_schema(|config| competing_retirement(config, commit)).await;
    }
}

async fn competing_retirement(mut config: PgPoolConfig, commit: bool) {
    use std::time::Duration;
    let pool = setup(&config).await;
    // Pin the retry to one backend so we can identify the exact waiter.
    config.max_connections = 1;
    config.statement_timeout = Some(Duration::from_secs(10));
    let retry = PgPoolHandle::connect(&config).await.unwrap();
    let batch = Batch::plan(&retry, 6000., 20).await.unwrap();
    assert_eq!(batch.ids(), [TARGET]);
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(retry.pool())
        .await
        .unwrap();

    // Simulate a legacy writer outside the native scheduler's advisory lock.
    // Its only competing write is the task row, never the nodes or checkpoint.
    let mut writer = pool.begin_read_write().await.unwrap();
    let retired = sqlx::query(
        "UPDATE tasks SET status='GOLDBACH_PROVED' WHERE task_id=$1 AND status='ACTIVE'",
    )
    .bind(TARGET)
    .execute(&mut *writer)
    .await
    .unwrap();
    assert_eq!(retired.rows_affected(), 1);
    sqlx::query("INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
        VALUES($1,'host','host','goldbach_retired_from','authoritative','ACTIVE',5999)")
        .bind(TARGET).execute(&mut *writer).await.unwrap();
    let pending = batch.apply(&retry, vec![detail(TARGET, json!({"proved":true}))], 6000.);
    tokio::pin!(pending);
    let blocked = async {
        loop {
            let waits_for_writer: bool =
                sqlx::query_scalar("SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))")
                    .bind(pid)
                    .fetch_one(&mut *writer)
                    .await
                    .unwrap();
            if waits_for_writer {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = &mut pending => panic!("retirement bypassed the task row lock: {result:?}"),
        observed = tokio::time::timeout(Duration::from_secs(5), blocked) => {
            observed.expect("retry never waited for the task writer");
        }
    }
    if commit {
        writer.commit().await.unwrap();
    } else {
        writer.rollback().await.unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    // The retry must retire exactly when the competing transaction rolled back.
    assert_eq!(result.progress().fast_retirements, u64::from(!commit));
    assert_eq!(result.progress().priority_checks, 1);
    assert_task(&pool, "GOLDBACH_PROVED", &["goldbach_retired_from"]).await;
    let note: (String, f64) = sqlx::query_as(
        "SELECT content,created_at FROM task_notes WHERE task_id=$1 AND kind='goldbach_retired_from'",
    )
        .bind(TARGET).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(note, ("ACTIVE".into(), if commit { 5999. } else { 6000. }));
}

#[tokio::test]
async fn priority_pause_retire_reopen_and_backoff_survive_restart() {
    isolated_schema(priority_recovery).await;
}

async fn priority_recovery(config: PgPoolConfig) {
    let pool = setup(&config).await;
    sqlx::raw_sql(
        "UPDATE tasks SET priority=10;
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority)
            VALUES('L-solved','Synthetic','fixture','[]','lean',10);
        INSERT INTO nodes(node_id,task_id,statement,imports,status)
            VALUES('L-solved','L-solved','fixture','[]','OPEN');
        UPDATE nodes SET status='LEASED',claimed_by='alice',lease_expires_at=9600
            WHERE task_id IN ('L-target','L-solved');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let batch = Batch::plan(&pool, 6000., 20).await.unwrap();
    assert_eq!(batch.ids(), ["L-solved", TARGET]);
    let result = batch
        .apply(
            &pool,
            vec![
                detail(
                    TARGET,
                    json!({"proved":false,"grace_period":true,"status":"grace_period"}),
                ),
                detail("L-solved", json!({"proved":true,"status":"proved"})),
            ],
            6000.,
        )
        .await
        .unwrap();
    assert_eq!(result.progress().priority_checks, 2);
    assert_eq!(result.progress().grace_period_pauses, 1);
    assert_eq!(result.progress().fast_retirements, 1);
    assert_task(
        &pool,
        "GOLDBACH_STANDBY",
        &["goldbach_grace_period", "goldbach_focus_paused"],
    )
    .await;
    let statuses:Vec<(String,String,String)>=sqlx::query_as(
        "SELECT t.task_id,t.status,n.status FROM tasks t JOIN nodes n USING(task_id) ORDER BY t.task_id",
    ).fetch_all(pool.pool()).await.unwrap();
    assert_eq!(
        statuses,
        [
            ("L-idle".into(), "ACTIVE".into(), "OPEN".into()),
            ("L-solved".into(), "GOLDBACH_PROVED".into(), "OPEN".into()),
            (TARGET.into(), "GOLDBACH_STANDBY".into(), "LEASED".into()),
        ]
    );
    let retired:Vec<String>=sqlx::query_scalar(
        "SELECT content FROM task_notes WHERE task_id='L-solved' AND kind='goldbach_retired_from' AND author_role='host'",
    ).fetch_all(pool.pool()).await.unwrap();
    assert_eq!(retired, ["ACTIVE"]);
    priority(
        &pool,
        6020.,
        json!({"proved":false,"grace_period":false,"status":"open"}),
    )
    .await;
    assert_task(&pool, "ACTIVE", &[]).await;
    let limited = Batch::plan(&pool, 6050., 20).await.unwrap();
    assert_eq!(limited.ids(), [TARGET]);
    let deferred = limited.defer(&pool, 6600.).await.unwrap();
    assert_eq!(deferred.progress().retry_after, 6600.);
    pool.close().await;

    let pool = PgPoolHandle::connect(&config).await.unwrap();
    assert_task(&pool, "ACTIVE", &[]).await;
    assert!(matches!(
        Batch::plan(&pool, 6100., 20).await,
        Err(pm_data::DataError::Conflict(_))
    ));
    let resumed = Batch::plan(&pool, 6600., 20).await.unwrap();
    assert_eq!(resumed.ids(), [TARGET]);
    assert_eq!(resumed.checkpoint().progress(), deferred.progress());
    // Native checkpoints distinguish completed batches from deferrals.
    let progress = resumed.checkpoint().progress();
    assert_eq!(progress.priority_sync_runs, 2);
    assert_eq!(progress.rate_limit_deferrals, 1);
    assert_eq!(progress.last_priority_sync_at, 6020.);
    assert_eq!(progress.full_sync_runs, 0);
    let done = resumed
        .apply(&pool, vec![detail(TARGET, json!({"status":"open"}))], 6600.)
        .await
        .unwrap();
    assert_eq!(done.progress().priority_sync_runs, 3);
    assert_eq!(done.progress().retry_after, 0.);
}
