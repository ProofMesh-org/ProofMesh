#[tokio::test]
async fn refinement_keep_child_submission_key_lookup_returns_receipt_read_only() {
    type NodeLeaseRow = (String, String, Option<String>, Option<f64>, i32, i32);
    type ReceiptRow = (
        String,
        String,
        String,
        String,
        i32,
        String,
        String,
        String,
        Option<String>,
        Option<i32>,
    );
    type SessionRow = (
        i64,
        String,
        String,
        i32,
        String,
        String,
        Option<f64>,
        f64,
        f64,
        String,
    );

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();

    // Full submission path: canonical decompose_node(mode="refinement") with
    // children c1/c2, shared sh, keep_child_id=c1, parent lease_epoch=3.
    let submission_id = "ref-keep-joint-1114";
    let mut submit_args = refinement_args(json!("c1"));
    submit_args["submission_id"] = json!(submission_id);
    let submit = call(&service, &session, "decompose_node", submit_args).await;
    let submit_payload = ok_payload(&submit);
    assert_eq!(submit_payload["status"], "DECOMPOSED", "{submit_payload}");
    assert_eq!(submit_payload["replayed"], false, "{submit_payload}");
    assert_eq!(submit_payload["kept_claim"]["node_id"], "c1");
    assert_eq!(submit_payload["kept_claim"]["lease_epoch"], 1);
    assert_eq!(runtime.call_count(), 1);
    assert_eq!(runtime.poll_call_count(), 0);

    // CommitRuntime dispatches synchronously through PgRepositories::commit_decomposition
    // and never inserts external_verification_jobs rows: only submission_receipts
    // records this commit, and lookup must succeed from the receipt alone.
    let jobs_before: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs_before, 0, "CommitRuntime creates no external job row");

    // Read-only query by the original six-field receipt key
    // (operation, member_id, agent_id, node_id, lease_epoch, submission_id):
    // member_id="Ada" comes from prover_session, and agent_id must explicitly be
    // the original "Ada:1" (omitting it would default to member_id "Ada").
    // No job_id, keep_child_id, child_specs, or glue_proof is sent.
    let query_args = json!({
        "operation": "submit_refinement",
        "node_id": "root",
        "lease_epoch": 3,
        "submission_id": submission_id,
        "agent_id": "Ada:1"
    });
    let query_obj = query_args.as_object().unwrap();
    assert_eq!(query_obj.len(), 5);
    for absent in [
        "job_id",
        "keep_child_id",
        "child_specs",
        "glue_proof",
        "shared_child_ids",
        "mode",
    ] {
        assert!(
            !query_obj.contains_key(absent),
            "unexpected {absent} in query"
        );
    }

    // Pre-lookup graph/lease/receipt/session baseline captured after commit.
    let nodes_before: Vec<NodeLeaseRow> = sqlx::query_as(
        "SELECT node_id, status, claimed_by, lease_expires_at, lease_epoch, version \
         FROM nodes WHERE node_id IN ('root','c1','c2','sh') ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(nodes_before.len(), 4);
    let receipts_before: Vec<ReceiptRow> = sqlx::query_as(
        "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
         request_digest, result_json, kept_node_id, kept_epoch \
         FROM submission_receipts ORDER BY submission_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let sessions_before: Vec<SessionRow> = sqlx::query_as(
        "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, \
         ended_at, started_at, last_activity_at, outcome \
         FROM contribution_sessions ORDER BY session_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let receipt_count_before: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let session_count_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM contribution_sessions")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(receipt_count_before, 1);
    assert_eq!(receipts_before.len(), 1);
    assert_eq!(session_count_before, sessions_before.len() as i64);
    assert_eq!(runtime.call_count(), 1);
    assert_eq!(runtime.poll_call_count(), 0);

    // Issue the MCP tools/call directly so both JSON-RPC `error` and tool
    // `isError` are checked explicitly.
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "get_verification_job", "arguments": query_args}
    });
    let McpOutcome::Reply(response) = service.dispatch(&session, &request, NOW).await else {
        panic!("expected MCP reply");
    };
    assert!(
        response.get("error").is_none(),
        "unexpected RPC error: {response}"
    );
    let reply = &response["result"];
    assert_eq!(reply["isError"], false, "{reply}");
    let view: Value = serde_json::from_str(
        reply["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON");

    assert_eq!(view["status"], "succeeded", "{view}");
    assert_eq!(view["pending"], false, "{view}");
    assert!(view["job_id"].is_null(), "{view}");

    // Keys echoed only by read_submission_status (#1114/#870 path), proving the
    // submission_id branch handled the call and never fell back to legacy
    // required job_id handling (which would fail `job_id is required` as isError).
    assert_eq!(view["operation"], "submit_refinement", "{view}");
    assert_eq!(view["node_id"], "root", "{view}");
    assert_eq!(view["lease_epoch"], 3, "{view}");
    assert_eq!(view["submission_id"], submission_id, "{view}");
    assert_eq!(view["agent_id"], "Ada:1", "{view}");

    // child_node_ids lists only newly created children, never the shared node.
    let child_ids: Vec<&str> = view["child_node_ids"]
        .as_array()
        .expect("child_node_ids array")
        .iter()
        .map(|v| v.as_str().expect("child node id string"))
        .collect();
    assert_eq!(child_ids.len(), 2, "{view}");
    assert!(child_ids.contains(&"c1"), "{view}");
    assert!(child_ids.contains(&"c2"), "{view}");
    assert!(!child_ids.contains(&"sh"), "{view}");

    // result is the stored receipt payload (CommitDecompositionOutcome JSON).
    let result = &view["result"];
    assert_eq!(result["status"], "DECOMPOSED", "{result}");
    assert_eq!(result["lease_epoch"], 3, "{result}");
    assert_eq!(result["node_id"], "root", "{result}");
    let result_children: Vec<&str> = result["children"]
        .as_array()
        .expect("result.children array")
        .iter()
        .map(|c| c["node_id"].as_str().expect("child node_id string"))
        .collect();
    assert_eq!(result_children.len(), 2, "{result}");
    assert!(result_children.contains(&"c1"), "{result}");
    assert!(result_children.contains(&"c2"), "{result}");
    let shared_ids: Vec<&str> = result["shared_child_ids"]
        .as_array()
        .expect("result.shared_child_ids array")
        .iter()
        .map(|v| v.as_str().expect("shared child id string"))
        .collect();
    assert!(shared_ids.contains(&"sh"), "{result}");
    assert_eq!(result["kept_claim"]["node_id"], "c1", "{result}");
    assert_eq!(result["kept_claim"]["lease_epoch"], 1, "{result}");
    assert!(
        result.get("ok").is_none(),
        "receipt result must not contain job-level `ok`: {result}"
    );
    assert_eq!(result, &submit_payload, "{result}");

    // Zero side effects from the read-only lookup.
    let nodes_after: Vec<NodeLeaseRow> = sqlx::query_as(
        "SELECT node_id, status, claimed_by, lease_expires_at, lease_epoch, version \
         FROM nodes WHERE node_id IN ('root','c1','c2','sh') ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        nodes_after, nodes_before,
        "node leases/status/epochs changed"
    );

    let receipts_after: Vec<ReceiptRow> = sqlx::query_as(
        "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
         request_digest, result_json, kept_node_id, kept_epoch \
         FROM submission_receipts ORDER BY submission_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let sessions_after: Vec<SessionRow> = sqlx::query_as(
        "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, \
         ended_at, started_at, last_activity_at, outcome \
         FROM contribution_sessions ORDER BY session_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let receipt_count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let session_count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM contribution_sessions")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(receipt_count_after, receipt_count_before);
    assert_eq!(receipts_after, receipts_before);
    assert_eq!(session_count_after, session_count_before);
    assert_eq!(sessions_after, sessions_before);

    let jobs_after: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs_after, jobs_before);
    assert_eq!(jobs_after, 0);
    assert_eq!(
        runtime.call_count(),
        1,
        "read-only lookup must not dispatch decomposition"
    );
    assert_eq!(
        runtime.poll_call_count(),
        0,
        "read-only lookup must never call poll_mcp_job"
    );

    pool.close().await;
    cleanup.finish().await;
}
