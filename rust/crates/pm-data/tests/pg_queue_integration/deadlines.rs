#[tokio::test]
async fn claim_caps_initial_lease_and_renew_never_shrinks() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_lease_init").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let t0 = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('t-lease', 'Demo.Lease', 'True', '[]', 'lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('t-lease', 'n-direct', 'OPEN', 'True', '[]'),
                ('t-lease', 'n-auto', 'OPEN', 'True', '[]'),
                ('t-lease', 'n-presets', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports, claimed_by,
                           lease_epoch, lease_expires_at, session_deadline_at,
                           max_verify_attempts, token_budget, verify_attempts_used)
         VALUES ('t-lease', 'n-ranked-first', 'LEASED', 'True', '[]', 'Former:1',
                 4, $1, $2, 5, 1000, 3)",
    )
    .bind(t0 - 5.0)
    .bind(t0 - 2.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(
             task_id, node_id, node_version, lease_epoch, agent_id, member_key,
             model_id, model_family, harness, harness_version, started_at, last_activity_at
         ) VALUES ('t-lease', 'n-ranked-first', 1, 4, 'Former:1', 'Former',
                   'model', 'family', 'cli', '1', $1, $1)",
    )
    .bind(t0 - 600.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Direct claim_node caps initial lease_expires_at to initial_activity_deadline_at.
    let direct = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-direct".into(),
                agent_id: "Ada:1".into(),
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
                available_minutes: Some(35),
                max_verify_attempts: Some(2),
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(direct.lease_expires_at, t0 + 600.0);
    assert_eq!(direct.initial_activity_deadline_at, Some(t0 + 600.0));
    assert_eq!(direct.session_deadline_at, Some(t0 + 2100.0));
    assert_eq!(direct.max_verify_attempts, Some(2));
    assert_eq!(direct.verify_attempts_used, 0);

    // 2. Renew before first substantive activity does NOT shrink the lease.
    let before_activity = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-direct".into(),
            agent_id: "Ada:1".into(),
            lease_epoch: Some(direct.lease_epoch),
            lease_ttl_seconds: 1800.0,
            now: t0 + 60.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(before_activity.lease_expires_at, Some(t0 + 600.0));
    assert_eq!(
        before_activity.initial_activity_deadline_at,
        Some(t0 + 600.0)
    );

    // 3. Substantive checkpoint clears initial_activity_deadline_at and extends lease_expires_at.
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-direct".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(direct.lease_epoch),
        expected_version: None,
        checkpoint_code: "{\"partial_code\":\"by trivial\"}".into(),
        release: false,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        lease_ttl_seconds: Some(1800.0),
        submission_id: None,
        request_digest: None,
        now: t0 + 120.0,
    })
    .await
    .unwrap();
    let after_checkpoint = repo
        .get_lease_status("n-direct", Some("Ada:1"), t0 + 120.0)
        .await
        .unwrap()
        .expect("lease should remain active after KEEP_LEASE checkpoint");
    assert_eq!(after_checkpoint.lease_expires_at, Some(t0 + 1920.0));
    assert_eq!(after_checkpoint.initial_activity_deadline_at, None);
    let after_activity = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-direct".into(),
            agent_id: "Ada:1".into(),
            lease_epoch: Some(direct.lease_epoch),
            lease_ttl_seconds: 1800.0,
            now: t0 + 125.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(after_activity.lease_expires_at, Some(t0 + 1925.0));
    assert_eq!(after_activity.initial_activity_deadline_at, None);
    let mut renew = RenewLeaseRequest {
        node_id: "n-direct".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(direct.lease_epoch),
        lease_ttl_seconds: 1800.0,
        now: t0 + 400.0,
        planner_override: false,
    };
    let bounded = repo.renew_lease(&renew).await.unwrap();
    assert_eq!(bounded.lease_expires_at, Some(t0 + 2100.0));
    renew.now = t0 + 2100.0;
    assert!(repo.renew_lease(&renew).await.is_err());

    // 4. Auto claim_next_node also caps initial lease_expires_at to initial_activity_deadline_at.
    let auto = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: Some(vec!["t-lease".into()]),
            exclude_task_ids: Vec::new(),
            required_tags: Vec::new(),
            candidates: (0..128)
                .map(|index| pm_domain::ClaimCandidate {
                    node_id: format!("missing-{index}"),
                    version: 1,
                })
                .chain([
                    pm_domain::ClaimCandidate {
                        node_id: "n-auto".into(),
                        version: 999,
                    },
                    pm_domain::ClaimCandidate {
                        node_id: "n-ranked-first".into(),
                        version: 1,
                    },
                    pm_domain::ClaimCandidate {
                        node_id: "n-auto".into(),
                        version: 1,
                    },
                ])
                .collect(),
            agent_id: "Ada:2".into(),
            member_key: "Ada".into(),
            model_id: "test-model".into(),
            model_family: "test".into(),
            harness: "cli".into(),
            harness_version: "1".into(),
            allowed_tiers: Vec::new(),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now: t0,
            max_active_leases_per_member: Some(4),
            available_minutes: None,
            max_verify_attempts: None,
        })
        .await
        .unwrap()
        .expect("claim_next_node should honor preview ranking");
    assert_eq!(auto.node_id, "n-ranked-first");
    assert_eq!(auto.lease_epoch, 5);
    assert_eq!(auto.lease_expires_at, t0 + 600.0);
    assert_eq!(auto.initial_activity_deadline_at, Some(t0 + 600.0));
    let budgets: (Option<f64>, Option<i32>, Option<i64>, i32) = sqlx::query_as(
        "SELECT session_deadline_at, max_verify_attempts, token_budget, verify_attempts_used
         FROM nodes WHERE node_id='n-ranked-first'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(budgets, (None, None, None, 0));
    let prior_session: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions
         WHERE node_id='n-ranked-first' AND lease_epoch=4",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(prior_session, "EXPIRED");

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, tags)
         VALUES ('t-filter', 'Demo.Filter', 'True', '[]', 'lean', '[\"alpha\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('t-filter', 'n-filter', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let filtered = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: None,
            exclude_task_ids: vec!["t-filter".into()],
            required_tags: vec!["alpha".into()],
            candidates: vec![pm_domain::ClaimCandidate {
                node_id: "n-filter".into(),
                version: 1,
            }],
            agent_id: "Ada:3".into(),
            member_key: "Ada".into(),
            model_id: "test-model".into(),
            model_family: "test".into(),
            harness: "cli".into(),
            harness_version: "1".into(),
            allowed_tiers: Vec::new(),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now: t0,
            max_active_leases_per_member: Some(4),
            available_minutes: None,
            max_verify_attempts: None,
        })
        .await
        .unwrap();
    assert!(
        filtered.is_none(),
        "exclusion wins over preferred task and candidate list"
    );

    sqlx::query(
        "UPDATE nodes SET session_deadline_at=$1, max_verify_attempts=1, verify_attempts_used=1
         WHERE node_id='n-presets'",
    )
    .bind(t0 + 900.0)
    .execute(pool.pool())
    .await
    .unwrap();
    let preset = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-presets".into(),
                agent_id: "Ada:3".into(),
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
                available_minutes: Some(30),
                max_verify_attempts: Some(9),
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(preset.session_deadline_at, Some(t0 + 900.0));
    assert_eq!(preset.max_verify_attempts, Some(1));
    assert_eq!(preset.verify_attempts_used, 1);

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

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
