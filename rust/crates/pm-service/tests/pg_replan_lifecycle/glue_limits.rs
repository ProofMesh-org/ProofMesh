#[tokio::test]
async fn glue_decomposition_and_replan_enforce_2mib_limit_and_deduct_pruned_nodes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let big_body = format!("by\n  -- {}\n  trivial", "a".repeat(1_900_000));
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t-size','Demo.Size','True','[]','lean','Lead'),
                ('t-shrink','Demo.Shrink','True','[]','lean','Lead')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,version,status,statement,imports,verified_body,claimed_by,lease_expires_at,lease_epoch)
         VALUES ('t-size','sz_root',NULL,1,'DECOMPOSED','True','[]',NULL,NULL,NULL,0),
                ('t-size','sz_big','sz_root',1,'VERIFIED','True','[]',$1,NULL,NULL,0),
                ('t-size','sz_leaf','sz_root',1,'LEASED','1 + 1 = 2','[]',NULL,'Ada:1',500.0,1),
                ('t-shrink','sh_root',NULL,1,'DECOMPOSED','True','[]',NULL,NULL,NULL,0),
                ('t-shrink','sh_old_big','sh_root',1,'VERIFIED','True','[]',$1,NULL,NULL,0)",
    )
    .bind(&big_body)
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let mut cfg = McpConfig::default()
        .with_planner_tools(planner_tools)
        .with_external_verifier(bridge);
    cfg.native_decomposition = true;
    let service = McpService::new(repo.clone(), cfg);
    let prover = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });

    let heavy_glue = format!("by\n  -- {}\n  exact c_over", "b".repeat(250_000));
    let oversized_single_node_glue =
        format!("by\n  -- {}\n  exact c_over", "b".repeat(2 * 1024 * 1024));
    let before_enqueues = api.enqueue_count();

    // 1. Single-node decomposition glue exceeding 2 MiB is still rejected before enqueueing.
    let decomp_node_over = call_tool(
        &service,
        &prover,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "sz_leaf",
            "agent_id": "Ada:1",
            "lease_epoch": 1,
            "submission_id": "sub_decomp_node_over",
            "child_specs": [
                {"node_id": "c_over", "statement": "0 + 2 = 2"},
                {"node_id": "c_over_2", "statement": "2 = 2"}
            ],
            "glue_proof": oversized_single_node_glue
        }),
        99.0,
    )
    .await;
    assert_eq!(
        decomp_node_over["result"]["isError"], true,
        "{decomp_node_over}"
    );
    let err_text = decomp_node_over["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        err_text.contains("2097152") || err_text.contains("2 MiB"),
        "{decomp_node_over}"
    );
    assert_eq!(
        api.enqueue_count(),
        before_enqueues,
        "oversized single-node glue must never enqueue to external verifier"
    );

    // 2. A replan must include the surviving sz_big in its projection.
    let heavy_replan_glue = format!("by\n  -- {}\n  exact c_over_replan", "b".repeat(250_000));
    let rejected = call_tool(
        &service,
        &prover,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "sz_leaf",
            "child_specs": [{"node_id": "c_over_replan", "statement": "True"}],
            "glue_proof": heavy_replan_glue,
            "rationale": "multi-file task replan"
        }),
        100.0,
    )
    .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    let error = decode_tool_json(&rejected);
    assert_eq!(error["error_code"], "REPLAN_SOURCE_BUDGET_EXCEEDED");
    assert!(error["current_bytes"].as_u64().unwrap() < 2_097_152);
    assert!(error["projected_bytes"].as_u64().unwrap() > 2_097_152);
    assert_eq!(api.enqueue_count(), before_enqueues);

    // 3. Decomposition glue pushing whole task above 2 MiB (while the node itself
    //    is <= 2 MiB) is now accepted because oversized tasks auto-promote to
    //    multi-file Lake verification at merge time.
    let decomp_ok = call_tool(
        &service,
        &prover,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "sz_leaf",
            "agent_id": "Ada:1",
            "lease_epoch": 1,
            "submission_id": "sub_decomp_over",
            "child_specs": [
                {"node_id": "c_over", "statement": "0 + 2 = 2"},
                {"node_id": "c_over_2", "statement": "2 = 2"}
            ],
            "glue_proof": heavy_glue
        }),
        101.0,
    )
    .await;
    assert_eq!(decomp_ok["result"]["isError"], false, "{decomp_ok}");
    let after_decomp = api.enqueue_count();
    assert!(
        after_decomp > before_enqueues,
        "decomposition above whole-task 2 MiB must enqueue to verifier"
    );

    // 4. Replan pruning the 1.9 MiB child (`sh_old_big`) also succeeds.
    let padded_shrink_glue = format!("by\n  -- {}\n  exact sh_small", "c".repeat(250_000));
    let shrink_ok = call_tool(
        &service,
        &prover,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "sh_root",
            "keep_children": [],
            "child_specs": [{"node_id": "sh_small", "statement": "True"}],
            "glue_proof": padded_shrink_glue,
            "rationale": "replace oversized child with compact split"
        }),
        102.0,
    )
    .await;
    assert_eq!(shrink_ok["result"]["isError"], false, "{shrink_ok}");
    assert_eq!(api.enqueue_count(), after_decomp + 1);

    pool.close().await;
    cleanup.finish().await;
}
