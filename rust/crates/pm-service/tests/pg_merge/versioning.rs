#[tokio::test]
async fn oversized_merge_yields_to_next_task_and_retries_a_new_version_immediately() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('A','Demo','True','[]','lean',1)",
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,verified_body)
         VALUES ('A','root-A','VERIFIED','True','[]','by trivial')",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let stale = repo.next_merge_task("").await.unwrap().unwrap();
    assert_eq!(stale.task_id, "A");
    // No individual row exceeds the read budget. Only the whole graph does.
    for statement in [
        "UPDATE tasks SET merge_version=2 WHERE task_id='A'",
        "UPDATE nodes SET status='DECOMPOSED', glue_proof='by trivial' WHERE node_id='root-A'",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,verified_helpers,verified_body)
         SELECT 'A','leaf-'||i,'root-A','VERIFIED','True','[]',repeat('x',1048576),'by trivial'
         FROM generate_series(1,17) i",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(None, true)],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "A");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    assert!(!repo.finish_merge(&stale, Err("late")).await.unwrap());
    assert_eq!(task_merge_state(&pool, "A").await, ("ACTIVE".into(), None));
    let merge_mode: String = sqlx::query_scalar("SELECT merge_mode FROM tasks WHERE task_id='A'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(merge_mode, MERGE_MODE_MULTI_FILE);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_merge_retries")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        0
    );

    // A fresh replica also skips the promoted multi_file task on single-file
    // merge. The original cursor reaches L-test on the very next tick.
    assert_eq!(
        repo.next_merge_task("").await.unwrap().unwrap().task_id,
        "L-test"
    );
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "L-test");
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    assert!(repo.next_merge_task("").await.unwrap().is_none());

    // Replan A back to single_file. Incomplete graphs are still excluded, and
    // pruned text does not count against the new generation's budget.
    for statement in [
        "UPDATE tasks SET merge_version=3, merge_mode='single_file', merged_manifest_json=NULL WHERE task_id='A'",
        "UPDATE nodes SET status='VERIFIED' WHERE node_id='root-A'",
        "UPDATE nodes SET status='OPEN' WHERE node_id='leaf-1'",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    sqlx::query(
        "UPDATE nodes SET status='PRUNED' WHERE task_id='A' AND parent_node_id IS NOT NULL",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "A");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(task_merge_state(&pool, "A").await.0, "PREFLIGHT_PASSED");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_merge_retries")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        0
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn merge_decode_failure_advances_cursor_and_preserves_the_verifier_attempt() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    let module = pm_service::verifier::assembly::assemble_task(&task).unwrap();
    let generation = format!(
        "merge-{}-1-{}",
        task.nodes[0].seq,
        &module.content_sha256[..32]
    );
    repo.prepare_merge_retry(&task.task_id, &generation, 100.0)
        .await
        .unwrap();
    repo.schedule_merge_retry(&task.task_id, &generation, 1, 4, 101.0, 100.0)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET imports='[1]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let verifier = Arc::new(Verifier::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    for _ in 0..2 {
        cursor.clear();
        assert!(bridge.reconcile_merge(&mut cursor).await.is_err());
        assert_eq!(cursor, "L-test");
        assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
        assert!(repo.next_merge_task("").await.unwrap().is_none());
        let marker: String = sqlx::query_scalar(
            "UPDATE task_merge_retries SET retry_at=0 WHERE task_id='L-test' RETURNING generation",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(marker, format!("{generation}:load:1:decode"));
    }
    sqlx::query("UPDATE nodes SET imports='[]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(
        verifier
            .0
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .request
            .request_id,
        format!("{generation}-4")
    );
    let restored: (String, i64, bool) = sqlx::query_as(
        "SELECT generation, attempt, retry_at>updated_at FROM task_merge_retries WHERE task_id='L-test'",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(restored, (generation, 4, true));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_merge_failure_waiting_on_planner_reset_keeps_task_active() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query("UPDATE nodes SET status='DECOMPOSED', verified_body=NULL WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,verified_body)
         VALUES ('L-test','leaf','root','VERIFIED','True','[]','by trivial')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    let mut planner = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='L-test' FOR UPDATE")
        .fetch_one(&mut *planner)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET status='OPEN', verified_body=NULL WHERE node_id='leaf'")
        .execute(&mut *planner)
        .await
        .unwrap();

    // Commit only once finish_merge is waiting on this transaction's task lock.
    let reset = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *planner)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        planner.commit().await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(repo.finish_merge(&task, Err("oversized plan")), reset)
    })
    .await
    .expect("finish_merge did not reach the planner lock");
    assert!(!result.unwrap());
    let state: (String, i32, String) = sqlx::query_as(
        "SELECT t.status, t.merge_version, n.status FROM tasks t
         JOIN nodes n USING (task_id) WHERE n.node_id='leaf'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("ACTIVE".into(), task.merge_version, "OPEN".into()));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn replan_during_merge_read_cannot_splice_graphs_or_defer_the_new_version() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query("UPDATE nodes SET imports='[1]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    // The selector only touches tasks, nodes and retries. Hold the first read
    // of node_edges (the size estimate) until version 2 is committed.
    let mut writer = pool.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE node_edges IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let replan = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE relation='node_edges'::regclass AND NOT granted
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for statement in [
            "UPDATE nodes SET imports='[]' WHERE node_id='root'",
            "UPDATE tasks SET merge_version=2 WHERE task_id='L-test'",
            "INSERT INTO task_merge_retries(task_id,generation,attempt,retry_at,updated_at)
             VALUES ('L-test','new-request',2,101,100)",
        ] {
            sqlx::query(statement).execute(&mut *writer).await.unwrap();
        }
        writer.commit().await.unwrap();
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(bridge.reconcile_merge(&mut cursor), replan)
    })
    .await
    .expect("merge read did not reach the replan barrier");
    // The old snapshot must still see its malformed imports. Its late failure
    // cannot overwrite the retry state saved by the replan.
    assert!(matches!(result, Err(DomainError::Internal(_))));
    assert_eq!(cursor, "L-test");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let retry: (String, i64, f64) = sqlx::query_as(
        "SELECT generation,attempt,retry_at FROM task_merge_retries WHERE task_id='L-test'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(retry, ("new-request".into(), 2, 101.0));
    assert_eq!(
        repo.next_merge_task("")
            .await
            .unwrap()
            .unwrap()
            .merge_version,
        2
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
