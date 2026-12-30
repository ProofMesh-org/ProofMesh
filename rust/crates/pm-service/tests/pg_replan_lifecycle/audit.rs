#[tokio::test]
async fn replan_audit_guards_dag_cycles_verified_staleness_deadlock_and_mock_backend() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };

    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, owner_planner, co_planners) VALUES
         ('t-dag', 'Demo.Dag', 'theorem root_g : True', '[\"Mathlib\"]', 'lean', 'MERGE_FAILED', 'PlanLead', '[]'),
         ('t-mock', 'Demo.Mock', 'theorem mock_g : True', '[\"Mathlib\"]', 'mock', 'ACTIVE', 'PlanLead', '[]'),
         ('t-arch', 'Demo.Arch', 'theorem arch_g : True', '[\"Mathlib\"]', 'lean', 'ARCHIVED', 'PlanLead', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, depends_on, version, replan_count, min_tier, verified_body) VALUES
         ('t-dag', 'r_root', NULL, 'DECOMPOSED', 'theorem root_g : True', '[\"Mathlib\"]', '[]', 1, 0, 'A', NULL),
         ('t-dag', 'r_mid', 'r_root', 'DECOMPOSED', 'True', '[\"Mathlib\"]', '[]', 1, 0, 'A', NULL),
         ('t-dag', 'r_keep', 'r_mid', 'VERIFIED', 'True', '[\"Mathlib\"]', '[\"r_drop\"]', 1, 0, NULL, 'trivial'),
         ('t-dag', 'r_drop', 'r_mid', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL),
         ('t-dag', 'r_open', 'r_root', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 0, 'S', NULL),
         ('t-dag', 'r_maxed', 'r_root', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 5, NULL, NULL),
         ('t-dag', 'deep-1-a', 'r_root', 'VERIFIED', 'True', '[\"Mathlib\"]', '[]', 1, 0, NULL, 'trivial'),
         ('t-mock', 'm_root', NULL, 'OPEN', 'theorem mock_g : True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL),
         ('t-arch', 'a_root', NULL, 'OPEN', 'theorem arch_g : True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge.clone()),
    );
    let planner_svc = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge.clone());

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

    preflight::check_graph_and_input_guards(&api, &service, &planner_session, &prover_session)
        .await;

    // 6. Proposal targeting a node that subsequently became VERIFIED (same v1!)
    //    auto-supersedes and MUST NOT wipe out `verified_body`.
    let prop_ver = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_v1", "statement": "True"}],
            "glue_proof": "exact c_v1",
            "rationale": "proposed while OPEN"
        }),
        211.0,
    )
    .await;
    assert_eq!(prop_ver["result"]["isError"], false, "{prop_ver}");
    let pv_id = decode_tool_json(&prop_ver)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    sqlx::query(
        "UPDATE nodes SET status = 'VERIFIED', verified_body = 'trivial' WHERE node_id = 'r_open'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let enqueues_before_stale = api.enqueue_count();
    let stale_ver_err = planner_svc
        .approve_replan_proposal(&planner_actor, Some("t-dag"), &pv_id, "late", 212.0)
        .await;
    assert!(matches!(stale_ver_err, Err(DomainError::Conflict(_))));
    assert_eq!(api.enqueue_count(), enqueues_before_stale);
    let (node_st, body): (String, Option<String>) =
        sqlx::query_as("SELECT status, verified_body FROM nodes WHERE node_id = 'r_open'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(node_st, "VERIFIED");
    assert_eq!(body.as_deref(), Some("trivial"));
    let pv_st: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&pv_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(pv_st, "SUPERSEDED");

    // 7. Concurrent approve + reject never deadlocks (`40P01`) and exactly one wins.
    //    Also tests `parent.min_tier` inheritance ('S') on hard child & `MERGE_FAILED -> ACTIVE` reopen!
    sqlx::query("UPDATE nodes SET status = 'OPEN', verified_body = NULL WHERE node_id = 'r_open'")
        .execute(pool.pool())
        .await
        .unwrap();
    let prop_race = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_hard_inherit", "statement": "True", "difficulty": "hard"}],
            "glue_proof": "exact c_hard_inherit",
            "rationale": "race test"
        }),
        213.0,
    )
    .await;
    assert_eq!(prop_race["result"]["isError"], false, "{prop_race}");
    let race_id = decode_tool_json(&prop_race)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    let reject_input = pm_domain::RejectReplanProposalInput {
        proposal_id: race_id.clone(),
        review_note: "concurrent reject".into(),
        small_case: String::new(),
        counterexample: String::new(),
    };
    let (ap_res, rj_res) = tokio::join!(
        planner_svc.approve_replan_proposal(&planner_actor, Some("t-dag"), &race_id, "ok", 214.0),
        planner_svc.reject_replan_proposal_for_task(
            &planner_actor,
            Some("t-dag"),
            reject_input,
            214.0
        ),
    );
    match (&ap_res, &rj_res) {
        (Ok(_), Err(DomainError::Conflict(_))) => {
            let inherited: Option<String> =
                sqlx::query_scalar("SELECT min_tier FROM nodes WHERE node_id = 'c_hard_inherit'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(inherited.as_deref(), Some("S"));
            let task_st: String =
                sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = 't-dag'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(task_st, "ACTIVE");
        }
        (Err(DomainError::Conflict(_)), Ok(_)) => {
            // Re-run a clean approve on a fresh proposal to also verify inheritance + MERGE_FAILED -> ACTIVE.
            let p2 = call_tool(
                &service,
                &prover_session,
                "replan_node",
                json!({
                    "action": "propose",
                    "node_id": "r_open",
                    "child_specs": [{"node_id": "c_hard_inherit", "statement": "True", "difficulty": "hard"}],
                    "glue_proof": "exact c_hard_inherit",
                    "rationale": "post-race inherit test"
                }),
                215.0,
            )
            .await;
            let p2_id = decode_tool_json(&p2)["proposal_id"]
                .as_str()
                .unwrap()
                .to_string();
            planner_svc
                .approve_replan_proposal(&planner_actor, Some("t-dag"), &p2_id, "ok", 216.0)
                .await
                .unwrap();
            let inherited: Option<String> =
                sqlx::query_scalar("SELECT min_tier FROM nodes WHERE node_id = 'c_hard_inherit'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(inherited.as_deref(), Some("S"));
            let task_st: String =
                sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = 't-dag'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(task_st, "ACTIVE");
        }
        other => panic!("expected exactly one winner without deadlock, got: {other:?}"),
    }

    // 8. `mock` backend replan succeeds without external Lean enqueue while validating imports.
    let enqueues_before_mock = api.enqueue_count();
    let bad_mock_import = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "m_root",
            "child_specs": [{"node_id": "m_c1", "statement": "True", "imports": ["Forbidden.Mod"]}],
            "glue_proof": "exact m_c1",
            "rationale": "mock bad import"
        }),
        220.0,
    )
    .await;
    assert_eq!(
        bad_mock_import["result"]["isError"], true,
        "{bad_mock_import}"
    );

    let mock_ok = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "m_root",
            "child_specs": [{"node_id": "m_c1", "statement": "True", "depends_on": []}],
            "glue_proof": "exact m_c1"
        }),
        221.0,
    )
    .await;
    assert_eq!(mock_ok["result"]["isError"], false, "{mock_ok}");
    assert_eq!(
        api.enqueue_count(),
        enqueues_before_mock,
        "mock backend must not enqueue external Lean jobs"
    );

    // 9. Legacy v3 replan_proposals rows (missing optional fields, `id`/`title`
    //    aliases, structured object `hypothesis_changes`, double-encoded JSON
    //    strings, and bare statement strings) must list/reject cleanly, fail fast
    //    on approval when node_id is missing/invalid, and approve cleanly when valid.
    let m_ver: i32 = sqlx::query_scalar("SELECT version FROM nodes WHERE node_id = 'm_root'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES
         (
             'rp_legacy_bare', 't-mock', 'm_root', 'Ada',
             'PENDING', '[]', '[]',
             '[\"True\", {\"title\":\"q0 = 6257\",\"statement\":\"True\"}]',
             'trivial', '', 'legacy bare string spec', $1, 222.0
         ),
         (
             'rp_legacy_minimal', 't-mock', 'm_root', 'Ada',
             'PENDING', '[]', '[]',
             '[{\"id\":\"m_legacy_1\",\"statement\":\"True\",\"min_tier\":null,\"hypothesis_changes\":[{\"kind\":\"weakened\",\"before\":\"old\",\"after\":\"new\"}]}, \"{\\\"node_id\\\":\\\"m_legacy_2\\\",\\\"statement\\\":\\\"True\\\"}\"]',
             'exact m_legacy_1', '', 'legacy minimal object spec', $1, 223.0
         )",
    )
    .bind(m_ver)
    .execute(pool.pool())
    .await
    .unwrap();

    let listed_legacy = planner_svc
        .list_replan_proposals("t-mock", Some("PENDING"))
        .await
        .expect("listing legacy proposals must not fail");
    assert_eq!(listed_legacy.len(), 2);

    let mcp_listed_legacy = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-mock", "status": "PENDING"}),
        223.5,
    )
    .await;
    assert_eq!(
        mcp_listed_legacy["result"]["isError"], false,
        "{mcp_listed_legacy}"
    );

    let enqueues_before_legacy = api.enqueue_count();
    let bad_legacy_approve = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-mock"),
            "rp_legacy_bare",
            "reject invalid legacy ids",
            224.0,
        )
        .await;
    assert!(
        matches!(bad_legacy_approve, Err(DomainError::BadRequest(_))),
        "expected BadRequest for bare-string legacy proposal, got {bad_legacy_approve:?}"
    );
    assert_eq!(
        api.enqueue_count(),
        enqueues_before_legacy,
        "invalid legacy proposal must fail fast before verifier dispatch"
    );

    planner_svc
        .reject_replan_proposal_for_task(
            &planner_actor,
            Some("t-mock"),
            pm_domain::RejectReplanProposalInput {
                proposal_id: "rp_legacy_bare".into(),
                review_note: "superseded legacy format".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            224.5,
        )
        .await
        .expect("direct planner rejection");
    let bare_status: String = sqlx::query_scalar(
        "SELECT status FROM replan_proposals WHERE proposal_id = 'rp_legacy_bare'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(bare_status, "REJECTED");

    planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-mock"),
            "rp_legacy_minimal",
            "approve legacy minimal",
            225.0,
        )
        .await
        .expect("legacy minimal proposal with valid node_ids should approve");
    let legacy_nodes: Vec<(String, String)> = sqlx::query_as(
        "SELECT node_id, difficulty FROM nodes
         WHERE node_id IN ('m_legacy_1', 'm_legacy_2')
         ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        legacy_nodes,
        vec![
            ("m_legacy_1".to_string(), "normal".to_string()),
            ("m_legacy_2".to_string(), "normal".to_string()),
        ]
    );

    pool.close().await;
    cleanup.finish().await;
}
