use super::*;

#[tokio::test]
async fn co_planners_guard_observes_revocation_after_waiting_for_task_lock() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_policy_cas").await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t','Demo','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let mut update = UpdateTaskPolicyDbParams {
        actor: owner_actor(),
        task_id: "t".into(),
        priority: None,
        tags: None,
        expected_tags: None,
        co_planners: Some(vec!["lin".into(), "Ada".into()]),
        expected_co_planners: None,
        dispatch_enabled: None,
        owner_planner: None,
    };
    let initial = repo.update_task_policy(&update).await.unwrap();
    assert_eq!(initial.co_planners, ["lin", "Ada"]);

    update.expected_co_planners = Some(vec!["Ada".into(), "lin".into()]);
    update.co_planners = Some(vec!["lin".into()]);
    let snapshot = repo.update_task_policy(&update).await.unwrap();
    assert_eq!(snapshot.co_planners, ["lin"]);

    for expected in [vec![], vec!["Lin".into()]] {
        update.expected_co_planners = Some(expected);
        assert!(matches!(
            repo.update_task_policy(&update).await,
            Err(DomainError::Conflict(_))
        ));
    }

    let mut admin = pool.pool().begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "UPDATE tasks SET co_planners = '[]' WHERE task_id = 't' RETURNING pg_backend_pid()",
    )
    .fetch_one(&mut *admin)
    .await
    .unwrap();
    update.expected_co_planners = Some(snapshot.co_planners);
    update.co_planners = Some(vec!["lin".into(), "bob".into()]);
    update.priority = Some(90);
    let writer = tokio::spawn({
        let repo = repo.clone();
        let update = update.clone();
        async move { repo.update_task_policy(&update).await }
    });
    wait_until_blocked_by(pool.pool(), pid).await;
    admin.commit().await.unwrap();
    assert_eq!(
        writer.await.unwrap().unwrap_err(),
        DomainError::Conflict("task co_planners changed during policy update".into())
    );

    update.actor = co_planner_actor("lin");
    assert!(matches!(
        repo.update_task_policy(&update).await,
        Err(DomainError::Forbidden(_))
    ));
    let stored: (String, i32) =
        sqlx::query_as("SELECT co_planners, priority FROM tasks WHERE task_id = 't'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stored, ("[]".into(), snapshot.priority));

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
