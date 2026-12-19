use super::*;

/// #411 §2.3: taking over an expired lease in place (`LEASED -> LEASED`) must start a
/// fresh participant budget round. `clear_participant_budget` only fires when the node
/// leaves `LEASED`, so `claim_node` has to reset the per-participant budget columns
/// itself; otherwise the new prover silently inherits the previous prover's
/// `session_deadline_at`, `max_verify_attempts`, `token_budget` and already consumed
/// `verify_attempts_used`.
#[tokio::test]
async fn postgres_expired_lease_takeover_resets_participant_budget() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_takeover_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));

    let now = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, priority)
         VALUES ($1, $2, 'True', '[]', 'lean', 10)",
    )
    .bind("task_takeover")
    .bind("Takeover.Task")
    .execute(pool.pool())
    .await
    .expect("seed task");
    let budget = async || {
        sqlx::query_as::<_, (Option<i32>, Option<f64>, Option<i64>, i32)>(
            "SELECT max_verify_attempts, session_deadline_at, token_budget, verify_attempts_used
             FROM nodes WHERE node_id = 'takeover_node'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap()
    };
    let claim = |member: &str, now, force| ClaimNodeRequest {
        node_id: "takeover_node".into(),
        agent_id: format!("{member}:1"),
        member_key: member.into(),
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 300.0,
        planner_override: force,
        force_takeover: force,
        now,
        ..Default::default()
    };
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports, max_verify_attempts)
         VALUES ('task_takeover', 'takeover_node', 'OPEN', 'True', '[]', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let first = repo.claim_node(&claim("ada", now, false)).await.unwrap();
    assert_eq!(
        budget().await.0,
        Some(1),
        "fresh claim preserves the preset"
    );

    let use_budget = async || {
        sqlx::query(
            "UPDATE nodes
             SET max_verify_attempts = 1, session_deadline_at = $1, token_budget = 4096,
                 verify_attempts_used = 1
             WHERE node_id = 'takeover_node'",
        )
        .bind(now + 600.0)
        .execute(pool.pool())
        .await
        .unwrap();
    };
    use_budget().await;
    repo.renew_lease(&RenewLeaseRequest {
        node_id: first.node_id.clone(),
        agent_id: first.claimed_by.clone(),
        lease_epoch: Some(first.lease_epoch),
        lease_ttl_seconds: 30.0,
        now: now + 1.0,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(matches!(
        repo.claim_node(&claim("bob", now + 2.0, false)).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(
        budget().await,
        (Some(1), Some(now + 600.0), Some(4096), 1),
        "a renewal and a rejected claim must not reset the current round"
    );

    let second = repo
        .claim_node(&claim("bob", now + 100.0, false))
        .await
        .unwrap();
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);
    assert_eq!(budget().await, (None, None, None, 0), "expired takeover");
    // The new participant can actually spend its own round.
    let draft = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            operation: "verify_draft".into(),
            node_id: "takeover_node".into(),
            agent_id: "bob:1".into(),
            member_id: "bob".into(),
            authenticated_member: Some("bob".into()),
            instance_session: None,
            caller_role: Some("prover".into()),
            lease_epoch: Some(second.lease_epoch),
            submission_id: Some("sub_takeover_1".into()),
            explicit_submission: true,
            request_digest: "takeover_digest_1".into(),
            request_json: r#"{"proof_body":"by sorry","helpers":""}"#.into(),
            lease_ttl_seconds: 600.0,
            now: now + 105.0,
        })
        .await
        .expect("new participant must be able to reserve a draft attempt");
    assert_eq!(draft.status, "QUEUED");

    use_budget().await;
    let planner = repo
        .claim_node(&claim("plan", now + 110.0, true))
        .await
        .unwrap();
    assert_eq!(planner.lease_epoch, second.lease_epoch + 1);
    assert_eq!(budget().await, (None, None, None, 0), "forced takeover");
    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
