/// #411 §3.1d direct regression: if a newer schedule generation (`id > notice.id`) already exists
/// before lease capping runs, `publish_global_notice` must skip truncating `nodes`, leaving leases
/// untouched and recording `capped_nodes_count = 0` and `stale_generation_skipped = true`.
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
            seed_leased_nodes(pool.pool(), "stale-task").await;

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
            // Keep both the observed and unobserved dispatchers registered.
            // Otherwise tracing-core can cache a disabled callsite when a
            // sibling test emits first without our task-local subscriber.
            let _unobserved = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let observer = tracing::Dispatch::new(capture.clone());
            // Another test can reach this callsite without a subscriber while
            // our publication is still awaiting the database.
            repo.publish_global_notice(&PublishNoticeDbParams {
                publisher: "admin".into(),
                request_key: "unobserved-inform".into(),
                body: "Independent notice".into(),
                audience: "agent".into(),
                level: "info".into(),
                public: true,
                action: "inform".into(),
                task_id: None,
                starts_at: Some(1999.0),
                expires_at: None,
                deadline: None,
                now: 1999.0,
            })
            .await
            .unwrap();
            assert!(capture.take_events().is_empty());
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
                .with_subscriber(observer.clone())
                .await
                .unwrap();
            assert!(
                stale_pause.id < 1000,
                "stale pause must have a lower generation id than 1000 (got {})",
                stale_pause.id
            );

            // Leases must be completely preserved.
            let node_expiries: Vec<f64> = sqlx::query_scalar(
                "SELECT lease_expires_at FROM nodes WHERE task_id = 'stale-task' ORDER BY node_id",
            )
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(node_expiries, vec![9000.0, 9000.0]);

            let policy = repo.schedule_policy(2005.0).await.unwrap();
            assert_eq!(policy.mode, "normal");
            assert_eq!(policy.generation, 1000);

            let stale_events = capture.take_events();
            let stale_ev = stale_events
                .iter()
                .find(|ev| ev["stage"] == "planner.policy_or_notice.done")
                .expect("expected planner.policy_or_notice.done checkpoint event");
            assert_eq!(stale_ev["detail"]["notice_id"], stale_pause.id);
            assert_eq!(stale_ev["detail"]["capped_nodes_count"], 0);
            assert_eq!(stale_ev["detail"]["stale_generation_skipped"], true);

            // Now advance the sequence past 1000 and verify a genuine newest `pause` generation
            // DOES cap nodes cleanly.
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
                .with_subscriber(observer)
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

            let fresh_events = capture.take_events();
            let fresh_ev = fresh_events
                .iter()
                .find(|ev| ev["stage"] == "planner.policy_or_notice.done")
                .expect("expected planner.policy_or_notice.done checkpoint event");
            assert_eq!(fresh_ev["detail"]["notice_id"], fresh_pause.id);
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
