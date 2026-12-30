async fn check_replan_proposals(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
    service: &McpService<PgRepositories>,
    prover_session: &McpSession,
    api: &MockTrustedApi,
) -> (String, String) {
    // 2. Prover cannot set min_tier in child_specs.
    let min_tier_resp = call_tool(
        service,
        prover_session,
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
        service,
        prover_session,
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
        service,
        prover_session,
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
        service,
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
    pm_data::LeaseReclaimer::reclaim_if_leader(repo, 106.5)
        .await
        .unwrap();

    // `replan_node(action="list")` returns full proposal details.
    let list_resp = call_tool(
        service,
        prover_session,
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
    assert_eq!(p1_row["proposer_member"], "Ada");

    (p1_id, p2_id)
}
