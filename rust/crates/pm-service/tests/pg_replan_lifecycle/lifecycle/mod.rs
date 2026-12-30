include!("proposals.rs");
include!("approval.rs");

#[tokio::test]
async fn full_native_replan_proposal_and_child_preserving_execution_lifecycle() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };

    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner, co_planners)
         VALUES ('t-replan', 'Demo.Replan', 'theorem root_goal : True', '[\"Mathlib\"]', 'lean', 'PlanLead', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, version, replan_count) VALUES
         ('t-replan', 'n_root', NULL, 'DECOMPOSED', 'theorem root_goal : True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_keep', 'n_root', 'VERIFIED', 'True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_drop', 'n_root', 'LEASED', 'True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_ext_shared', NULL, 'VERIFIED', 'True', '[\"Mathlib\"]', 1, 0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id, node_id, node_version, lease_epoch, agent_id, member_key, started_at, last_activity_at, outcome)
         VALUES ('t-replan', 'n_drop', 1, 1, 'Bob:1', 'Bob', 10.0, 20.0, 'ACTIVE')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let prover_session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let planner_session = McpSession::from_auth(AuthContext {
        member_id: Some("PlanLead".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let planner_actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("PlanLead".into()),
    };

    // 1. Fail closed when external verifier is not configured.
    let unwired_service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"))),
    );
    let unwired_resp = call_tool(
        &unwired_service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True"}],
            "glue_proof": "exact n_keep",
            "rationale": "keep verified branch and replace stalled branch"
        }),
        100.0,
    )
    .await;
    assert_eq!(unwired_resp["result"]["isError"], true, "{unwired_resp}");
    assert!(
        unwired_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{unwired_resp}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    // Wire mock trusted verifier bridge into MCP + PlannerTools + PlannerWriteService.
    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = McpService::new(
        repo.clone(),
        catalog_config(&repo)
            .await
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge.clone()),
    );
    let planner_svc = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge.clone());

    let (p1_id, p2_id) =
        check_replan_proposals(&pool, &repo, &service, &prover_session, &api).await;

    // The author has since gained review privileges in another session. Neither
    // decision is allowed, even for an administrator or a case variant of the ID.
    let before_self_review = api.enqueue_count();
    let author = PlannerActor {
        role: "admin".into(),
        member_id: Some("aDa".into()),
    };
    let approval = planner_svc
        .approve_replan_proposal(&author, Some("t-replan"), &p1_id, "", 107.5)
        .await;
    assert!(matches!(approval, Err(DomainError::Forbidden(s)) if s == "self_review_forbidden"));
    let rejection = planner_svc
        .reject_replan_proposal_for_task(
            &author,
            Some("t-replan"),
            pm_domain::RejectReplanProposalInput {
                proposal_id: p1_id.clone(),
                review_note: "own proposal".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            107.6,
        )
        .await;
    assert!(matches!(rejection, Err(DomainError::Forbidden(s)) if s == "self_review_forbidden"));
    assert_eq!(api.enqueue_count(), before_self_review);

    // Wrong task_id on HTTP-style approve returns NotFound.
    let wrong_task = planner_svc
        .approve_replan_proposal(&planner_actor, Some("other-task"), &p1_id, "ok", 108.0)
        .await;
    assert!(matches!(wrong_task, Err(DomainError::NotFound(_))));

    // 5. Review is no longer a public MCP tool. Approve via the Web route's planner service.
    let retired_review = call_tool(
        &service,
        &planner_session,
        "review_replan_proposal",
        json!({"proposal_id": p1_id, "decision": "approve"}),
        109.0,
    )
    .await;
    assert_eq!(retired_review["error"]["code"], -32602, "{retired_review}");

    check_replan_approval(
        &pool,
        &repo,
        &api,
        &planner_svc,
        &planner_actor,
        &p1_id,
        &p2_id,
    )
    .await;

    execution::check_shared_children_and_bare_reset(
        &pool,
        &service,
        &planner_session,
        &prover_session,
    )
    .await;

    pool.close().await;
    cleanup.finish().await;
}
