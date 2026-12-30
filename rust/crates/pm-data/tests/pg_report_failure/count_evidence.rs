async fn check_count_evidence(pool: &PgPoolHandle, repo: &PgRepositories) {
    // Fill the ordinary cache and leave exactly one evidence slot for this version.
    sqlx::raw_sql(
        r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','counts','OPEN','2 <= 1','[]');
           INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,
               tried_approach,lean_error_digest,verifiable_fact,recommended_action,
               model_family,compiler_fact,compiler_digest,count_counterexample)
           SELECT 'counts',1,'STATEMENT_FALSE',i::text,'try','','','','claude','','',
                  CASE WHEN i <= 31 THEN '{"disposition":"DISMISSED"}' END
           FROM generate_series(1,63) AS i;"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let lease = claim(repo, "counts", "Ada", "gpt", 1400.0).await;
    let mut req = failure_req(
        &lease,
        "Ada",
        "gpt",
        "STATEMENT_FALSE",
        false,
        Some("count"),
        1401.0,
    );
    req.count_counterexample = Some(CountCounterexampleInput {
        instance: " {0, 1} ".into(),
        reproduction: " enumerate ".into(),
        lhs_lower_bound: MAX_COUNT_BOUND,
        rhs_upper_bound: MAX_COUNT_BOUND - 1,
    });
    let mut expired = req.clone();
    expired.now = lease.lease_expires_at;
    assert!(matches!(
        repo.report_failure(&expired).await,
        Err(DataError::Conflict(_))
    ));
    let mut stale = req.clone();
    stale.lease_epoch = Some(lease.lease_epoch + 1);
    assert!(matches!(
        repo.report_failure(&stale).await,
        Err(DataError::Conflict(_))
    ));
    // The leaf check must still hold when a child appeared after the claim.
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports)
         VALUES ('t1','counts_child','counts','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.report_failure(&req).await,
        Err(DataError::Conflict(_))
    ));
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE node_id='counts_child'")
        .execute(pool.pool())
        .await
        .unwrap();

    let pending = repo.report_failure(&req).await.unwrap();
    assert_eq!(pending.status, "LEASED");
    assert_eq!(
        pending.counterexample_disposition.as_deref(),
        Some("PENDING")
    );
    assert_eq!(node_state(pool, "counts").await.4, None);
    let replay = repo.report_failure(&req).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.failure_id, pending.failure_id);
    assert_eq!(
        replay.counterexample_disposition,
        pending.counterexample_disposition
    );

    req.submission_id = None;
    req.request_digest = None;
    req.release = true;
    assert!(matches!(repo.report_failure(&req).await,
        Err(DataError::InvalidInput(message)) if message.contains("record limit")));
    assert_eq!(
        session_outcome(pool, "counts", lease.lease_epoch).await,
        "ACTIVE"
    );

    // An ordinary eviction preserves all 32 evidence records and all 32 guidance slots.
    let ordinary = failure_req(&lease, "Ada", "gpt", "LOCAL_STUCK", true, None, 1402.0);
    repo.report_failure(&ordinary).await.unwrap();
    assert_eq!(neg_cache_count(pool, "counts").await, 64);
    let stored: String =
        sqlx::query_scalar("SELECT count_counterexample FROM negative_cache WHERE id=$1")
            .bind(pending.failure_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(evidence["disposition"], "PENDING");
    assert!(evidence.get("released_lease_epoch").is_none());
    assert_eq!(evidence["instance"], "{0, 1}");
    assert_eq!(evidence["lhs_lower_bound"], MAX_COUNT_BOUND);
    assert_eq!(evidence["rhs_upper_bound"], MAX_COUNT_BOUND - 1);

    // A new version gets its own quota. Evidence from another family never
    // corroborates a previous ordinary STATEMENT_FALSE or erases its vote.
    sqlx::query("UPDATE nodes SET version=2, first_false_family='claude', first_false_version=2 WHERE node_id='counts'")
        .execute(pool.pool())
        .await
        .unwrap();
    let next = claim(repo, "counts", "Ada", "gpt", 1410.0).await;
    req.lease_epoch = Some(next.lease_epoch);
    req.now = 1411.0;
    let out = repo.report_failure(&req).await.unwrap();
    assert_eq!(out.status, "OPEN");
    assert_eq!(
        node_state(pool, "counts").await,
        ("OPEN".into(), 2, None, None, Some("claude".into()), Some(2))
    );
    assert_eq!(
        session_outcome(pool, "counts", next.lease_epoch).await,
        "FAILED"
    );
    assert_eq!(neg_cache_count(pool, "counts").await, 65);
}
