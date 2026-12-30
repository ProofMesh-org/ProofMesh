use super::*;

pub(super) async fn check_graph_and_input_guards(
    api: &MockTrustedApi,
    service: &McpService<PgRepositories>,
    planner_session: &McpSession,
    prover_session: &McpSession,
) {
    // 1. Ancestor cycle via shared_child_ids (`r_mid` sharing its parent `r_root`) fails pre-Lean.
    let before = api.enqueue_count();
    let anc_cycle = call_tool(
        service,
        planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "r_mid",
            "shared_child_ids": ["r_root"],
            "glue_proof": "exact r_root"
        }),
        200.0,
    )
    .await;
    assert_eq!(anc_cycle["result"]["isError"], true, "{anc_cycle}");
    assert_eq!(
        api.enqueue_count(),
        before,
        "ancestor cycle must be rejected during preflight before Lean enqueue"
    );

    // 2. Mutual sibling depends_on cycle (`c1 <-> c2`) & parent cycle (`c1 -> r_open`) fail pre-Lean.
    for bad_specs in [
        json!([
            {"node_id": "c1", "statement": "True", "depends_on": ["c2"]},
            {"node_id": "c2", "statement": "True", "depends_on": ["c1"]}
        ]),
        json!([
            {"node_id": "c1", "statement": "True", "depends_on": ["r_open"]}
        ]),
    ] {
        let res = call_tool(
            service,
            prover_session,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "r_open",
                "child_specs": bad_specs,
                "glue_proof": "exact c1",
                "rationale": "cyclic specs"
            }),
            201.0,
        )
        .await;
        assert_eq!(res["result"]["isError"], true, "{res}");
    }
    assert_eq!(api.enqueue_count(), before);

    // 3. Dangling `depends_on` from kept child (`r_keep` depends on `r_drop`) blocks pruning `r_drop`.
    let dangling = call_tool(
        service,
        planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "r_mid",
            "keep_children": ["r_keep"],
            "glue_proof": "exact r_keep"
        }),
        202.0,
    )
    .await;
    assert_eq!(dangling["result"]["isError"], true, "{dangling}");
    assert_eq!(api.enqueue_count(), before);

    // 4. Lean binder sanitization collision (`deep-1-a` vs `deep_1_a`) fails cleanly.
    let collider = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "shared_child_ids": ["deep-1-a"],
            "child_specs": [{"node_id": "deep_1_a", "statement": "True"}],
            "glue_proof": "exact deep_1_a",
            "rationale": "binder collision"
        }),
        203.0,
    )
    .await;
    assert_eq!(collider["result"]["isError"], true, "{collider}");
    assert!(
        collider["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("binder collision"),
        "{collider}"
    );

    // 5. Security & input bounds: shared_child_ids > 8, prover planner_guidance, embedded secret,
    //    `helpers` typo, `replan_count >= 5`, `ARCHIVED` task, and `list` validation.
    let secret = format!("pmt_{}", "a".repeat(43));
    let secret_res = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_sec", "statement": "True"}],
            "glue_proof": format!("-- {secret}\nexact c_sec"),
            "rationale": "secret leak test"
        }),
        204.0,
    )
    .await;
    assert_eq!(secret_res["result"]["isError"], true, "{secret_res}");

    let guidance_res = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_g", "statement": "True", "planner_guidance": "inject"}],
            "glue_proof": "exact c_g",
            "rationale": "guidance injection"
        }),
        205.0,
    )
    .await;
    assert_eq!(guidance_res["error"]["code"], -32003, "{guidance_res}");

    let too_many_shared = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "shared_child_ids": ["s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9"],
            "glue_proof": "exact s1",
            "rationale": "too many shared"
        }),
        206.0,
    )
    .await;
    assert_eq!(
        too_many_shared["result"]["isError"], true,
        "{too_many_shared}"
    );

    let maxed = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_maxed",
            "child_specs": [{"node_id": "c_max", "statement": "True"}],
            "glue_proof": "exact c_max",
            "rationale": "at replan limit"
        }),
        207.0,
    )
    .await;
    assert_eq!(maxed["result"]["isError"], true, "{maxed}");

    let archived = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "a_root",
            "child_specs": [{"node_id": "c_arch", "statement": "True"}],
            "glue_proof": "exact c_arch",
            "rationale": "archived task"
        }),
        208.0,
    )
    .await;
    assert_eq!(archived["result"]["isError"], true, "{archived}");

    let bad_list = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-dag", "status": "BOGUS"}),
        209.0,
    )
    .await;
    assert_eq!(bad_list["result"]["isError"], true, "{bad_list}");

    let missing_list = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "no-such-task"}),
        210.0,
    )
    .await;
    assert_eq!(missing_list["result"]["isError"], true, "{missing_list}");
}
