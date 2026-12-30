#[tokio::test]
async fn claim_node_checks_both_parent_links_even_across_tasks() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_parents").await else {
        return;
    };

    // Historical foreign keys allow a parent in another task. Shared links
    // still have to agree with the child's task, even for those old records.
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('a', 'Demo.A', 'True', '[]', 'lean'), ('b', 'Demo.B', 'True', '[]', 'lean');
         INSERT INTO nodes(task_id, node_id, parent_node_id, statement, imports)
         VALUES ('a', 'direct', NULL, 'True', '[]'),
                ('a', 'shared', NULL, 'True', '[]'),
                ('a', 'cross_direct', NULL, 'True', '[]'),
                ('a', 'cross_shared', NULL, 'True', '[]'),
                ('a', 'wrong_edge_task', NULL, 'True', '[]'),
                ('a', 'leaf', NULL, 'True', '[]'),
                ('a', 'child_a', 'direct', 'True', '[]'),
                ('b', 'child_b', 'cross_direct', 'True', '[]');
         INSERT INTO node_edges(task_id, parent_id, child_id)
         VALUES ('a', 'shared', 'child_a'),
                ('b', 'cross_shared', 'child_b'),
                ('a', 'wrong_edge_task', 'child_b');",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let request = |id: &str| claim_node_req(id, "Ada", &format!("Ada:{id}"), 1000.0, false);
    let parents = ["direct", "shared", "cross_direct", "cross_shared"];
    for id in parents {
        let result = repo.claim_node(&request(id), &|_| false).await;
        assert!(
            matches!(&result, Err(DataError::Conflict(msg)) if msg.contains("active children")),
            "{id}: expected active child conflict, got {result:?}"
        );
    }
    for id in ["leaf", "wrong_edge_task"] {
        let lease = repo.claim_node(&request(id), &|_| false).await.unwrap();
        assert_eq!(lease.node_id, id);
    }

    sqlx::query("UPDATE nodes SET status = 'PRUNED' WHERE node_id IN ('child_a', 'child_b')")
        .execute(pool.pool())
        .await
        .unwrap();
    for id in parents {
        let lease = repo.claim_node(&request(id), &|_| false).await.unwrap();
        assert_eq!(lease.node_id, id);
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn claim_node_waits_on_task_for_share_and_rejects_pause_or_archive_without_deadlock() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_node_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t_pause','DemoA','True','[]','lean','owner'),
                  ('t_arch','DemoB','True','[]','lean','owner'),
                  ('t_race','DemoC','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t_pause','n_pause','OPEN','True','[]'),
                  ('t_arch','n_arch','OPEN','True','[]'),
                  ('t_race','n_race','OPEN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order proof: concurrent task pause (`dispatch_enabled = 0`).
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't_pause' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let claim_task = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_node(
                &claim_node_req("n_pause", "Ada", "Ada:prover-1", 1000.0, false),
                &|_| false,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_pid).await;
    // Canonical lock order proof: `claim_node` already holds `nodes FOR UPDATE`
    // while waiting on `tasks FOR SHARE`.
    assert_node_is_locked(pool.pool(), "n_pause").await;

    sqlx::query("UPDATE tasks SET dispatch_enabled = 0 WHERE task_id = 't_pause'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    match claim_task.await.unwrap() {
        Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
        other => panic!("expected Conflict(disabled or paused), got {other:?}"),
    }
    let (status, claimed_by, sessions): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT n.status, n.claimed_by,
                (SELECT COUNT(*) FROM contribution_sessions WHERE node_id = 'n_pause')
         FROM nodes n WHERE n.node_id = 'n_pause'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(status, "OPEN");
    assert!(claimed_by.is_none());
    assert_eq!(sessions, 0);

    // 2. Deterministic proof: concurrent archive (`status = 'ARCHIVED'`) blocks even
    //    `planner_override = true`.
    let mut arch_holder = pool.pool().begin().await.unwrap();
    let arch_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *arch_holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't_arch' FOR UPDATE")
        .execute(&mut *arch_holder)
        .await
        .unwrap();

    let arch_claim = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_node(
                &claim_node_req("n_arch", "owner", "owner:planner", 1000.0, true),
                &|_| false,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), arch_pid).await;
    assert_node_is_locked(pool.pool(), "n_arch").await;

    sqlx::query("UPDATE tasks SET status = 'ARCHIVED' WHERE task_id = 't_arch'")
        .execute(&mut *arch_holder)
        .await
        .unwrap();
    arch_holder.commit().await.unwrap();

    match arch_claim.await.unwrap() {
        Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
        other => panic!("expected Conflict(disabled or paused) on archived task, got {other:?}"),
    }
    let arch_node_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_arch'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(arch_node_status, "OPEN");

    // 3. Multi-round concurrent race: `update_task_policy(dispatch_enabled = false)`
    //    vs `claim_node` — zero deadlocks across 10 rounds.
    for round in 0..10_i32 {
        sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 't_race'")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id = 'n_race'",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let now = 2000.0 + f64::from(round) * 10.0;
        let (pause_res, claim_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.update_task_policy(&UpdateTaskPolicyDbParams {
                        actor: owner_actor(),
                        task_id: "t_race".into(),
                        priority: None,
                        tags: None,
                        expected_tags: None,
                        co_planners: None,
                        expected_co_planners: None,
                        dispatch_enabled: Some(false),
                        owner_planner: None,
                    })
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.claim_node(
                        &claim_node_req("n_race", "Ada", "Ada:prover-1", now, false),
                        &|_| false,
                    )
                    .await
                }
            }
        );

        pause_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        match claim_res {
            Ok(_) => {}
            Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
            other => panic!("round {round}: unexpected claim_node outcome: {other:?}"),
        }
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
