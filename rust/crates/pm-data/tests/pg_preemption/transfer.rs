#[tokio::test]
async fn preemption_enforces_boundaries_notice_and_atomic_transfer() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preemption").await else {
        return;
    };
    seed(&pool, &["n-release", "n-transfer"]).await;
    repo.claim_node(&claim("n-release", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Bob", "Bob:1", 3699.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("threshold")
    ));
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Ada", "Ada:1", 4000.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("own lease")
    ));
    repo.request_preemption(&request("n-release", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-release".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        release: true,
        now: 3701.,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(matches!(
        repo.execute_preemption(&challenger("n-release", "Bob", "Bob:1", 3800.), &|_| false)
        .await,
        Err(DataError::Conflict(message)) if message.contains("invalid")
    ));
    let invalidated: String = sqlx::query_scalar(
        "SELECT status FROM lease_preemption_requests WHERE node_id='n-release'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(invalidated, "INVALIDATED");
    sqlx::query("UPDATE nodes SET status='VERIFIED' WHERE node_id='n-release'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Bob", "Bob:1", 4001.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("LEASED")
    ));

    let second = repo
        .claim_node(&claim("n-transfer", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let pending = repo
        .request_preemption(&request("n-transfer", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    assert_eq!(pending.grace_until, 3800.);
    let notice = repo
        .list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                member: Some("Ada:1".into()),
                latest: false,
                record_delivery: true,
                ..Default::default()
            },
            3701.,
        )
        .await
        .unwrap()
        .0;
    assert!(notice.iter().any(|n| n.body.contains("n-transfer")));
    let other_notice = repo
        .list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                member: Some("Cara:1".into()),
                latest: false,
                record_delivery: true,
                ..Default::default()
            },
            3701.,
        )
        .await
        .unwrap()
        .0;
    assert!(!other_notice.iter().any(|n| n.body.contains("n-transfer")));
    assert!(matches!(
        repo.request_preemption(&request("n-transfer", "Cara", "Cara:1", 3702.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("already active")
    ));
    assert!(matches!(
        repo.execute_preemption(&challenger("n-transfer", "Bob", "Bob:1", 3799.), &|_| false)
        .await,
        Err(DataError::Conflict(message)) if message.contains("grace")
    ));
    let moved = repo
        .execute_preemption(&challenger("n-transfer", "Bob", "Bob:1", 3800.), &|_| false)
        .await
        .unwrap();
    assert_eq!(moved.status, "EXECUTED");
    assert_eq!(moved.new_lease_epoch, Some(second.lease_epoch + 1));
    let metadata: (String, String, String, String) = sqlx::query_as(
        "SELECT n.model_id,n.model_family,n.harness,n.harness_version
         FROM nodes n WHERE n.node_id='n-transfer'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        metadata,
        (
            "gpt-6-luna".into(),
            "new-family".into(),
            "new-harness".into(),
            "2".into()
        )
    );
    let session_metadata: (String, String, String, String) = sqlx::query_as(
        "SELECT model_id,model_family,harness,harness_version FROM contribution_sessions
         WHERE node_id='n-transfer' AND lease_epoch=$1",
    )
    .bind(moved.new_lease_epoch)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_metadata, metadata);
    let stale = repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-transfer".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(second.lease_epoch),
            release: false,
            now: 3801.,
            ..Default::default()
        })
        .await;
    assert!(matches!(stale, Err(DataError::Conflict(_))));

    // Releasing the new lease still preserves the old holder's mechanism-1
    // cooldown that started when preemption transferred the node.
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-transfer".into(),
        agent_id: "Bob:1".into(),
        member_key: "Bob".into(),
        lease_epoch: moved.new_lease_epoch,
        release: true,
        now: 3801.,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        repo.claim_node(&claim("n-transfer", "Ada", "Ada:2", 3801.), &|_| false)
            .await
            .unwrap_err(),
        DataError::ReclaimCooldown(299)
    );

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn concurrent_requests_allow_one_pending_request_and_expire_cleanly() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preemption_race").await else {
        return;
    };
    seed(&pool, &["n-race"]).await;
    repo.claim_node(&claim("n-race", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let left = repo.clone();
    let right = repo.clone();
    let b1 = barrier.clone();
    let b2 = barrier;
    let a = tokio::spawn(async move {
        b1.wait().await;
        left.request_preemption(&request("n-race", "Bob", "Bob:1", 3700.), &|_| false)
            .await
    });
    let c = tokio::spawn(async move {
        b2.wait().await;
        right
            .request_preemption(&request("n-race", "Cara", "Cara:1", 3700.), &|_| false)
            .await
    });
    let results = [a.await.unwrap(), c.await.unwrap()];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);

    let (winner_member, winner_agent): (String, String) = sqlx::query_as(
        "SELECT requester_member_key, requester_agent_id
         FROM lease_preemption_requests WHERE node_id='n-race' AND status='PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-race", "Dan", "Dan:1", 3900.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("already active")
    ));
    let expired = repo
        .execute_preemption(
            &challenger("n-race", &winner_member, &winner_agent, 3901.),
            &|_| false,
        )
        .await;
    assert!(matches!(expired, Err(DataError::Conflict(message)) if message.contains("expired")));
    let status: String =
        sqlx::query_scalar("SELECT status FROM lease_preemption_requests WHERE node_id='n-race'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "EXPIRED");
    let holder: String = sqlx::query_scalar("SELECT claimed_by FROM nodes WHERE node_id='n-race'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(holder, "Ada:1");
    repo.request_preemption(&request("n-race", "Dan", "Dan:1", 3902.), &|_| false)
        .await
        .unwrap();
    repo.execute_preemption(&challenger("n-race", "Dan", "Dan:1", 4102.), &|_| false)
        .await
        .unwrap();
    teardown(dsn, schema, pool).await;
}
