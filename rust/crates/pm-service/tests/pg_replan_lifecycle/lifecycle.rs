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
    let tiers = repo
        .init_model_tiers(&[], &Default::default())
        .await
        .unwrap();
    let live = pm_service::live::LiveService::new(
        (),
        (),
        &Default::default(),
        pm_service::live::tiers::TierConfig::new(tiers),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(planner_tools)
        .with_external_verifier(bridge.clone()),
    );
    let planner_svc = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge.clone());

    // 2. Prover cannot set min_tier in child_specs.
    let min_tier_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n_root",
            "child_specs": [{"node_id": "n_bad_tier", "statement": "True", "min_tier": "S"}],
            "glue_proof": "exact n_bad_tier",
            "rationale": "prover should not set min_tier"
        }),
        101.0,
    )
    .await;
    assert_eq!(min_tier_resp["error"]["code"], -32003, "{min_tier_resp}");

    // 3. Rejected Lean glue proof surfaces diagnostics and inserts 0 rows.
    api.set_status(TrustedJobStatus::Completed {
        outcome: "failed".into(),
        trusted: true,
        failure_class: Some("proof_rejected".into()),
        verified: false,
        receipt_json: json!({"detail": "unknown identifier 'missing_lemma'"}),
    });
    let rejected_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True"}],
            "glue_proof": "exact missing_lemma",
            "rationale": "bad glue test"
        }),
        102.0,
    )
    .await;
    assert_eq!(rejected_resp["result"]["isError"], true, "{rejected_resp}");
    let rejected_body = decode_tool_json(&rejected_resp);
    assert_eq!(rejected_body["ok"], false);
    assert_eq!(rejected_body["verified"], false);
    assert!(rejected_body["diagnostic"]
        .as_str()
        .unwrap()
        .contains("missing_lemma"));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    // 4. Valid Lean glue proposal inserts full PENDING row and list returns all fields.
    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
    let propose_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True", "difficulty": "hard"}],
            "glue_proof": "by exact n_keep",
            "glue_helpers": "lemma aux_glue : True := trivial",
            "rationale": "preserve verified n_keep and replace n_drop",
            "model_id": "gemini-4-neon",
            "harness": "antigravity"
        }),
        105.0,
    )
    .await;
    assert_eq!(propose_resp["result"]["isError"], false, "{propose_resp}");
    let proposed = decode_tool_json(&propose_resp);
    let p1_id = proposed["proposal_id"].as_str().unwrap().to_string();
    assert!(p1_id.starts_with("rp_"), "{proposed}");
    assert_eq!(proposed["status"], "PENDING");
    assert_eq!(proposed["target_version"], 1);
    let assembled_src = api.last_source();
    assert!(
        assembled_src.contains("n_keep") && assembled_src.contains("n_new_1"),
        "expected both kept and new children bound in Lean glue source:\n{assembled_src}"
    );

    // Propose a competing PENDING proposal on the same node from a second prover.
    let prover2_session = McpSession::from_auth(AuthContext {
        member_id: Some("Grace".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let propose2_resp = call_tool(
        &service,
        &prover2_session,
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_alt_1", "statement": "True"}],
            "glue_proof": "by exact n_keep",
            "rationale": "competing proposal"
        }),
        106.0,
    )
    .await;
    assert_eq!(propose2_resp["result"]["isError"], false, "{propose2_resp}");
    let p2_id = decode_tool_json(&propose2_resp)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Background reclaim running between propose and approve MUST keep
    // version-matching PENDING proposals targeting DECOMPOSED nodes.
    pm_data::LeaseReclaimer::reclaim_if_leader(&repo, 106.5)
        .await
        .unwrap();

    // `replan_node(action="list")` returns full proposal details.
    let list_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-replan", "status": "PENDING"}),
        107.0,
    )
    .await;
    assert_eq!(list_resp["result"]["isError"], false, "{list_resp}");
    let listed = decode_tool_json(&list_resp);
    let proposals = listed["proposals"].as_array().unwrap();
    assert_eq!(proposals.len(), 2);
    let p1_row = proposals
        .iter()
        .find(|p| p["proposal_id"] == p1_id)
        .expect("p1 listed");
    assert_eq!(p1_row["keep_children"], json!(["n_keep"]));
    assert_eq!(p1_row["child_specs"][0]["node_id"], "n_new_1");
    assert_eq!(p1_row["glue_proof"], "by exact n_keep");
    assert_eq!(p1_row["glue_helpers"], "lemma aux_glue : True := trivial");
    assert_eq!(p1_row["proposer_model_id"], "gemini-4-neon");
    assert_eq!(p1_row["proposer_tier"], "S");
    assert_eq!(p1_row["proposer_harness"], "antigravity");

    // The author has since gained review privileges in another session. Neither
    // decision is allowed, even for an administrator or a case variant of the ID.
    assert_eq!(p1_row["proposer_member"], "Ada");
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

    // Simulate a slow worker and a retry from an independent Host. Keep the
    // original proposal, lease, verified sibling and version until a signed pass.
    let before = api.enqueue_count();
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let pending = planner_svc
        .approve_replan_proposal(&planner_actor, Some("t-replan"), &p1_id, "", 109.1)
        .await
        .unwrap();
    assert_eq!(pending["error_code"], "REPLAN_VERIFICATION_PENDING");
    assert_eq!(pending["proposal_id"], p1_id);
    assert_eq!(pending["proposal_status"], "PENDING");
    assert_eq!(pending["retryable"], true);
    assert_eq!(api.enqueue_count(), before + 1);
    let req = api.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(pending["request_id"], req.request_id);
    assert_eq!(req.delivery_id, req.request_id);

    api.set_status(TrustedJobStatus::Pending {
        state: "leased".into(),
    });
    let restarted = PlannerWriteService::new(repo.clone()).with_external_verifier(Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone()),
    ));
    let second = restarted
        .approve_replan_proposal(&planner_actor, Some("t-replan"), &p1_id, "new note", 109.2)
        .await
        .unwrap();
    assert_eq!(pending, second);
    assert_eq!(api.enqueue_count(), before + 1);
    let state: (String, i32, String, String) = sqlx::query_as(
        "SELECT p.status, n.version, k.status, d.status FROM replan_proposals p
         JOIN nodes n ON n.node_id = p.target_node_id
         JOIN nodes k ON k.node_id = 'n_keep'
         JOIN nodes d ON d.node_id = 'n_drop'
         WHERE p.proposal_id = $1",
    )
    .bind(&p1_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        state,
        ("PENDING".into(), 1, "VERIFIED".into(), "LEASED".into())
    );

    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
    let approved = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-replan"),
            &p1_id,
            "clean decomposition",
            110.0,
        )
        .await
        .expect("direct planner approval");
    assert_eq!(api.enqueue_count(), before + 1);
    assert_eq!(approved["status"], "DECOMPOSED");
    assert_eq!(approved["version"], 2);
    assert_eq!(approved["proposal_status"], "APPROVED");
    assert_eq!(approved["kept_children"], json!(["n_keep"]));
    assert_eq!(approved["pruned_children"], json!(["n_drop"]));
    assert_eq!(approved["new_children"], json!(["n_new_1"]));

    // Check DB invariants: n_keep stays VERIFIED, n_drop is PRUNED, active session released,
    // n_new_1 is OPEN, p1 is APPROVED, competing p2 is SUPERSEDED.
    let keep_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_keep'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(keep_status, "VERIFIED");
    let drop_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_drop'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(drop_status, "PRUNED");
    let sess_outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n_drop' LIMIT 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(sess_outcome, "FORCE_RELEASED");
    let new_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_new_1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(new_status, "OPEN");
    let p2_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p2_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p2_status, "SUPERSEDED");

    // 6. Stale proposal targeting v1 (while n_root is now v2) auto-supersedes without Lean call.
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES (
             'rp_stale_v1', 't-replan', 'n_root', 'Ada',
             'PENDING', '[\"n_keep\"]', '[]', '[]',
             'exact n_keep', '', 'old v1 proposal', 1, 100.0
         )",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let before_enqueues = api.enqueue_count();
    let stale_err = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-replan"),
            "rp_stale_v1",
            "try stale",
            115.0,
        )
        .await;
    assert!(
        matches!(stale_err, Err(DomainError::Conflict(_))),
        "{stale_err:?}"
    );
    assert_eq!(
        api.enqueue_count(),
        before_enqueues,
        "stale proposal must not dispatch to Lean verifier"
    );
    let stale_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp_stale_v1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stale_status, "SUPERSEDED");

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
