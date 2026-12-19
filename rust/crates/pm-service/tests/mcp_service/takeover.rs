use super::*;

/// #411 §2.3: an in-place takeover of an expired lease must start a fresh participant
/// budget round. `LEASED -> LEASED` never fires `clear_participant_budget`, so the new
/// prover would otherwise inherit the previous prover's exhausted draft budget.
#[tokio::test]
async fn expired_lease_takeover_starts_a_fresh_budget_round() {
    let now = 1_700_000_000.0;
    let repo = MockNodeWriteRepo::new();
    repo.seed(|s| {
        s.tasks.insert(
            "t-takeover".into(),
            MockProofTask {
                task_id: "t-takeover".into(),
                ..Default::default()
            },
        );
        s.nodes.insert(
            "n-expired".into(),
            MockProofNode {
                node_id: "n-expired".into(),
                task_id: "t-takeover".into(),
                statement: "True".into(),
                seq: 1,
                status: "LEASED".into(),
                claimed_by: Some("ada:1".into()),
                lease_epoch: 1,
                lease_expires_at: Some(now + 30.0),
                initial_activity_deadline_at: Some(now + 30.0),
                session_deadline_at: Some(now + 60.0),
                max_verify_attempts: Some(1),
                verify_attempts_used: 1,
                ..Default::default()
            },
        );
    });

    let svc = McpService::new(repo.clone(), McpConfig::default());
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
}

/// #411 §2.3: a planner `force_takeover` of a live lease stays `LEASED` as well, so it
/// must start a fresh participant budget round too.
#[tokio::test]
async fn planner_force_takeover_starts_a_fresh_budget_round() {
    let now = 1_700_000_000.0;
    let repo = MockNodeWriteRepo::new();
    repo.seed(|s| {
        s.tasks.insert(
            "t-force".into(),
            MockProofTask {
                task_id: "t-force".into(),
                ..Default::default()
            },
        );
        s.nodes.insert(
            "n-live-budget".into(),
            MockProofNode {
                node_id: "n-live-budget".into(),
                task_id: "t-force".into(),
                statement: "True".into(),
                seq: 1,
                status: "LEASED".into(),
                claimed_by: Some("ada:1".into()),
                lease_epoch: 1,
                lease_expires_at: Some(now + 600.0),
                initial_activity_deadline_at: Some(now + 300.0),
                session_deadline_at: Some(now + 600.0),
                max_verify_attempts: Some(1),
                verify_attempts_used: 1,
                ..Default::default()
            },
        );
    });

    let svc = McpService::new(repo.clone(), McpConfig::default());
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

    repo.seed(|s| {
        let node = s.nodes.get("n-live-budget").expect("node still present");
        assert_eq!(
            node.max_verify_attempts, None,
            "force_takeover must not inherit max_verify_attempts"
        );
        assert_eq!(
            node.session_deadline_at, None,
            "force_takeover must not inherit session_deadline_at"
        );
        assert_eq!(
            node.verify_attempts_used, 0,
            "force_takeover must not inherit consumed verify_attempts_used"
        );
    });
}
