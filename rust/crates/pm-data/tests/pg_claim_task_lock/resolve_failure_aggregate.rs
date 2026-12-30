#[tokio::test]
async fn resolve_failure_aggregate_locks_nodes_before_tasks_for_share_and_serializes_without_deadlock(
) {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_resolve_agg_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners)
           VALUES ('t1','Demo','True','[]','lean','owner','["co1"]');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,dispatch_paused,dispatch_pause_origin)
           VALUES ('t1','n_a','OPEN','True','[]',1,'AUTO_FAILURE_AGGREGATE_1'),
                  ('t1','n_b','OPEN','True','[]',1,'AUTO_FAILURE_AGGREGATE_1');
           INSERT INTO failure_aggregates(
               aggregate_id, task_id, node_version, failure_class, prerequisite,
               status, failure_count, streak_count, paused_node_ids,
               pause_threshold, created_at, updated_at
           )
           VALUES (1, 't1', 1, 'MISSING_MATHLIB_LEMMA', 'prereq',
                   'PAUSED', 2, 2, '["n_b","n_a"]', 2, 1000.0, 1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order & `tasks FOR SHARE` serialization proof:
    //    Holder locks `tasks(t1) FOR UPDATE`; co-planner `co1` runs
    //    `resolve_failure_aggregate`. It MUST lock `failure_aggregates` + `n_a` & `n_b`
    //    FIRST, then block on `tasks FOR SHARE` (proving `tasks FOR SHARE` is actually
    //    acquired rather than an unlocked MVCC read), and reject with `Forbidden` once
    //    the holder commits revoking `co1` from `co_planners`, without modifying nodes
    //    or the aggregate.
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let revoked_resolve = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.resolve_failure_aggregate(
                &co_planner_actor("co1"),
                1,
                "revoked while waiting",
                1010.0,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_pid).await;

    // Both paused nodes must ALREADY be locked while `resolve_failure_aggregate`
    // is waiting on `tasks FOR SHARE` (canonical `nodes -> tasks` order).
    assert_node_is_locked(pool.pool(), "n_a").await;
    assert_node_is_locked(pool.pool(), "n_b").await;

    // Mutate `tasks` (revoking `co1` from `co_planners`) and commit.
    sqlx::query("UPDATE tasks SET co_planners = '[]' WHERE task_id = 't1'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    match revoked_resolve.await.unwrap() {
        Err(DomainError::Forbidden(_)) => {}
        other => {
            panic!("expected DomainError::Forbidden for concurrently revoked co-planner, got {other:?}")
        }
    }

    // Aggregate must still be PAUSED and both nodes must still be paused.
    let (agg_status, paused_count): (String, i64) = sqlx::query_as(
        "SELECT
            (SELECT status FROM failure_aggregates WHERE aggregate_id = 1),
            (SELECT COUNT(*) FROM nodes WHERE task_id = 't1' AND dispatch_paused = 1)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(agg_status, "PAUSED");
    assert_eq!(paused_count, 2);

    // 2. Deterministic proof for an authorized planner: restore `co1`, wait on
    //    `tasks FOR SHARE` after locking `n_a` & `n_b` in ascending order, then
    //    commit cleanly after concurrent `update_task_policy`-style `tasks FOR UPDATE`
    //    updates non-revoking fields.
    sqlx::query("UPDATE tasks SET co_planners = '[\"co1\"]' WHERE task_id = 't1'")
        .execute(pool.pool())
        .await
        .unwrap();
    let mut holder2 = pool.pool().begin().await.unwrap();
    let holder2_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder2)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't1' FOR UPDATE")
        .execute(&mut *holder2)
        .await
        .unwrap();

    let authorized_resolve = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.resolve_failure_aggregate(
                &co_planner_actor("co1"),
                1,
                "serialized resolve",
                1020.0,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder2_pid).await;
    assert_node_is_locked(pool.pool(), "n_a").await;
    assert_node_is_locked(pool.pool(), "n_b").await;

    sqlx::query("UPDATE tasks SET priority = 42 WHERE task_id = 't1'")
        .execute(&mut *holder2)
        .await
        .unwrap();
    holder2.commit().await.unwrap();

    let resolved_after_wait = authorized_resolve.await.unwrap().unwrap();
    assert_eq!(resolved_after_wait.status, "RESOLVED");
    assert_eq!(
        resolved_after_wait.resumed_node_ids,
        vec!["n_a".to_string(), "n_b".to_string()]
    );

    // 3. 3-way concurrency stress (10 rounds): `resolve_failure_aggregate` +
    //    `set_node_dispatch` (reverse input order) + `update_task_policy` — zero deadlocks.
    for round in 0..10_i32 {
        let now = 2000.0 + f64::from(round) * 10.0;
        sqlx::query(
            "UPDATE tasks SET co_planners = '[\"co1\"]', priority = $1 WHERE task_id = 't1'",
        )
        .bind(round + 1)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET dispatch_paused = 1, dispatch_pause_origin = 'AUTO_FAILURE_AGGREGATE_1'
             WHERE node_id IN ('n_a', 'n_b')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE failure_aggregates
             SET status = 'PAUSED', paused_node_ids = '[\"n_b\",\"n_a\"]',
                 resolved_at = NULL, resolution_reason = '', updated_at = $1
             WHERE aggregate_id = 1",
        )
        .bind(now)
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let (resolve_res, dispatch_res, policy_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.resolve_failure_aggregate(
                        &co_planner_actor("co1"),
                        1,
                        "concurrent resolve",
                        now + 1.0,
                    )
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.set_node_dispatch(&SetNodeDispatchDbParams {
                        actor: owner_actor(),
                        node_ids: vec!["n_b".into(), "n_a".into()],
                        paused: true,
                        reason: "manual pause".into(),
                        category: "MANUAL".into(),
                        force_release: false,
                        expected_lease_epoch: None,
                        actor_label: "owner".into(),
                        now: now + 1.0,
                    })
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.update_task_policy(&UpdateTaskPolicyDbParams {
                        actor: owner_actor(),
                        task_id: "t1".into(),
                        priority: Some(round + 11),
                        tags: None,
                        expected_tags: None,
                        co_planners: Some(vec![]),
                        expected_co_planners: None,
                        dispatch_enabled: None,
                        owner_planner: None,
                    })
                    .await
                }
            }
        );

        dispatch_res.unwrap_or_else(|e| panic!("round {round}: set_node_dispatch failed: {e:?}"));
        policy_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        match resolve_res {
            Ok(resolved_round) => assert_eq!(resolved_round.status, "RESOLVED"),
            Err(DomainError::Forbidden(_)) => {
                // `update_task_policy` revoked `co1` before `resolve_failure_aggregate`
                // acquired `tasks FOR SHARE`.
            }
            Err(other) => {
                panic!("round {round}: resolve_failure_aggregate failed unexpectedly: {other:?}")
            }
        }
    }

    // Ensure aggregate 1 is RESOLVED before step 4's already-RESOLVED checks.
    repo.resolve_failure_aggregate(&owner_actor(), 1, "ensure resolved", 5000.0)
        .await
        .unwrap();

    // 4. Already-RESOLVED aggregate still enforces `tasks FOR SHARE` and authorization:
    //    prover gets Forbidden; owner gets idempotent RESOLVED with empty resumed_node_ids.
    let prover_on_resolved = repo
        .resolve_failure_aggregate(
            &PlannerActor {
                role: "prover".into(),
                member_id: Some("co1".into()),
            },
            1,
            "late retry",
            5010.0,
        )
        .await;
    assert!(matches!(prover_on_resolved, Err(DomainError::Forbidden(_))));

    let owner_on_resolved = repo
        .resolve_failure_aggregate(&owner_actor(), 1, "idempotent retry", 5020.0)
        .await
        .unwrap();
    assert_eq!(owner_on_resolved.status, "RESOLVED");
    assert!(owner_on_resolved.resumed_node_ids.is_empty());

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
