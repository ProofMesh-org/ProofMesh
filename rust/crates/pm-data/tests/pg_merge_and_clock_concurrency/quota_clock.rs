fn job(operation: &str, now: f64) -> CreateExternalVerificationJobRequest {
    let draft = operation == "verify_draft";
    CreateExternalVerificationJobRequest {
        operation: operation.into(),
        job_id: format!("vj_{:032x}", if draft { 1 } else { 2 }),
        node_id: "a".into(),
        task_id: "t".into(),
        node_version: 1,
        lease_epoch: 1,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        submission_id: operation.into(),
        explicit_submission: true,
        request_digest: "a".repeat(64),
        payload_json: "{}".into(),
        verifier_target: if draft { "draft" } else { "trusted" }.into(),
        verifier_request_id: format!("pending-{operation}"),
        verifier_request_json: "{}".into(),
        lease_ttl_seconds: 1200.,
        now,
        ..Default::default()
    }
}

#[tokio::test]
async fn fast_claim_and_slow_extensions_observe_the_same_quota_clock() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO nodes(task_id,node_id,statement,imports)
         VALUES ('t','a','True','[]'), ('t','b','True','[]');
         INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Ada',1,'Ada:1')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    let draft = job("verify_draft", now + 1.);
    repo.reserve_external_job(&draft).await.unwrap();

    // The fast replica cannot free either gate early, even on another instance.
    let fast = now + 60.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now + 30.)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(
        matches!(repo.claim_node(&claim("b", fast), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_BUSY"))
    );
    let next = ClaimNextNodeRequest {
        candidates: vec![ClaimCandidate {
            node_id: "b".into(),
            version: 1,
        }],
        agent_id: "Ada:2".into(),
        member_key: "Ada".into(),
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 600.,
        now: fast,
        ..Default::default()
    };
    assert!(matches!(repo.claim_next_node(&next).await,
        Err(DataError::Conflict(msg)) if msg.contains("LEASE_LIMIT_REACHED")));

    // Move only the deadline, leaving A's holder, epoch and pending job intact.
    let expired = now - 1.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(expired)
        .execute(pool.pool())
        .await
        .unwrap();
    repo.claim_node(&claim("b", fast), &|_| false)
        .await
        .unwrap();
    let slow = now - 30.;
    // The remote acceptance must persist, without crediting or reviving A.
    repo.attach_external_job_request(&draft.job_id, "accepted", "{}", slow)
        .await
        .unwrap()
        .unwrap();
    let (expiry, started, activity): (f64, f64, f64) = sqlx::query_as(
        "SELECT lease_expires_at,started_at,last_activity_at FROM nodes
         JOIN contribution_sessions USING(node_id,lease_epoch) WHERE node_id='a'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!((expiry, activity), (expired, started));
    let renew = RenewLeaseRequest {
        node_id: "a".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(1),
        lease_ttl_seconds: 1200.,
        now: slow,
        ..Default::default()
    };
    assert!(matches!(
        repo.renew_lease(&renew).await,
        Err(DataError::Conflict(_))
    ));
    let save = SaveCheckpointRequest {
        node_id: "a".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        checkpoint_code: "by trivial".into(),
        now: slow,
        ..Default::default()
    };
    assert!(matches!(
        repo.save_checkpoint(&save).await,
        Err(DataError::Conflict(_))
    ));
    assert!(
        matches!(repo.reserve_external_job(&job("submit_proof", slow)).await,
        Err(DataError::Conflict(msg)) if msg.contains("stale or inactive lease"))
    );

    // On B's live lease a fast renewal must not add time, and a slow
    // KEEP_LEASE checkpoint must not lose time from its requested TTL.
    let before = db_now(&pool).await;
    let renewed = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "b".into(),
            now: fast,
            ..renew
        })
        .await
        .unwrap();
    let between = db_now(&pool).await;
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "b".into(),
        lease_ttl_seconds: Some(1800.),
        ..save
    })
    .await
    .unwrap();
    let after = db_now(&pool).await;
    let saved_expiry: f64 =
        sqlx::query_scalar("SELECT lease_expires_at FROM nodes WHERE node_id='b'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let renewed_expiry = renewed.lease_expires_at.unwrap();
    assert!((between + 1800.0..=after + 1800.0).contains(&saved_expiry));
    assert!((before + 1200.0..=between + 1200.0).contains(&renewed_expiry));

    let occupied: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM proof_quota WHERE NOT released
         AND quota_until > extract(epoch FROM clock_timestamp())::float8",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(occupied, ["b"]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
