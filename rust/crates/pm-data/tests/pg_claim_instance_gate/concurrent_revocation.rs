#[tokio::test]
async fn concurrent_revoke_or_disable_vs_claim_preserves_lock_order_and_never_orphans_lease() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_revoke").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','d_n1','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Dana',1,'Dana:prover-1',1,'sess-0','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order proof: claim_node locks prover_instances BEFORE nodes,
    //    and EPQ re-evaluation observes enabled = 0 committed by the lock holder.
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query(
        "SELECT agent_id FROM prover_instances WHERE agent_id = 'Dana:prover-1' FOR UPDATE",
    )
    .execute(&mut *holder)
    .await
    .unwrap();

    let repo_claim = repo.clone();
    let claim_task = tokio::spawn(async move {
        repo_claim
            .claim_node(
                &claim_node_req("d_n1", "Dana", "Dana:prover-1", 1000.0, None, false),
                &|_| false,
            )
            .await
    });
    wait_until_blocked_by(pool.pool(), holder_pid).await;

    // While claim_node is blocked on prover_instances, d_n1 must NOT be locked yet.
    let mut probe = pool.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = 'd_n1' FOR UPDATE NOWAIT")
        .execute(&mut *probe)
        .await
        .expect("nodes row must not be locked before prover_instances");
    probe.rollback().await.unwrap();

    // Disable the instance before releasing the holder lock.
    sqlx::query("UPDATE prover_instances SET enabled = 0 WHERE agent_id = 'Dana:prover-1'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    let blocked_claim_res = claim_task.await.unwrap();
    assert_conflict_contains(blocked_claim_res, "INSTANCE_STOPPING");
    let status_after_disable: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'd_n1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status_after_disable, "OPEN");

    // 2. Concurrent prover_revoke vs claim_node / claim_next_node across 10 rounds:
    //    zero deadlocks and never leaves a disabled instance holding a newly claimed lease.
    for round in 0..10_i32 {
        let now = 2000.0 + f64::from(round) * 10.0;
        let sess = format!("sess-round-{round}");
        sqlx::query(
            "UPDATE prover_instances
             SET enabled = 1, session_hash = $1, issuer_hash = 'pat-1', last_seen_at = $2
             WHERE agent_id = 'Dana:prover-1'",
        )
        .bind(&sess)
        .bind(now)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id = 'd_n1'",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let (revoke_res, claim_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                let sess = sess.clone();
                async move {
                    b.wait().await;
                    repo.prover_revoke("Dana", "Dana:prover-1", &sess, now + 1.0)
                        .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    if round % 2 == 0 {
                        repo.claim_node(
                            &claim_node_req("d_n1", "Dana", "Dana:prover-1", now, None, false),
                            &|_| false,
                        )
                        .await
                        .map(Some)
                    } else {
                        repo.claim_next_node(&claim_next_req(
                            &["d_n1"],
                            "Dana",
                            "Dana:prover-1",
                            now,
                            None,
                        ))
                        .await
                    }
                }
            }
        );

        revoke_res.unwrap_or_else(|e| panic!("round {round}: prover_revoke failed: {e}"));
        match claim_res {
            Ok(Some(_)) => {}
            Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_STOPPING") => {}
            other => panic!("round {round}: unexpected claim outcome vs revoke: {other:?}"),
        }

        let (enabled, leased, active_sessions): (i32, i64, i64) = sqlx::query_as(
            "SELECT
                (SELECT enabled FROM prover_instances WHERE agent_id = 'Dana:prover-1'),
                (SELECT COUNT(*) FROM nodes
                 WHERE claimed_by = 'Dana:prover-1' AND status = 'LEASED'),
                (SELECT COUNT(*) FROM contribution_sessions
                 WHERE agent_id = 'Dana:prover-1' AND outcome = 'ACTIVE')",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(enabled, 0, "round {round}: instance must be disabled");
        assert_eq!(
            leased, 0,
            "round {round}: disabled instance must never retain a leased node"
        );
        assert_eq!(
            active_sessions, 0,
            "round {round}: disabled instance must never retain an active session"
        );
    }

    // 3. Concurrent prover_configure(Stop([1])) vs claim_node also serializes without deadlock.
    sqlx::query("UPDATE prover_instances SET enabled = 1 WHERE agent_id = 'Dana:prover-1'")
        .execute(pool.pool())
        .await
        .unwrap();
    let barrier_stop = Arc::new(Barrier::new(2));
    let (stop_res, claim_stop_res) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_stop.clone();
            async move {
                b.wait().await;
                repo.prover_configure(
                    "Dana",
                    &ProverConfigureCommand::Stop(vec![1]),
                    "Dana:prover-1",
                    &[],
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_stop.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("d_n1", "Dana", "Dana:prover-1", 3000.0, None, false),
                    &|_| false,
                )
                .await
            }
        }
    );
    stop_res.unwrap();
    match claim_stop_res {
        Ok(_) => {}
        Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_STOPPING") => {}
        other => panic!("unexpected claim outcome vs Stop([1]): {other:?}"),
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
