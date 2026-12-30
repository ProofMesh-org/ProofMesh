/// #411 §3: `request_key` is the idempotency key for `publish_global_notice`. Concurrent retries
/// of the same request must replay the committed notice instead of racing into a unique
/// violation on `global_notices(publisher, request_key)`.
#[tokio::test]
async fn postgres_concurrent_publish_global_notice_replays_the_committed_notice() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping concurrent publish contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_notice").await;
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

            let params = PublishNoticeDbParams {
                publisher: "admin".into(),
                request_key: "pg-rk-concurrent".into(),
                body: "Maintenance soon".into(),
                audience: "human".into(),
                level: "info".into(),
                public: true,
                action: "inform".into(),
                task_id: None,
                starts_at: Some(2300.0),
                expires_at: None,
                deadline: None,
                now: 2300.0,
            };

            // Hold the table lock first, so every retry passes its lookup and queues on the
            // INSERT before any of them commits. Releasing it makes the retries race for real.
            let mut blocker = pool.begin_read_write().await.unwrap();
            sqlx::query("LOCK TABLE global_notices IN EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));
            let mut publishes = tokio::task::JoinSet::new();
            for _ in 0..4 {
                let repo = repo.clone();
                let params = params.clone();
                let barrier = barrier.clone();
                publishes.spawn(async move {
                    barrier.wait().await;
                    repo.publish_global_notice(&params).await
                });
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            blocker.commit().await.unwrap();

            let mut ids = Vec::new();
            while let Some(joined) = publishes.join_next().await {
                let notice = joined
                    .unwrap()
                    .expect("a concurrent retry must replay the committed notice");
                ids.push(notice.id);
            }
            assert!(
                ids.iter().all(|id| *id == ids[0]),
                "every retry must return the same notice: {ids:?}"
            );

            let rows: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM global_notices \
                 WHERE publisher='admin' AND request_key='pg-rk-concurrent'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(
                rows, 1,
                "a concurrent retry must not create a second notice"
            );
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

/// #411 §3: a retry whose `now` already reached `expires_at` must still replay the notice a
/// concurrent publisher commits under the same `request_key`. Without serializing same-key
/// publishes, the retry's lookup cannot see the in-flight row and it fails the time-window
/// validation before ever reaching the replay.
#[tokio::test]
async fn postgres_publish_global_notice_replays_a_prepared_same_key_notice() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping prepared publish contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_prepared").await;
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

            let publish = |now: f64| PublishNoticeDbParams {
                publisher: "admin".into(),
                request_key: "pg-rk-prepared".into(),
                body: "Maintenance soon".into(),
                audience: "human".into(),
                level: "info".into(),
                public: true,
                action: "inform".into(),
                task_id: None,
                starts_at: None,
                expires_at: Some(2400.0),
                deadline: None,
                now,
            };

            // Hold the table lock so the first publisher commits its insert only after the
            // retry has already started.
            let mut blocker = pool.begin_read_write().await.unwrap();
            sqlx::query("LOCK TABLE global_notices IN EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();

            let first_repo = repo.clone();
            let mut first = tokio::task::JoinSet::new();
            first.spawn(async move { first_repo.publish_global_notice(&publish(2300.0)).await });

            // Only this schema's blocked INSERT proves that the first publisher
            // owns the request key. Parallel tests also hold unrelated advisory locks.
            let publisher_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(pid) = sqlx::query_scalar(
                        "SELECT pid FROM pg_locks WHERE relation = 'global_notices'::regclass
                         AND mode = 'RowExclusiveLock' AND NOT granted",
                    )
                    .fetch_optional(pool.pool())
                    .await
                    .unwrap()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("first publisher blocked on the notice insert");

            // The retry's `now` is past `expires_at`, so its own window is already invalid.
            let retry_repo = repo.clone();
            let mut retry = tokio::task::JoinSet::new();
            retry.spawn(async move { retry_repo.publish_global_notice(&publish(2500.0)).await });
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted
                         AND $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(publisher_pid)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("retry blocked by the first publisher");

            blocker.commit().await.unwrap();

            let committed = first
                .join_next()
                .await
                .unwrap()
                .unwrap()
                .expect("the first publish commits");
            let replayed = retry
                .join_next()
                .await
                .unwrap()
                .unwrap()
                .expect("a retry must replay the committed notice, not fail its time window");
            assert_eq!(replayed.id, committed.id);

            let rows: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM global_notices \
                 WHERE publisher='admin' AND request_key='pg-rk-prepared'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(rows, 1, "the retry must not create a second notice");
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
