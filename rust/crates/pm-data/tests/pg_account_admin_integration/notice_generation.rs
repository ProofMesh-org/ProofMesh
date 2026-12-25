use super::*;
use std::sync::{Arc, Mutex};
use tracing::instrument::WithSubscriber;

const HANDOFF_GRACE_SECONDS: f64 = 300.0;

#[derive(Clone, Default)]
struct CheckpointCapture {
    events: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl CheckpointCapture {
    fn take_events(&self) -> Vec<serde_json::Value> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

struct CheckpointVisitor {
    checkpoint_json: Option<String>,
}

impl tracing::field::Visit for CheckpointVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "checkpoint_json" {
            self.checkpoint_json = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "checkpoint_json" {
            self.checkpoint_json = Some(value.to_owned());
        }
    }
}

impl tracing::Subscriber for CheckpointCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == CHECKPOINT_TARGET
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != CHECKPOINT_TARGET {
            return;
        }
        let mut visitor = CheckpointVisitor {
            checkpoint_json: None,
        };
        event.record(&mut visitor);
        if let Some(raw) = visitor.checkpoint_json {
            let trimmed = raw.trim_matches('"');
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
                .or_else(|_| serde_json::from_str::<serde_json::Value>(trimmed))
            {
                self.events.lock().unwrap().push(parsed);
            }
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

async fn seed_leased_work(db: &sqlx::PgPool, task_id: &str, work_ids: (i64, i64)) {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ($1, 'GenMod', 'True', '[]', 'mock')",
    )
    .bind(task_id)
    .execute(db)
    .await
    .unwrap();

    for suffix in ["a", "b"] {
        let node_id = format!("{task_id}-node-{suffix}");
        let agent = format!("Agent-{suffix}");
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
             VALUES ($1, $2, 'True', '[]', 'LEASED', $3, 9000.0)",
        )
        .bind(&node_id)
        .bind(task_id)
        .bind(&agent)
        .execute(db)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO exploration_settings(task_id, max_active, draft_limit) VALUES ($1, 2, 2)",
    )
    .bind(task_id)
    .execute(db)
    .await
    .unwrap();

    for (work_id, suffix) in [(work_ids.0, "a"), (work_ids.1, "b")] {
        let node_id = format!("{task_id}-node-{suffix}");
        let cred = format!("cred-{task_id}-{suffix}");
        sqlx::query(
            "INSERT INTO explorations(work_id, task_id, node_id, version, direction, delegated_by,
                                      planner_agent, operations, minutes, token_budget, status,
                                      epoch, expires_at, created_at)
             VALUES ($1, $2, $3, 1, 'dir', 'host', 'host', '[]', 30, 1000, 'LEASED', 1, 9000.0, 1900.0)",
        )
        .bind(work_id)
        .bind(task_id)
        .bind(&node_id)
        .execute(db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO exploration_grants(credential, work_id, epoch, operator, parent_credential, handoff_until)
             VALUES ($1, $2, 1, 'op', 'parent-cred', 9500.0)",
        )
        .bind(&cred)
        .bind(work_id)
        .execute(db)
        .await
        .unwrap();
    }
}

async fn wait_for_blocked_pid(db: &sqlx::PgPool, holder_pid: i32) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid))
                 LIMIT 1",
            )
            .bind(holder_pid)
            .fetch_optional(db)
            .await
            .unwrap()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("timed out waiting for transaction to block on holder_pid")
}

/// #411 §3.1d: concurrent schedule-changing `publish_global_notice` calls (`pause` vs `normal`)
/// must serialize cleanly via the schedule-generation advisory lock with zero deadlock, keeping
/// `exploration_grants -> explorations (work_id ASC) -> nodes (node_id ASC)` lock ordering and
/// never allowing an older `pause` generation to retroactively truncate leases after a newer
/// `normal` generation commits.
#[tokio::test]
async fn postgres_publish_global_notice_serializes_concurrent_schedule_generations() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping schedule generation serialization test (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_notice_gen").await;
    let config = PgPoolConfig {
        max_connections: 10,
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };

    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let pool = PgPoolHandle::connect(&config).await.unwrap();
            let repo = PgRepositories::new(pool.clone());
            seed_leased_work(pool.pool(), "gen-task", (10, 11)).await;

            // Part 1: Verify lock ordering (`explorations` before `nodes`) and schedule-generation
            // advisory-lock serialization (`pause` vs concurrent `normal`), while `inform` stays
            // unblocked.
            let mut exp_holder = pool.pool().begin().await.unwrap();
            let exp_holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *exp_holder)
                .await
                .unwrap();
            sqlx::query("SELECT work_id FROM explorations WHERE work_id = 10 FOR UPDATE")
                .execute(&mut *exp_holder)
                .await
                .unwrap();

            let pause_repo = repo.clone();
            let pause_task = tokio::task::spawn_local(async move {
                pause_repo
                    .publish_global_notice(&PublishNoticeDbParams {
                        publisher: "admin".into(),
                        request_key: "gen-pause-1".into(),
                        body: "Short pause".into(),
                        audience: "agent".into(),
                        level: "warning".into(),
                        public: true,
                        action: "pause".into(),
                        task_id: None,
                        starts_at: Some(2000.0),
                        expires_at: None,
                        deadline: Some(2100.0),
                        now: 2000.0,
                    })
                    .await
            });

            // `pause_task` must block on `explorations` (work_id = 10) BEFORE locking `nodes`.
            let pause_pid = wait_for_blocked_pid(pool.pool(), exp_holder_pid).await;
            {
                let mut probe = pool.pool().begin().await.unwrap();
                sqlx::query("SELECT 1 FROM nodes WHERE task_id = 'gen-task' FOR UPDATE NOWAIT")
                    .execute(&mut *probe)
                    .await
                    .expect("nodes must remain lockable while publish_global_notice waits on explorations");
                sqlx::query("SELECT 1 FROM explorations WHERE work_id = 11 FOR UPDATE NOWAIT")
                    .execute(&mut *probe)
                    .await
                    .expect("work_id 11 must remain lockable while waiting on work_id 10 (ascending order)");
                probe.rollback().await.unwrap();
            }

            // A concurrent `normal` resume must block on `pause_task`'s schedule advisory lock
            // instead of overtaking and committing first.
            let normal_repo = repo.clone();
            let normal_task = tokio::task::spawn_local(async move {
                normal_repo
                    .publish_global_notice(&PublishNoticeDbParams {
                        publisher: "admin".into(),
                        request_key: "gen-normal-1".into(),
                        body: "Resume normal".into(),
                        audience: "agent".into(),
                        level: "info".into(),
                        public: true,
                        action: "normal".into(),
                        task_id: None,
                        starts_at: Some(2001.0),
                        expires_at: None,
                        deadline: None,
                        now: 2001.0,
                    })
                    .await
            });

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE locktype = 'advisory' AND NOT granted
                               AND $1 = ANY(pg_blocking_pids(pid))
                         )",
                    )
                    .bind(pause_pid)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .expect("concurrent normal schedule notice must serialize behind pause advisory lock");

            // Meanwhile, an unrelated `inform` notice must NOT block on the schedule advisory lock.
            let inform = repo
                .publish_global_notice(&PublishNoticeDbParams {
                    publisher: "admin".into(),
                    request_key: "gen-inform-1".into(),
                    body: "Heads up".into(),
                    audience: "human".into(),
                    level: "info".into(),
                    public: true,
                    action: "inform".into(),
                    task_id: None,
                    starts_at: Some(2001.0),
                    expires_at: None,
                    deadline: None,
                    now: 2001.0,
                })
                .await
                .expect("inform notice must not be blocked by schedule notice serialization");
            assert_eq!(inform.action, "inform");

            // Release the `explorations` row lock: `pause` finishes capping and commits, then
            // `normal` acquires the lock and commits as the winning newer generation.
            exp_holder.commit().await.unwrap();
            let pause_notice = pause_task.await.unwrap().expect("pause notice commits");
            let normal_notice = normal_task.await.unwrap().expect("normal notice commits");
            assert!(
                normal_notice.id > pause_notice.id,
                "serialized normal generation must receive a higher id than pause ({} > {})",
                normal_notice.id,
                pause_notice.id
            );

            let active_policy = repo.schedule_policy(2005.0).await.unwrap();
            assert_eq!(active_policy.mode, "normal");
            assert_eq!(active_policy.generation, normal_notice.id);

            // Part 2: Concurrent burst of alternating `pause` and `normal` generations alongside
            // node row updates completes with zero deadlocks, and the active policy + lease state
            // strictly matches the highest committed schedule generation.
            sqlx::query("UPDATE nodes SET lease_expires_at = 9000.0 WHERE task_id = 'gen-task'")
                .execute(pool.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE explorations SET expires_at = 9000.0 WHERE task_id = 'gen-task'")
                .execute(pool.pool())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE exploration_grants SET handoff_until = 9500.0 WHERE work_id IN (10, 11)",
            )
            .execute(pool.pool())
            .await
            .unwrap();

            let barrier = Arc::new(tokio::sync::Barrier::new(5));
            let mut set = tokio::task::JoinSet::new();
            for i in 0..4 {
                let repo_i = repo.clone();
                let barrier_i = barrier.clone();
                let is_pause = i % 2 == 0;
                set.spawn(async move {
                    barrier_i.wait().await;
                    repo_i
                        .publish_global_notice(&PublishNoticeDbParams {
                            publisher: "admin".into(),
                            request_key: format!("burst-gen-{i}"),
                            body: if is_pause {
                                "Burst pause"
                            } else {
                                "Burst normal"
                            }
                            .into(),
                            audience: "agent".into(),
                            level: "info".into(),
                            public: true,
                            action: if is_pause { "pause" } else { "normal" }.into(),
                            task_id: None,
                            starts_at: Some(2010.0),
                            expires_at: None,
                            deadline: if is_pause { Some(2200.0) } else { None },
                            now: 2010.0,
                        })
                        .await
                });
            }
            {
                let db = pool.pool().clone();
                let barrier_n = barrier.clone();
                set.spawn(async move {
                    barrier_n.wait().await;
                    let mut tx = db.begin().await.unwrap();
                    sqlx::query(
                        "SELECT node_id FROM nodes WHERE task_id = 'gen-task'
                         ORDER BY node_id ASC FOR UPDATE",
                    )
                    .fetch_all(&mut *tx)
                    .await
                    .unwrap();
                    tx.commit().await.unwrap();
                    Ok(SiteNoticeRecord {
                        id: 0,
                        action: "noop".into(),
                        ..Default::default()
                    })
                });
            }

            let mut max_notice: Option<SiteNoticeRecord> = None;
            while let Some(res) = set.join_next().await {
                let rec = res
                    .unwrap()
                    .expect("concurrent schedule generations and node locks must not deadlock");
                if rec.id > 0
                    && max_notice
                        .as_ref()
                        .is_none_or(|prev| rec.id > prev.id)
                {
                    max_notice = Some(rec);
                }
            }
            let winner = max_notice.expect("at least one schedule notice committed");
            let final_policy = repo.schedule_policy(2015.0).await.unwrap();
            assert_eq!(final_policy.generation, winner.id);
            assert_eq!(final_policy.mode, winner.action);

            pool.close().await;
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

/// #411 §3.1d direct regression: if a newer schedule generation (`id > notice.id`) already exists
/// before lease capping runs, `publish_global_notice` must skip truncating `nodes`, `explorations`,
/// and `exploration_grants`, leaving leases untouched and recording `capped_nodes_count = 0` and
/// `stale_generation_skipped = true`.
#[tokio::test]
async fn postgres_publish_global_notice_skips_capping_for_stale_schedule_generation() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping stale schedule generation test (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_notice_stale").await;
    let config = PgPoolConfig {
        max_connections: 8,
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };

    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let pool = PgPoolHandle::connect(&config).await.unwrap();
            let repo = PgRepositories::new(pool.clone());
            seed_leased_work(pool.pool(), "stale-task", (20, 21)).await;

            // Insert a newer `normal` schedule generation with explicit id=1000 without advancing
            // the identity sequence so the next `publish_global_notice` receives id=1 < 1000.
            sqlx::query(
                "INSERT INTO global_notices
                     (id, publisher, request_key, audience, body, level, public, action,
                      task_id, created_at, starts_at, expires_at, deadline)
                 VALUES (1000, 'admin', 'newer-normal', 'agent', 'Already resumed', 'info', 1,
                         'normal', NULL, 2000.0, 2000.0, NULL, NULL)",
            )
            .execute(pool.pool())
            .await
            .unwrap();

            let capture = CheckpointCapture::default();
            let stale_pause = repo
                .publish_global_notice(&PublishNoticeDbParams {
                    publisher: "admin".into(),
                    request_key: "stale-pause".into(),
                    body: "Stale pause".into(),
                    audience: "agent".into(),
                    level: "warning".into(),
                    public: true,
                    action: "pause".into(),
                    task_id: None,
                    starts_at: Some(2000.0),
                    expires_at: None,
                    deadline: Some(2100.0),
                    now: 2000.0,
                })
                .with_subscriber(capture.clone())
                .await
                .unwrap();
            assert!(
                stale_pause.id < 1000,
                "stale pause must have a lower generation id than 1000 (got {})",
                stale_pause.id
            );

            // Leases and handoff windows must be completely preserved.
            let node_expiries: Vec<f64> = sqlx::query_scalar(
                "SELECT lease_expires_at FROM nodes WHERE task_id = 'stale-task' ORDER BY node_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(node_expiries, vec![9000.0, 9000.0]);

            let exp_expiries: Vec<f64> = sqlx::query_scalar(
                "SELECT expires_at FROM explorations WHERE task_id = 'stale-task' ORDER BY work_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(exp_expiries, vec![9000.0, 9000.0]);

            let grant_handoffs: Vec<f64> = sqlx::query_scalar(
                "SELECT handoff_until FROM exploration_grants WHERE work_id IN (20, 21) ORDER BY work_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(grant_handoffs, vec![9500.0, 9500.0]);

            let policy = repo.schedule_policy(2005.0).await.unwrap();
            assert_eq!(policy.mode, "normal");
            assert_eq!(policy.generation, 1000);

            let stale_events = capture.take_events();
            let stale_ev = stale_events
                .iter()
                .find(|ev| ev["stage"] == "planner.policy_or_notice.done")
                .expect("expected planner.policy_or_notice.done checkpoint event");
            assert_eq!(stale_ev["detail"]["capped_nodes_count"], 0);
            assert_eq!(stale_ev["detail"]["stale_generation_skipped"], true);

            // Now advance the sequence past 1000 and verify a genuine newest `pause` generation
            // DOES cap nodes, explorations, and grants cleanly.
            sqlx::query(
                "SELECT setval(pg_get_serial_sequence('global_notices', 'id'), 1000, true)",
            )
            .execute(pool.pool())
            .await
            .unwrap();

            let fresh_pause = repo
                .publish_global_notice(&PublishNoticeDbParams {
                    publisher: "admin".into(),
                    request_key: "fresh-pause".into(),
                    body: "Fresh pause".into(),
                    audience: "agent".into(),
                    level: "warning".into(),
                    public: true,
                    action: "pause".into(),
                    task_id: None,
                    starts_at: Some(2010.0),
                    expires_at: None,
                    deadline: Some(2150.0),
                    now: 2010.0,
                })
                .with_subscriber(capture.clone())
                .await
                .unwrap();
            assert_eq!(fresh_pause.id, 1001);

            let capped_nodes: Vec<f64> = sqlx::query_scalar(
                "SELECT lease_expires_at FROM nodes WHERE task_id = 'stale-task' ORDER BY node_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(capped_nodes, vec![2150.0, 2150.0]);

            let capped_exps: Vec<f64> = sqlx::query_scalar(
                "SELECT expires_at FROM explorations WHERE task_id = 'stale-task' ORDER BY work_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(capped_exps, vec![2150.0, 2150.0]);

            let capped_grants: Vec<f64> = sqlx::query_scalar(
                "SELECT handoff_until FROM exploration_grants WHERE work_id IN (20, 21) ORDER BY work_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(
                capped_grants,
                vec![2150.0 + HANDOFF_GRACE_SECONDS, 2150.0 + HANDOFF_GRACE_SECONDS]
            );

            let fresh_events = capture.take_events();
            let fresh_ev = fresh_events
                .iter()
                .find(|ev| ev["stage"] == "planner.policy_or_notice.done")
                .expect("expected planner.policy_or_notice.done checkpoint event");
            assert_eq!(fresh_ev["detail"]["capped_nodes_count"], 2);
            assert_eq!(fresh_ev["detail"]["stale_generation_skipped"], false);

            pool.close().await;
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
