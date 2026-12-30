use super::*;

pub(super) async fn check_shared_children_and_bare_reset(
    pool: &PgPoolHandle,
    service: &McpService<PgRepositories>,
    planner_session: &McpSession,
    prover_session: &McpSession,
) {
    // 7. Child-preserving `replan_node(action="execute")` with shared_child_ids & external-share guard.
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports)
         VALUES ('t-replan', 'n_outside', NULL, 'DECOMPOSED', 'True', '[\"Mathlib\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_edges(task_id, parent_id, child_id)
         VALUES ('t-replan', 'n_outside', 'n_new_1')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    // Trying to drop externally shared `n_new_1` fails with Conflict.
    let ext_err = call_tool(
        service,
        planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "shared_child_ids": ["n_ext_shared"],
            "child_specs": [{"node_id": "n_new_2", "statement": "True"}],
            "glue_proof": "exact n_keep"
        }),
        120.0,
    )
    .await;
    assert_eq!(ext_err["result"]["isError"], true, "{ext_err}");
    assert!(
        ext_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("shared by an active parent"),
        "{ext_err}"
    );

    // Keeping BOTH `n_keep` and externally shared `n_new_1` succeeds and adds `n_ext_shared` edge.
    let exec_ok = call_tool(
        service,
        planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "n_root",
            "keep_children": ["n_keep", "n_new_1"],
            "shared_child_ids": ["n_ext_shared"],
            "child_specs": [{"node_id": "n_new_2", "statement": "True"}],
            "glue_proof": "exact n_keep"
        }),
        125.0,
    )
    .await;
    assert_eq!(exec_ok["result"]["isError"], false, "{exec_ok}");
    let exec_body = decode_tool_json(&exec_ok);
    assert_eq!(exec_body["version"], 3);
    assert_eq!(exec_body["shared_child_ids"], json!(["n_ext_shared"]));
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM node_edges WHERE parent_id = 'n_root' AND child_id = 'n_ext_shared')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(edge_exists);

    // 8. Bare `replan_node(action="execute")` supersedes pending proposals.
    let p3_resp = call_tool(
        service,
        prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep", "n_new_1"],
            "glue_proof": "exact n_keep",
            "rationale": "will be superseded by bare replan"
        }),
        130.0,
    )
    .await;
    assert_eq!(p3_resp["result"]["isError"], false, "{p3_resp}");
    let p3_id = decode_tool_json(&p3_resp)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    sqlx::query("DELETE FROM node_edges WHERE parent_id = 'n_outside'")
        .execute(pool.pool())
        .await
        .unwrap();
    let bare_resp = call_tool(
        service,
        planner_session,
        "replan_node",
        json!({"action": "execute", "node_id": "n_root"}),
        135.0,
    )
    .await;
    assert_eq!(bare_resp["result"]["isError"], false, "{bare_resp}");
    let bare_body = decode_tool_json(&bare_resp);
    assert_eq!(bare_body["status"], "OPEN");
    assert_eq!(bare_body["version"], 4);
    let p3_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p3_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p3_status, "SUPERSEDED");
}
