use super::*;

/// #411 §2.3: an in-place takeover of an expired lease must start a fresh participant
/// budget round. `LEASED -> LEASED` never fires `clear_participant_budget`, so the new
/// prover would otherwise inherit the previous prover's exhausted draft budget.
#[tokio::test]
async fn expired_lease_takeover_starts_a_fresh_budget_round() {
    let Some(fx) = PgMcpFixture::new().await else {
        return;
    };
    let now = 1_700_000_000.0;
    fx.seed_task(TaskSeed {
        task_id: "t-takeover".into(),
        ..Default::default()
    })
    .await;
    fx.seed_node(NodeSeed {
        node_id: "n-expired".into(),
        task_id: "t-takeover".into(),
        statement: "True".into(),
        status: "LEASED".into(),
        claimed_by: Some("ada:1".into()),
        lease_epoch: 1,
        lease_expires_at: Some(now + 30.0),
        initial_activity_deadline_at: Some(now + 30.0),
        session_deadline_at: Some(now + 60.0),
        max_verify_attempts: Some(1),
        verify_attempts_used: 1,
        ..Default::default()
    })
    .await;

    let svc = McpService::new(fx.repo.clone(), McpConfig::default());
    let bob = McpSession::from_auth(auth_for("bob", "prover"));

    let claim_reply = unwrap_reply(
        svc.dispatch(
            &bob,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "claim_node",
                "arguments": {"node_id": "n-expired", "agent_id": "bob:1"}
            }}),
            now + 100.0,
        )
        .await,
    );
    assert_ne!(
        claim_reply["result"]["isError"],
        json!(true),
        "claim_node must take over the expired lease: {claim_reply}"
    );
    let lease = tool_json(&claim_reply);
    assert_eq!(lease["lease_epoch"], 2);
    assert_eq!(lease["claimed_by"], "bob:1");

    let draft_reply = unwrap_reply(
        svc.dispatch(
            &bob,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "verify_draft",
                "arguments": {
                    "node_id": "n-expired",
                    "agent_id": "bob:1",
                    "lease_epoch": 2,
                    "submission_id": "takeover-sub-1",
                    "proof_body": "by trivial"
                }
            }}),
            now + 105.0,
        )
        .await,
    );
    assert_ne!(
        draft_reply["result"]["isError"],
        json!(true),
        "new participant must be able to reserve a draft attempt: {draft_reply}"
    );
    let draft = tool_json(&draft_reply);
    assert_eq!(draft["status"], "QUEUED");
    fx.finish().await;
}

/// #411 §2.3: a planner `force_takeover` of a live lease stays `LEASED` as well, so it
/// must start a fresh participant budget round too.
#[tokio::test]
async fn planner_force_takeover_starts_a_fresh_budget_round() {
    let Some(fx) = PgMcpFixture::new().await else {
        return;
    };
    let now = 1_700_000_000.0;
    fx.seed_task(TaskSeed {
        task_id: "t-force".into(),
        ..Default::default()
    })
    .await;
    fx.seed_node(NodeSeed {
        node_id: "n-live-budget".into(),
        task_id: "t-force".into(),
        statement: "True".into(),
        status: "LEASED".into(),
        claimed_by: Some("ada:1".into()),
        lease_epoch: 1,
        lease_expires_at: Some(now + 600.0),
        initial_activity_deadline_at: Some(now + 300.0),
        session_deadline_at: Some(now + 600.0),
        max_verify_attempts: Some(1),
        verify_attempts_used: 1,
        ..Default::default()
    })
    .await;

    let svc = McpService::new(fx.repo.clone(), McpConfig::default());
    let planner = McpSession::from_auth(auth_for("plan", "planner"));

    let claim_reply = unwrap_reply(
        svc.dispatch(
            &planner,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "claim_node",
                "arguments": {
                    "node_id": "n-live-budget",
                    "agent_id": "plan:1",
                    "force_takeover": true
                }
            }}),
            now + 10.0,
        )
        .await,
    );
    assert_ne!(
        claim_reply["result"]["isError"],
        json!(true),
        "planner force_takeover must succeed: {claim_reply}"
    );
    let lease = tool_json(&claim_reply);
    assert_eq!(lease["lease_epoch"], 2);
    assert_eq!(lease["claimed_by"], "plan:1");

    let (max_verify_attempts, session_deadline_at, verify_attempts_used): (
        Option<i32>,
        Option<f64>,
        i32,
    ) = sqlx::query_as(
        "SELECT max_verify_attempts, session_deadline_at, verify_attempts_used \
         FROM nodes WHERE node_id = 'n-live-budget'",
    )
    .fetch_one(fx.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        max_verify_attempts, None,
        "force_takeover must not inherit max_verify_attempts"
    );
    assert_eq!(
        session_deadline_at, None,
        "force_takeover must not inherit session_deadline_at"
    );
    assert_eq!(
        verify_attempts_used, 0,
        "force_takeover must not inherit consumed verify_attempts_used"
    );
    fx.finish().await;
}
