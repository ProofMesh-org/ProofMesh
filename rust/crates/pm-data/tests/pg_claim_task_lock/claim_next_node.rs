#[tokio::test]
async fn claim_next_node_never_leases_paused_or_archived_task_and_falls_through_to_active_task() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_next_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,tags)
           VALUES ('task_a','DemoA','True','[]','lean','owner','["algebra"]'),
                  ('task_b','DemoB','True','[]','lean','owner','["algebra"]'),
                  ('task_c','DemoC','True','[]','lean','owner','["algebra"]');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('task_a','na1','OPEN','True','[]'),
                  ('task_b','nb1','OPEN','True','[]'),
                  ('task_c','nc1','OPEN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Case A: Single candidate task A is paused while `claim_next_node` waits on
    // `tasks FOR SHARE` -> rolls back cleanly and returns `Ok(None)` with `na1` OPEN.
    let mut holder_a = pool.pool().begin().await.unwrap();
    let holder_a_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_a)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_a' FOR UPDATE")
        .execute(&mut *holder_a)
        .await
        .unwrap();

    let claim_only_a = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                Some(vec!["task_a"]),
                vec![],
                &["na1"],
                "Bob",
                "Bob:prover-1",
                1000.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_a_pid).await;
    assert_node_is_locked(pool.pool(), "na1").await;

    sqlx::query("UPDATE tasks SET dispatch_enabled = 0 WHERE task_id = 'task_a'")
        .execute(&mut *holder_a)
        .await
        .unwrap();
    holder_a.commit().await.unwrap();

    let res_a = claim_only_a.await.unwrap().unwrap();
    assert!(
        res_a.is_none(),
        "expected None when sole candidate task was paused, got {res_a:?}"
    );
    let (na1_status, na1_epoch, na1_claimed, na1_sessions): (String, i32, Option<String>, i64) =
        sqlx::query_as(
            "SELECT n.status, n.lease_epoch, n.claimed_by,
                    (SELECT COUNT(*) FROM contribution_sessions WHERE node_id = 'na1')
             FROM nodes n WHERE n.node_id = 'na1'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(na1_status, "OPEN");
    assert_eq!(na1_epoch, 0);
    assert!(na1_claimed.is_none());
    assert_eq!(na1_sessions, 0);

    // Case B: Task A re-enabled then archived concurrently while candidates are `[na1, nb1]`.
    // `claim_next_node` must NOT lease `na1`, must roll back cleanly, exclude `task_a`,
    // and cleanly claim `nb1` from active `task_b`.
    sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 'task_a'")
        .execute(pool.pool())
        .await
        .unwrap();
    let mut holder_b = pool.pool().begin().await.unwrap();
    let holder_b_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_b)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_a' FOR UPDATE")
        .execute(&mut *holder_b)
        .await
        .unwrap();

    let claim_fallthrough = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                None,
                vec!["algebra"],
                &["na1", "nb1"],
                "Bob",
                "Bob:prover-1",
                1100.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_b_pid).await;
    assert_node_is_locked(pool.pool(), "na1").await;

    sqlx::query("UPDATE tasks SET status = 'ARCHIVED' WHERE task_id = 'task_a'")
        .execute(&mut *holder_b)
        .await
        .unwrap();
    holder_b.commit().await.unwrap();

    let claimed = claim_fallthrough
        .await
        .unwrap()
        .unwrap()
        .expect("claim_next_node should fall through to active task_b");
    assert_eq!(claimed.node_id, "nb1");
    assert_eq!(claimed.task_id, "task_b");

    let (na1_status2, na1_epoch2, task_a_sessions): (String, i32, i64) = sqlx::query_as(
        "SELECT n.status, n.lease_epoch,
                (SELECT COUNT(*) FROM contribution_sessions WHERE task_id = 'task_a')
         FROM nodes n WHERE n.node_id = 'na1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(na1_status2, "OPEN");
    assert_eq!(na1_epoch2, 0);
    assert_eq!(task_a_sessions, 0);

    // Case C: Concurrent required-tag removal on task_b (re-opened) falls through to task_c.
    sqlx::query(
        "UPDATE nodes
         SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
             initial_activity_deadline_at = NULL
         WHERE node_id = 'nb1'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut holder_c = pool.pool().begin().await.unwrap();
    let holder_c_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_c)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_b' FOR UPDATE")
        .execute(&mut *holder_c)
        .await
        .unwrap();

    let claim_tag_fallthrough = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                None,
                vec!["algebra"],
                &["nb1", "nc1"],
                "Bob",
                "Bob:prover-2",
                1200.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_c_pid).await;
    assert_node_is_locked(pool.pool(), "nb1").await;

    sqlx::query("UPDATE tasks SET tags = '[]' WHERE task_id = 'task_b'")
        .execute(&mut *holder_c)
        .await
        .unwrap();
    holder_c.commit().await.unwrap();

    let claimed_c = claim_tag_fallthrough
        .await
        .unwrap()
        .unwrap()
        .expect("claim_next_node should fall through to task_c after tag removal");
    assert_eq!(claimed_c.node_id, "nc1");
    assert_eq!(claimed_c.task_id, "task_c");
    let nb1_status: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'nb1'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(nb1_status, "OPEN");

    // Case D: 10-round concurrent barrier stress between `update_task_policy(dispatch_enabled=false)`
    // on task_b and `claim_next_node([nb1, nc1])` — zero deadlocks.
    sqlx::query("UPDATE tasks SET tags = '[\"algebra\"]' WHERE task_id = 'task_b'")
        .execute(pool.pool())
        .await
        .unwrap();
    for round in 0..10_i32 {
        sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 'task_b'")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id IN ('nb1', 'nc1')",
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
                        task_id: "task_b".into(),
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
                    repo.claim_next_node(&claim_next_req(
                        None,
                        vec!["algebra"],
                        &["nb1", "nc1"],
                        "Cara",
                        "Cara:prover-1",
                        now,
                    ))
                    .await
                }
            }
        );

        pause_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        let claimed_round = claim_res
            .unwrap_or_else(|e| panic!("round {round}: claim_next_node failed: {e:?}"))
            .expect("either nb1 (before pause) or nc1 (after pause) must be claimed");
        assert!(
            matches!(claimed_round.node_id.as_str(), "nb1" | "nc1"),
            "unexpected claimed node: {:?}",
            claimed_round.node_id
        );
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
