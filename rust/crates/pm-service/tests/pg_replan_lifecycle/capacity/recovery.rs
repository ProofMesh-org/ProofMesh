//! Two-step capacity recovery with a real PostgreSQL transaction and a mock verifier.
use super::*;

async fn snapshot(pool: &PgPoolHandle) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'task', to_jsonb(t),
            'a_reply', (SELECT result_json::jsonb FROM submission_receipts
                        WHERE node_id='a' AND operation='replan_node' AND submission_id='reduce-a'),
            'nodes', (SELECT jsonb_object_agg(node_id, n) FROM nodes n),
            'edges', (SELECT jsonb_agg(e ORDER BY seq) FROM node_edges e),
            'proposals', (SELECT jsonb_agg(p ORDER BY proposal_id) FROM replan_proposals p))
         FROM tasks t WHERE task_id='t'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

fn first_step() -> Value {
    let mut plan = replacement("a", "");
    plan["operation_id"] = json!("reduce-a");
    plan["expected_version"] = json!(1);
    plan
}

async fn budget(pool: &PgPoolHandle) -> usize {
    PgRepositories::new(pool.clone())
        .lean_fragment_usage("t")
        .await
        .unwrap()
        .unwrap()
        .0
}

async fn assert_recovered(pool: &PgPoolHandle, after_a: &Value) {
    assert_eq!(budget(pool).await, 2_080_000);
    let final_graph = snapshot(pool).await;
    assert_eq!(final_graph["a_reply"], after_a["a_reply"]);
    assert_eq!(final_graph["task"]["status"], "ACTIVE");
    assert_eq!(final_graph["task"]["merge_mode"], "single_file");
    if after_a["proposals"].is_array() {
        assert_eq!(final_graph["proposals"][0]["status"], "SUPERSEDED");
        assert_eq!(final_graph["edges"][0]["parent_id"], "b");
        assert_eq!(final_graph["edges"][0]["child_id"], "a_ok");
    }
    for id in ["root", "a", "a_ok", "b_ok", "open_leaf"] {
        assert!(final_graph["nodes"][id] == after_a["nodes"][id], "{id}");
    }
    let b = &final_graph["nodes"]["b"];
    assert_eq!(b["version"], 2);
    assert_eq!(b["replan_count"], 1);
    assert_eq!(b["glue_helpers"], "");
}

#[tokio::test]
async fn rejected_second_shrink_keeps_the_first_until_corrected() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    let api = Arc::new(MockTrustedApi::passing());
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let execute = |args, now| call_tool(&service, &planner, "replan_node", args, now);
    let receipt = ok(&execute(first_step(), 100.).await);
    assert_eq!(receipt["version"], 2);
    assert_eq!(budget(&pool).await, 2_140_000);
    let after_a = snapshot(&pool).await;
    assert_eq!(after_a["a_reply"], receipt);
    assert_eq!(after_a["task"]["single_file_recovery"], true);

    let mut bad = replacement("b", "");
    bad["glue_proof"] = json!("by exact missing_b_proof");
    api.set_status(TrustedJobStatus::Completed {
        outcome: "failed".into(),
        trusted: true,
        verified: false,
        failure_class: Some("proof_rejected".into()),
        receipt_json: json!({"detail":"unknown identifier missing_b_proof"}),
    });
    let rejected = execute(bad, 101.).await;
    assert_eq!(rejected["result"]["isError"], true);
    let rejection = decode_tool_json(&rejected);
    assert_eq!(rejection["error_code"], "COMPILE_ERROR");
    assert_eq!(rejection["retryable"], false);
    assert!(api.last_source().contains("missing_b_proof"));
    // Losing the first response must not force a new, now equal-size replan.
    assert_eq!(ok(&execute(first_step(), 101.5).await), receipt);
    assert!(snapshot(&pool).await == after_a);
    assert_eq!(budget(&pool).await, 2_140_000);

    pass(&api);
    assert_eq!(ok(&execute(replacement("b", ""), 102.).await)["version"], 2);
    assert_eq!(api.enqueue_count(), 3);
    assert_recovered(&pool, &after_a).await;
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn late_task_error_rolls_back_only_the_second_shrink() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    let api = Arc::new(MockTrustedApi::passing());
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let execute = |args, now| call_tool(&service, &planner, "replan_node", args, now);
    let receipt = ok(&execute(first_step(), 100.).await);
    assert_eq!(receipt["version"], 2);
    assert_eq!(budget(&pool).await, 2_140_000);

    // Only the failing CHECK calls nextval, whose effect survives rollback.
    sqlx::raw_sql(
        r#"INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('t','b','a_ok');
         INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,
             keep_children,shared_child_ids,child_specs,glue_proof,rationale,target_version,created_at)
         VALUES ('rp_b','t','b','Ada','["b_ok"]','["a_ok"]','[]','by exact b_ok',
                 'keep both proofs',1,98);
         UPDATE tasks SET status='MERGE_FAILED', merge_error='retry' WHERE task_id='t';
         CREATE SEQUENCE b_task_check_hits;
         ALTER TABLE tasks ADD CONSTRAINT reject_b_reopen CHECK (
             CASE WHEN task_id='t' AND status='ACTIVE'
                  THEN nextval('b_task_check_hits') < 0 ELSE true END);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let check_hit = || {
        sqlx::query_scalar::<_, bool>("SELECT is_called FROM b_task_check_hits")
            .fetch_one(pool.pool())
    };
    assert!(!check_hit().await.unwrap());
    let after_a = snapshot(&pool).await;
    assert_eq!(after_a["a_reply"], receipt);
    assert_eq!(after_a["task"]["single_file_recovery"], true);
    let mut b = replacement("b", "");
    b["shared_child_ids"] = json!(["a_ok"]);
    let failed = execute(b.clone(), 101.).await;
    assert_eq!(failed["result"]["isError"], true);
    assert!(check_hit().await.unwrap(), "missed the final task UPDATE");
    // Losing the first response must not force a new, now equal-size replan.
    assert_eq!(ok(&execute(first_step(), 101.5).await), receipt);
    assert!(snapshot(&pool).await == after_a);
    assert_eq!(budget(&pool).await, 2_140_000);
    assert_eq!(api.enqueue_count(), 2);

    sqlx::query("ALTER TABLE tasks DROP CONSTRAINT reject_b_reopen")
        .execute(pool.pool())
        .await
        .unwrap();
    // A new verifier request would remain pending. Reuse the completed B job.
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let applied = ok(&execute(b, 102.).await);
    assert_eq!(applied["version"], 2);
    assert_eq!(applied["shared_child_ids"], json!(["a_ok"]));
    assert_eq!(api.enqueue_count(), 2);
    assert_recovered(&pool, &after_a).await;
    pool.close().await;
    cleanup.finish().await;
}
