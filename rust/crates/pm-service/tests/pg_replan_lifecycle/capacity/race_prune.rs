//! Resuming a verified replacement must preserve a child accepted during the wait.
use super::*;

async fn snapshot(pool: &PgPoolHandle) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'b', jsonb_build_array(b.version, b.replan_count, octet_length(b.glue_helpers)),
            'generation', t.merge_version, 'x', to_jsonb(x),
            'pending_b', EXISTS (SELECT 1 FROM external_verification_jobs
                              WHERE node_id='b' AND operation='replan_node' AND pending),
            'receipt', (SELECT result_json::jsonb FROM submission_receipts
                        WHERE node_id=x.node_id AND lease_epoch=x.lease_epoch
                        AND operation='submit_proof' AND submission_id='race-child'))
         FROM tasks t JOIN nodes b ON b.task_id=t.task_id AND b.node_id='b'
         JOIN nodes x ON x.parent_node_id=b.node_id AND x.node_id='x'
         WHERE t.task_id='t'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn pending_replacement_cannot_prune_a_newly_verified_child() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports)
         VALUES ('t','x','b','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let api = Arc::new(MockTrustedApi::passing());
    let config = catalog_config(&repo).await;
    let (service, _) = host_with_config(&pool, &api, config);
    let planner = session("planner", "Planner");
    let prover = session("prover", "Ada");
    let execute = |args, time| call_tool(&service, &planner, "replan_node", args, time);
    assert_eq!(ok(&execute(replacement("a", ""), 100.).await)["version"], 2);
    let lease = ok(&call_tool(
        &service,
        &prover,
        "claim_node",
        json!({"node_id":"x","agent_id":"Ada:1","model_id":"gpt-6.2-astra"}),
        101.,
    )
    .await);
    let b = replacement("b", "");
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let waiting = decode_tool_json(&execute(b.clone(), 103.).await);
    assert_eq!(waiting["pending"], true, "{waiting}");
    assert_eq!(waiting["target_version"], 1);
    let pending = snapshot(&pool).await;
    assert_eq!(pending["x"]["status"], "LEASED");
    assert_eq!(pending["pending_b"], true);
    assert_eq!(pending["b"], json!([1, 0, 60_000]));

    // Poll only the child while the planner's original verification remains pending.
    let child = ok(&call_tool(
        &service,
        &prover,
        "submit_proof",
        json!({"node_id":"x","agent_id":"Ada:1","lease_epoch":lease["lease_epoch"],
               "submission_id":"race-child","proof_body":"by trivial"}),
        104.,
    )
    .await);
    assert_eq!(child["status"], "QUEUED");
    pass(&api);
    let accepted = ok(&call_tool(
        &service,
        &prover,
        "get_verification_job",
        json!({"job_id":child["job_id"]}),
        105.,
    )
    .await);
    assert_eq!(accepted["result"]["status"], "VERIFIED", "{accepted}");
    let mut verified = snapshot(&pool).await;
    assert_eq!(verified["pending_b"], true);
    assert_eq!(verified["x"]["status"], "VERIFIED");
    assert_eq!(verified["x"]["verified_body"], "by trivial");
    assert_eq!(verified["x"]["contributor"], "Ada:1");
    assert_eq!(verified["receipt"]["status"], "VERIFIED");
    assert_eq!(verified["b"], pending["b"]);
    assert_eq!(verified["generation"], pending["generation"]);

    let poll = ok(&call_tool(
        &service,
        &planner,
        "get_verification_job",
        json!({"job_id":waiting["job_id"]}),
        107.,
    )
    .await);
    assert_eq!(poll["pending"], false);
    assert_eq!(poll["result"]["verification_only"], true);
    assert_eq!(poll["result"]["verified"], true);
    verified["pending_b"] = json!(false);
    assert_eq!(snapshot(&pool).await, verified);
    let response = execute(b, 108.).await;
    assert_eq!(response["result"]["isError"], true, "{response}");
    let message = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("affected verified proofs"), "{message}");
    assert_eq!(api.enqueue_count(), 3);
    assert_eq!(snapshot(&pool).await, verified);
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        2_140_014
    );
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn changing_role_does_not_expand_a_pending_prune() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let mut plan = json!({
        "node_id":"root", "keep_children":["kept"], "glue_proof":"by exact kept",
        "operation_id":"initial", "expected_version":1,
    });
    let planner = session("planner", "Planner");
    let job =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", plan.clone(), 100.).await);
    assert_eq!(job["pending"], true);
    sqlx::query(
        "UPDATE nodes SET status='VERIFIED', verified_body='by trivial',
         contributor='Other:1', claimed_by=NULL, lease_expires_at=NULL WHERE node_id='branch'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pass(&api);

    let admin = session("admin", "Planner");
    let run = |args, now| call_tool(&service, &admin, "replan_node", args, now);
    let stale = run(plan.clone(), 101.).await;
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(stale["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("verified"));
    assert_eq!(api.enqueue_count(), 1);

    // After reviewing the new proof, a fresh ID permits the explicit decision.
    plan["operation_id"] = json!("reviewed");
    let confirmed = ok(&run(plan, 102.).await);
    assert_eq!(confirmed["pruned_children"], json!(["branch"]));
    assert_eq!(api.enqueue_count(), 2);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn acceptance_after_the_final_preflight_aborts_the_graph_write() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (service, _) = host(&pool, &api);
    // Finish the child in the verifier settlement transaction. Only the
    // locked comparison can see this change before the graph write.
    sqlx::raw_sql(
        "CREATE FUNCTION finish_child() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           UPDATE nodes SET status='VERIFIED', verified_body='by trivial', contributor='Other:1',
               claimed_by=NULL, lease_expires_at=NULL WHERE node_id='branch';
           RETURN NEW;
         END; $$;
         CREATE TRIGGER finish_after_verdict AFTER UPDATE ON external_verification_jobs
         FOR EACH ROW WHEN (OLD.pending AND NOT NEW.pending) EXECUTE FUNCTION finish_child();",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let reply = call_tool(
        &service,
        &session("planner", "Planner"),
        "replan_node",
        json!({"node_id":"root","keep_children":["kept"],"glue_proof":"by exact kept",
               "operation_id":"late-proof","expected_version":1}),
        100.,
    )
    .await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("context changed"));
    let intact: bool = sqlx::query_scalar(
        "SELECT r.version=1 AND r.replan_count=0 AND b.status='VERIFIED'
            AND b.verified_body='by trivial' AND b.contributor='Other:1'
            AND NOT EXISTS (SELECT FROM submission_receipts WHERE operation='replan_node')
         FROM nodes r, nodes b WHERE r.node_id='root' AND b.node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    pool.close().await;
    cleanup.finish().await;
}
