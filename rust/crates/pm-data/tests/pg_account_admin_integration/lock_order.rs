use super::*;

async fn wait_until_blocked_by(db: &sqlx::PgPool, holder_pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid))
             )",
        )
        .bind(holder_pid)
        .fetch_one(db)
        .await
        .unwrap();
        if blocked {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for transaction to block on pid {holder_pid}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_nowait_lockable(db: &sqlx::PgPool, queries: &[&str]) {
    let mut probe = db.begin().await.unwrap();
    for sql in queries {
        sqlx::query(sql)
            .execute(&mut *probe)
            .await
            .unwrap_or_else(|e| panic!("expected NOWAIT lock to succeed for `{sql}`: {e}"));
    }
    probe.rollback().await.unwrap();
}

pub(super) async fn check_membership_lock_order(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES('lock-task','LockMod','True','[]','lean')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
         VALUES(7777,'lockuser','LockTest','[\"prover\"]',1.0)",
    )
    .execute(db)
    .await
    .unwrap();
    for (nid, agent) in [
        ("lock-n-a", "LockTest:prover-2"),
        ("lock-n-b", "LockTest:prover-1"),
        ("lock-n-c", "LockTest"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_expires_at)
             VALUES($1,'lock-task','True','[]','LEASED',$2,9999.0)",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
             VALUES('lock-task',$1,$2,'LockTest',10.0,20.0,'ACTIVE')",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
    }
    repo.create_github_device(7777, "box1", "prover", "lock-dev-1")
        .await
        .unwrap();
    repo.create_github_device(7777, "box2", "prover", "lock-dev-2")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES('LockTest',1,'LockTest:prover-1',1,'lock-s1','lock-dev-1',10.0),
               ('LockTest',2,'LockTest:prover-2',1,'lock-s2','lock-dev-2',10.0)",
    )
    .execute(db)
    .await
    .unwrap();

    // Path A: manage_github(remove) must lock github_devices BEFORE prover_instances,
    // nodes, and contribution_sessions (matching prover_attach).
    let mut holder = db.begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM github_devices WHERE token_hash = 'lock-dev-1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let repo_a = repo.clone();
    let task_a = tokio::task::spawn_local(async move {
        repo_a
            .manage_github(
                "admin",
                GitHubManagement::Membership {
                    uid: 7777,
                    roles: None,
                },
                &LegacyMembers::default(),
                4000.0,
            )
            .await
    });
    wait_until_blocked_by(db, holder_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM prover_instances WHERE member_id = 'LockTest' FOR UPDATE NOWAIT",
            "SELECT 1 FROM nodes WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder.commit().await.unwrap();
    task_a.await.unwrap().unwrap();

    let after_remove: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM github_devices WHERE github_id = 7777),
            (SELECT count(*) FROM prover_instances WHERE member_id = 'LockTest' AND session_hash IS NOT NULL),
            (SELECT count(*) FROM nodes WHERE task_id = 'lock-task' AND status = 'LEASED'),
            (SELECT count(*) FROM contribution_sessions WHERE task_id = 'lock-task' AND outcome = 'ACTIVE')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(after_remove, (0, 0, 0, 0));

    // Path B (role change): nodes (ascending node_id) must be locked BEFORE contribution_sessions.
    sqlx::query(
        "UPDATE github_members SET roles = '[\"prover\",\"planner\"]' WHERE github_id = 7777",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE prover_instances SET session_hash = 'lock-s1-b', last_seen_at = 4050.0
         WHERE agent_id = 'LockTest:prover-1'",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE prover_instances SET session_hash = 'lock-s2-b', last_seen_at = 4050.0
         WHERE agent_id = 'LockTest:prover-2'",
    )
    .execute(db)
    .await
    .unwrap();
    for (nid, agent) in [
        ("lock-n-a", "LockTest:prover-2"),
        ("lock-n-b", "LockTest:prover-1"),
    ] {
        sqlx::query(
            "UPDATE nodes SET status = 'LEASED', claimed_by = $2, lease_expires_at = 9999.0
             WHERE node_id = $1",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
             VALUES('lock-task',$1,$2,'LockTest',4050.0,4060.0,'ACTIVE')",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
    }
    let mut holder_b = db.begin().await.unwrap();
    let holder_b_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_b)
        .await
        .unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'lock-n-a' FOR UPDATE")
        .execute(&mut *holder_b)
        .await
        .unwrap();
    let repo_b = repo.clone();
    let task_b = tokio::task::spawn_local(async move {
        repo_b
            .manage_github(
                "admin",
                GitHubManagement::Membership {
                    uid: 7777,
                    roles: Some(vec!["prover".into()]),
                },
                &LegacyMembers::default(),
                4100.0,
            )
            .await
    });
    wait_until_blocked_by(db, holder_b_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM nodes WHERE node_id = 'lock-n-b' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder_b.commit().await.unwrap();
    task_b.await.unwrap().unwrap();

    // Path B (prover_revoke -> release_prover_agent_tx): nodes BEFORE contribution_sessions.
    sqlx::query(
        "UPDATE prover_instances SET enabled = 1, session_hash = 'lock-s1-c', last_seen_at = 4150.0
         WHERE agent_id = 'LockTest:prover-1'",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE nodes SET status = 'LEASED', claimed_by = 'LockTest:prover-1', lease_expires_at = 9999.0
         WHERE node_id IN ('lock-n-a', 'lock-n-b')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
         VALUES('lock-task','lock-n-a','LockTest:prover-1','LockTest',4150.0,4160.0,'ACTIVE'),
               ('lock-task','lock-n-b','LockTest:prover-1','LockTest',4150.0,4160.0,'ACTIVE')",
    )
    .execute(db)
    .await
    .unwrap();
    let mut holder_c = db.begin().await.unwrap();
    let holder_c_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_c)
        .await
        .unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'lock-n-a' FOR UPDATE")
        .execute(&mut *holder_c)
        .await
        .unwrap();
    let repo_c = repo.clone();
    let task_c = tokio::task::spawn_local(async move {
        repo_c
            .prover_revoke("LockTest", "LockTest:prover-1", "lock-s1-c", 4200.0)
            .await
    });
    wait_until_blocked_by(db, holder_c_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM nodes WHERE node_id = 'lock-n-b' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder_c.commit().await.unwrap();
    task_c.await.unwrap().unwrap();

    let after_revoke: (i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM nodes WHERE task_id = 'lock-task' AND status = 'LEASED'),
            (SELECT count(*) FROM contribution_sessions WHERE task_id = 'lock-task' AND outcome = 'ACTIVE')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(after_revoke, (0, 0));
}
