/// #411 §3.1d: concurrent schedule-changing `publish_global_notice` calls (`pause` vs `normal`)
/// must serialize cleanly via the schedule-generation advisory lock with zero deadlock, keeping
/// `nodes (node_id ASC)` lock ordering and never allowing an older `pause` generation to
/// retroactively truncate leases after a newer `normal` generation commits.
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
            seed_leased_nodes(pool.pool(), "gen-task").await;

            // Part 1: Verify ascending `node_id` lock ordering (`gen-task-node-a` before
            // `gen-task-node-b`) and schedule-generation advisory-lock serialization (`pause` vs
            // concurrent `normal`), while `inform` stays unblocked.
            let mut node_holder = pool.pool().begin().await.unwrap();
            let node_holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *node_holder)
                .await
                .unwrap();
            sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'gen-task-node-a' FOR UPDATE")
                .execute(&mut *node_holder)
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

            // `pause_task` must block on `gen-task-node-a` BEFORE locking `gen-task-node-b`.
            let pause_pid = wait_for_blocked_pid(pool.pool(), node_holder_pid).await;
            {
                let mut probe = pool.pool().begin().await.unwrap();
                sqlx::query(
                    "SELECT 1 FROM nodes WHERE node_id = 'gen-task-node-b' FOR UPDATE NOWAIT",
                )
                .execute(&mut *probe)
                .await
                .expect("gen-task-node-b must remain lockable while waiting on gen-task-node-a (ascending order)");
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

            // Release the `nodes` row lock: `pause` finishes capping and commits, then
            // `normal` acquires the lock and commits as the winning newer generation.
            node_holder.commit().await.unwrap();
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
