#[tokio::test]
async fn fast_sweep_and_draining_pulse_keep_a_live_lease() {
    use pm_data::{AccountAdminRepository, LeaseReclaimer};
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    let fast = now + 1200.;
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,last_seen_at)
                 VALUES ('Ada',1,'Ada:1',0,'draining',$1)",
    )
    .bind(fast - 1.)
    .execute(pool.pool())
    .await
    .unwrap();
    assert_eq!(repo.reclaim_if_leader(fast).await.unwrap().expired_nodes, 0);
    let pulse = repo.prover_pulse("draining", false, fast).await.unwrap();
    assert!(!pulse.enabled && !pulse.stop);
    assert_eq!(pulse.node_id.as_deref(), Some("a"));

    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now - 1.)
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.reclaim_if_leader(now - 120.)
            .await
            .unwrap()
            .expired_nodes,
        1
    );
    let ended: f64 =
        sqlx::query_scalar("SELECT ended_at FROM contribution_sessions WHERE node_id='a'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!((now..=db_now(&pool).await).contains(&ended));
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn slow_replica_cannot_report_or_force_release_an_expired_epoch() {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{DomainError, PlannerActor, ReportFailureRequest, SetNodeDispatchDbParams};
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "UPDATE tasks SET owner_planner='owner' WHERE task_id='t';
         INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    let lease = repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now - 1.)
        .execute(pool.pool())
        .await
        .unwrap();
    let slow = now - 120.;
    let failure = ReportFailureRequest {
        node_id: "a".into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(lease.lease_epoch),
        failure_class: "STATEMENT_FALSE".into(),
        release: true,
        now: slow,
        ..Default::default()
    };
    assert!(
        matches!(repo.report_failure(&failure).await, Err(DataError::Conflict(msg)) if msg.contains("expired"))
    );
    let pause = SetNodeDispatchDbParams {
        actor: PlannerActor {
            role: "planner".into(),
            member_id: Some("owner".into()),
        },
        actor_label: "owner".into(),
        node_ids: vec!["a".into()],
        paused: true,
        reason: "review".into(),
        category: "MANUAL".into(),
        force_release: true,
        expected_lease_epoch: Some(lease.lease_epoch),
        now: slow,
    };
    let stale = DomainError::Conflict("stale_lease".into());
    assert_eq!(repo.set_node_dispatch(&pause).await.unwrap_err(), stale);
    assert_eq!(
        repo.force_release_node(
            &pause.actor,
            "a",
            "review",
            pause.expected_lease_epoch,
            slow
        )
        .await
        .unwrap_err(),
        stale
    );
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn slow_host_draining_pulse_keeps_the_expired_lease_cooldown() {
    use pm_data::AccountAdminRepository;
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    let repo = repo.with_lease_reclaim_cooldown(300);
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    // The lease expired on the primary but has not been swept yet.
    let expired = now - 1.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(expired)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,last_seen_at)
         VALUES ('Ada',1,'Ada:1',0,'draining',$1)",
    )
    .bind(now - 2.)
    .execute(pool.pool())
    .await
    .unwrap();

    let pulse = repo
        .prover_pulse("draining", false, now - 400.)
        .await
        .unwrap();
    assert!(pulse.stop && !pulse.enabled);
    let mut retry = claim("a", db_now(&pool).await);
    retry.agent_id = "Ada:2".into();
    let err = repo.claim_node(&retry, &|_| false).await.unwrap_err();
    let DataError::ReclaimCooldown(seconds) = err else {
        panic!("expected cooldown, got {err:?}");
    };
    // Bound the remaining interval with primary samples around the claim.
    let remaining = |at: f64| (expired + 300. - at).ceil() as u64;
    assert!((remaining(db_now(&pool).await)..=remaining(retry.now)).contains(&seconds));
    let released: f64 = sqlx::query_scalar(
        "SELECT lease_released_at FROM nodes WHERE node_id='a' AND status='OPEN'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(released, expired);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
