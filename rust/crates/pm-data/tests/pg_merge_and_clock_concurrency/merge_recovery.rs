#[tokio::test]
async fn promotion_waits_for_recovery_before_checking_terminal_nodes() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports,status)
         VALUES ('t','root','True','[]','VERIFIED')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Hold the planner's graph replacement and reopen_task writes uncommitted.
    // A nonterminal leaf leaves merge_version unchanged until its completion.
    let mut planner = pool.begin_read_write().await.unwrap();
    sqlx::raw_sql(
        "UPDATE nodes SET status='DECOMPOSED' WHERE node_id='root';
         SELECT task_id FROM tasks WHERE task_id='t' FOR UPDATE;
         INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports)
         VALUES ('t','child','root','True','[]');
         UPDATE tasks SET status='ACTIVE', single_file_recovery=true WHERE task_id='t'",
    )
    .execute(&mut *planner)
    .await
    .unwrap();
    let commit_when_blocked = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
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
    let (promotion, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(repo.promote_task_to_multi_file("t", 1), commit_when_blocked)
    })
    .await
    .expect("promotion did not wait for the planner");
    assert!(!promotion.unwrap());
    let state: (String, bool, String, i32, String) = sqlx::query_as(
        "SELECT t.status,single_file_recovery,merge_mode,merge_version,n.status
         FROM tasks t JOIN nodes n USING(task_id) WHERE node_id='child'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        state,
        (
            "ACTIVE".into(),
            true,
            "single_file".into(),
            1,
            "OPEN".into()
        )
    );
    let lease = repo
        .claim_node(&claim("child", db_now(&pool).await), &|_| false)
        .await
        .unwrap();
    assert_eq!(lease.node_id, "child");
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
