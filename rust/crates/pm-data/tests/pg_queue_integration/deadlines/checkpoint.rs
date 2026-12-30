/// Issue #411 (§3.2d, §3.2h): PG16 contracts for:
/// 1. `renew_lease` capping at `session_deadline_at` while remaining non-shrinking below it;
/// 2. `save_checkpoint` (`KEEP_LEASE`) extending `lease_expires_at` (capped by `session_deadline_at`,
///    never shrinking an already longer lease) and clearing `initial_activity_deadline_at`;
/// 3. `save_checkpoint` blank/whitespace guard on `contribution_sessions.saved_checkpoint`;
/// 4. `PgPoolHandle::connect` rejecting `statement_timeout = Some(Duration::ZERO)`.
#[tokio::test]
async fn pg16_lease_deadline_checkpoint_guards_and_zero_timeout() {
    let Some(f) = queue_cas_fixture("pm_411_lease", 4).await else {
        return;
    };

    // 0. Pool connect rejects Some(Duration::ZERO) so Postgres statement_timeout cannot be disabled.
    let zero_cfg = PgPoolConfig {
        statement_timeout: Some(Duration::ZERO),
        ..PgPoolConfig::new(&f.dsn).with_schema(&f.schema)
    };
    assert!(
        PgPoolHandle::connect(&zero_cfg).await.is_err(),
        "PgPoolHandle::connect must reject statement_timeout = Some(Duration::ZERO)"
    );

    let t0 = 1_700_600_000.0;
    f.insert_task("t-411").await;
    for node_id in ["n-keep", "n-blank-rel", "n-renew"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ('t-411', $1, 'OPEN', 'True', '[]')",
        )
        .bind(node_id)
        .execute(f.pool.pool())
        .await
        .unwrap();
    }

    // 1. renew_lease: non-shrinking when old_expiry > now + ttl, hard-capped at session_deadline_at.
    let renew_lease = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-renew".into(),
                agent_id: "Ada:r1".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 3600.0,
                initial_activity_ttl_seconds: 0.0,
                now: t0,
                force_takeover: false,
                planner_override: true,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: None,
                available_minutes: Some(40), // session_deadline_at = t0 + 2400
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(renew_lease.session_deadline_at, Some(t0 + 2400.0));
    assert_eq!(renew_lease.lease_expires_at, t0 + 2400.0);

    // Shorter renew TTL must not shrink an existing lease that is already at t0 + 2400.
    let kept = f
        .repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-renew".into(),
            agent_id: "Ada:r1".into(),
            lease_epoch: Some(renew_lease.lease_epoch),
            lease_ttl_seconds: 600.0,
            now: t0 + 100.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(kept.lease_expires_at, Some(t0 + 2400.0));

    // Longer renew TTL must still cap strictly at session_deadline_at.
    let capped = f
        .repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-renew".into(),
            agent_id: "Ada:r1".into(),
            lease_epoch: Some(renew_lease.lease_epoch),
            lease_ttl_seconds: 7200.0,
            now: t0 + 1000.0,
            planner_override: true,
        })
        .await
        .unwrap();
    assert_eq!(capped.lease_expires_at, Some(t0 + 2400.0));

    // Once now >= session_deadline_at, renew_lease is rejected.
    assert!(matches!(
        f.repo
            .renew_lease(&RenewLeaseRequest {
                node_id: "n-renew".into(),
                agent_id: "Ada:r1".into(),
                lease_epoch: Some(renew_lease.lease_epoch),
                lease_ttl_seconds: 1800.0,
                now: t0 + 2400.0,
                planner_override: true,
            })
            .await,
        Err(DataError::Conflict(_))
    ));

    // 2. save_checkpoint KEEP_LEASE + blank guard.
    let keep = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-keep".into(),
                agent_id: "Ada:k1".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 1800.0,
                initial_activity_ttl_seconds: 600.0,
                now: t0,
                force_takeover: false,
                planner_override: false,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: Some(4),
                available_minutes: Some(25), // session_deadline_at = t0 + 1500
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(keep.lease_expires_at, t0 + 600.0);
    assert_eq!(keep.initial_activity_deadline_at, Some(t0 + 600.0));
    assert_eq!(keep.session_deadline_at, Some(t0 + 1500.0));

    // 2a. Blank/whitespace KEEP_LEASE does NOT flip saved_checkpoint 0 -> 1,
    //     does NOT clear initial_activity_deadline_at, and does NOT bypass it.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "   \n\t  ".into(),
            release: false,
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 100.0,
        })
        .await
        .unwrap();
    let (draft_after_blank, exp_after_blank, init_after_blank): (
        Option<String>,
        Option<f64>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = 'n-keep'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(draft_after_blank, None);
    assert_eq!(exp_after_blank, Some(t0 + 600.0));
    assert_eq!(init_after_blank, Some(t0 + 600.0));
    let saved_after_blank: i32 = sqlx::query_scalar(
        "SELECT saved_checkpoint FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        saved_after_blank, 0,
        "blank checkpoint must not flip saved_checkpoint from 0 to 1"
    );

    // 2b. Non-empty KEEP_LEASE clears initial_activity_deadline_at, extends lease_expires_at
    //     (capped by session_deadline_at = t0 + 1500), and sets saved_checkpoint = 1.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "by trivial".into(),
            release: false,
            input_tokens: 20,
            output_tokens: 10,
            total_tokens: 30,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 150.0,
        })
        .await
        .unwrap();
    let (draft_after_real, exp_after_real, init_after_real): (
        Option<String>,
        Option<f64>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = 'n-keep'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(draft_after_real.as_deref(), Some("by trivial"));
    assert_eq!(exp_after_real, Some(t0 + 1500.0));
    assert_eq!(init_after_real, None);
    let saved_after_real: i32 = sqlx::query_scalar(
        "SELECT saved_checkpoint FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(saved_after_real, 1);

    // 2c. KEEP_LEASE with a shorter lease_ttl_seconds must never shrink lease_expires_at.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "by simp".into(),
            release: false,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(300.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 200.0,
        })
        .await
        .unwrap();
    let exp_non_shrinking: Option<f64> =
        sqlx::query_scalar("SELECT lease_expires_at FROM nodes WHERE node_id = 'n-keep'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(exp_non_shrinking, Some(t0 + 1500.0));

    // 2d. Subsequent blank release preserves saved_checkpoint = 1 and existing draft_checkpoint.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "   ".into(),
            release: true,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 250.0,
        })
        .await
        .unwrap();
    let (draft_after_release, status_after_release): (Option<String>, String) =
        sqlx::query_as("SELECT draft_checkpoint, status FROM nodes WHERE node_id = 'n-keep'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(draft_after_release.as_deref(), Some("by simp"));
    assert_eq!(status_after_release, "OPEN");
    let (saved_on_close, outcome_on_close): (i32, String) = sqlx::query_as(
        "SELECT saved_checkpoint, outcome FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(saved_on_close, 1);
    assert_eq!(outcome_on_close, "CHECKPOINT");

    // 3. Blank checkpoint with release=true on a fresh session must NOT flip saved_checkpoint 0 -> 1.
    let blank_rel = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-blank-rel".into(),
                agent_id: "Ada:b1".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 1800.0,
                initial_activity_ttl_seconds: 600.0,
                now: t0,
                force_takeover: false,
                planner_override: false,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: Some(4),
                available_minutes: None,
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-blank-rel".into(),
            agent_id: "Ada:b1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(blank_rel.lease_epoch),
            expected_version: Some(blank_rel.version),
            checkpoint_code: "".into(),
            release: true,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 50.0,
        })
        .await
        .unwrap();
    let (blank_saved, blank_outcome): (i32, String) = sqlx::query_as(
        "SELECT saved_checkpoint, outcome FROM contribution_sessions
         WHERE node_id = 'n-blank-rel' AND lease_epoch = $1",
    )
    .bind(blank_rel.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        blank_saved, 0,
        "blank checkpoint release must not set saved_checkpoint = 1"
    );
    assert_eq!(blank_outcome, "CHECKPOINT");

    f.cleanup().await;
}
