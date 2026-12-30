#[tokio::test]
async fn bare_reset_replays_after_a_new_claim_and_checks_new_operations() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner)
         VALUES ('t', 'Demo.Replay', 'True', '[]', 'lean', 'Lead')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, statement, imports, replan_count)
         VALUES ('t', 'leaf', 'True', '[]', 0), ('t', 'last', 'True', '[]', 4)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Lead".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"))),
    );
    let reset = |args, now| call_tool(&service, &session, "replan_node", args, now);
    let args = json!({"node_id":"leaf","operation_id":"reset-1","expected_version":1});
    let first = reset(args.clone(), 99.0).await;
    assert_eq!(first["result"]["isError"], false, "{first}");
    let first_body = decode_tool_json(&first);
    assert_eq!(first_body["version"], 2);
    assert_eq!(first_body["replanned_at"], 99.0);
    let lease = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "leaf".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "model".into(),
                model_family: "family".into(),
                harness: "cli".into(),
                now: 100.0,
                lease_ttl_seconds: 600.0,
                allowed_tiers: vec!["S".into(), "A".into(), "B".into(), "C".into()],
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();
    // Simulate losing the response. Replay must return the old timestamp
    // despite a different lease epoch and an obsolete expected version.
    let mut replay = args.clone();
    replay["action"] = json!("execute");
    let again = reset(replay, 101.0).await;
    assert_eq!(decode_tool_json(&again), first_body);

    for (invalid, message) in [
        (
            json!({"node_id":"leaf","operation_id":"reset-1","expected_version":2}),
            "operation_id",
        ),
        (
            json!({"node_id":"leaf","operation_id":"reset-2","expected_version":1}),
            "expected_version",
        ),
        (
            json!({"node_id":"leaf","expected_version":1}),
            "expected_version",
        ),
        (
            json!({"node_id":"leaf","operation_id":"bad id"}),
            "operation_id",
        ),
        (
            json!({"node_id":"leaf","glue_proof":"exact h","operation_id":"reset-1"}),
            "operation_id",
        ),
    ] {
        let reply = reset(invalid, 102.0).await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message),
            "{reply}"
        );
    }
    sqlx::query("UPDATE tasks SET owner_planner='Other' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let denied = reset(args.clone(), 103.0).await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    sqlx::query("UPDATE tasks SET owner_planner='Lead' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let row: (i32, i32, String, String, i32, String, Option<f64>) = sqlx::query_as(
        "SELECT n.version, n.replan_count, n.status, n.claimed_by, n.lease_epoch, s.outcome, s.ended_at
         FROM nodes n JOIN contribution_sessions s USING (task_id, node_id, lease_epoch)
         WHERE n.node_id='leaf'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            2,
            1,
            "LEASED".into(),
            "Ada:1".into(),
            lease.lease_epoch,
            "ACTIVE".into(),
            None
        )
    );

    // A rejected stale operation didn't consume the ID. An intentional
    // reset against the current version still closes the active session.
    let next = reset(
        json!({"node_id":"leaf","operation_id":"reset-2","expected_version":2}),
        104.0,
    )
    .await;
    assert_eq!(decode_tool_json(&next)["version"], 3);
    assert_eq!(decode_tool_json(&reset(args, 105.0).await), first_body);
    let outcome: String =
        sqlx::query_scalar("SELECT outcome FROM contribution_sessions WHERE node_id='leaf'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(outcome, "FORCE_RELEASED");

    // An ID alone also deduplicates concurrent requests at the replan limit.
    let last = json!({"node_id":"last","operation_id":"final"});
    let (a, b) = tokio::join!(reset(last.clone(), 110.0), reset(last, 111.0));
    assert_eq!(a["result"]["isError"], false, "{a}");
    assert_eq!(b["result"]["isError"], false, "{b}");
    assert_eq!(decode_tool_json(&a), decode_tool_json(&b));
    let counts: (i32, i64) = sqlx::query_as(
        "SELECT replan_count, (SELECT COUNT(*) FROM submission_receipts WHERE operation='replan_node')
         FROM nodes WHERE node_id='last'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (5, 3));
    pool.close().await;
    cleanup.finish().await;
}
