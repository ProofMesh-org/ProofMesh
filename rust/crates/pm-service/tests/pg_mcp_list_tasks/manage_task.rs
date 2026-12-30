#[tokio::test]
async fn manage_task_checks_expected_co_planners() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t','Demo','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("owner".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".into()]),
        ..Default::default()
    });
    for (args, error) in [
        (
            json!({"expected_co_planners":[]}),
            Some("expected_co_planners requires a co_planners update"),
        ),
        (
            json!({"expected_co_planners":null,"co_planners":["bob"]}),
            Some("expected_co_planners must be a list"),
        ),
        (
            json!({"expected_co_planners":[3],"co_planners":["bob"]}),
            Some("expected_co_planners must contain strings"),
        ),
        (
            json!({"expected_co_planners":[],"co_planners":["bob"]}),
            None,
        ),
        (
            json!({"expected_co_planners":[],"co_planners":[]}),
            Some("task co_planners changed during policy update"),
        ),
    ] {
        let mut args = args;
        args["action"] = json!("update_policy");
        args["task_id"] = json!("t");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"manage_task","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected MCP reply");
        };
        assert_eq!(reply["result"]["isError"], error.is_some(), "{reply}");
        if let Some(message) = error {
            assert_eq!(reply["result"]["content"][0]["text"], message);
        }
    }
    cleanup.finish().await;
}
