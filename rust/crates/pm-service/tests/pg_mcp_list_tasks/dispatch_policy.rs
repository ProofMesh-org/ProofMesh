#[tokio::test]
async fn member_model_tier_controls_both_claim_paths() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('tiers','Demo.Tiers','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports,min_tier) VALUES
         ('tiers','direct','OPEN','True','[]','B'), ('tiers','next','OPEN','True','[]','B')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let model = "DeepSeek/DeepSeek_Flash_1214-high";
    let rule = |tier: &str| vec![("deepseek-flash-1214".into(), tier.to_owned())];
    let tiers = TierConfig {
        tier_overrides: rule("C"),
        member_tier_overrides: [("Ada".into(), rule("B"))].into(),
    };
    let live = LiveService::new(
        (),
        (),
        &StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        tiers.clone(),
    );
    let repo = PgRepositories::new(pool.clone());
    let planner = RepositoryPlannerTools::new(repo.clone(), "lean")
        .with_workbench(pm_service::WorkbenchService::new(repo.clone(), tiers));
    let mcp = McpService::new(
        repo,
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(Arc::new(planner)),
    );
    let classify = |auth: &AuthContext| {
        live.model_tiers_for(auth, Some(model)).unwrap()["classification"].take()
    };
    assert_eq!(classify(&AuthContext::default())["tier"], "C");
    for (member, tier) in [("Bob", "C"), ("Ada", "B")] {
        let auth = AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".into()]),
            ..Default::default()
        };
        let expected = classify(&auth);
        assert_eq!(expected["canonical_model"], "deepseek-flash-1214");
        assert_eq!(expected["tier"], tier);
        assert_eq!(expected["matched_by"], "override");
        let session = McpSession::from_auth(auth);
        let call = async |name: &str, mut args: Value| {
            args["model_id"] = json!(model);
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}});
            let McpOutcome::Reply(reply) = mcp.dispatch(&session, &request, 1_700_000_000.).await
            else {
                panic!("expected MCP reply");
            };
            let result = &reply["result"];
            let text = result["content"][0]["text"]
                .as_str()
                .expect("tool response");
            if result["isError"] == true {
                return Err(text.to_owned());
            }
            Ok(serde_json::from_str::<Value>(text).unwrap())
        };
        let direct = call(
            "claim_node",
            json!({"node_id":"direct","available_minutes":60,"max_verify_attempts":4}),
        )
        .await;
        let next = call(
            "claim_node",
            json!({"task_id":"tiers","available_minutes":30,"max_verify_attempts":2}),
        )
        .await
        .unwrap();
        if tier == "C" {
            assert!(direct.unwrap_err().contains("minimum tier"));
            assert_eq!(next["dispatched"], false);
        } else {
            let direct = direct.unwrap();
            assert_eq!(direct["node_id"], "direct");
            assert_eq!(direct["session_deadline_at"], 1_700_003_600.0);
            assert_eq!(direct["max_verify_attempts"], 4);
            assert_eq!(direct["verify_attempts_used"], 0);
            assert_eq!(next["session_deadline_at"], 1_700_001_800.0);
            assert_eq!(next["max_verify_attempts"], 2);
            assert_eq!(next["verify_attempts_used"], 0);
            assert_eq!(next["node_id"], "next");
        }
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn dispatch_queue_honours_typed_limits_text_clients_and_task_tags() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,tags) VALUES
        ('t-alpha','Demo.Alpha','True','[]','lean','["alpha","shared"]'),
        ('t-beta','Demo.Beta','True','[]','lean','["beta","shared"]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
        ('t-alpha','a1','OPEN','True','[]'),('t-alpha','a2','OPEN','True','[]'),
        ('t-beta','b1','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    sqlx::query(r#"UPDATE nodes SET depends_on='["a1"]' WHERE node_id='a2'"#)
        .execute(pool.pool())
        .await
        .unwrap();

    let repo = PgRepositories::new(pool.clone());
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Plan".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let call = async |mut args: serde_json::Value| {
        args["model_id"] = json!("gpt-6.2-astra");
        let mut arguments = args;
        arguments["view"] = json!("dispatch_queue");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"list_work","arguments":arguments}});
        let McpOutcome::Reply(response) =
            service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected native MCP reply")
        };
        response["result"].clone()
    };
    let parse = |reply: serde_json::Value| {
        assert_eq!(reply["isError"], false, "{reply}");
        serde_json::from_str::<serde_json::Value>(reply["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    let full = parse(call(json!({})).await);
    assert_eq!(full["queue"].as_array().unwrap().len(), 3, "{full}");
    let one = parse(call(json!({"limit":1,"ready_only":false})).await);
    assert_eq!(one["queue"].as_array().unwrap().len(), 1);
    let old = parse(call(json!({"limit":"1","ready_only":"false"})).await);
    assert_eq!(one, old);
    let ready = parse(call(json!({"ready_only":true})).await);
    let old_ready = parse(call(json!({"ready_only":"true"})).await);
    assert_eq!(ready, old_ready);
    let eligible = ready["queue"].as_array().unwrap();
    assert_eq!(eligible.len(), 2, "{ready}");
    assert!(eligible.iter().all(|row| row["node_id"] != "a2"));
    let beta = parse(call(json!({"required_tags":["shared","beta"]})).await);
    assert_eq!(beta["active_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(beta["queue"].as_array().unwrap().len(), 1);
    assert_eq!(beta["queue"][0]["node_id"], "b1");
    let empty = parse(call(json!({"required_tags":["alpha","beta"]})).await);
    assert_eq!(empty["queue"], json!([]));
    for args in [
        json!({"required_tags":"alpha"}),
        json!({"required_tags":[" "]}),
        json!({"required_tags":[1]}),
        json!({"limit":0}),
        json!({"limit":1.5}),
        json!({"ready_only":1}),
    ] {
        let response = call(args.clone()).await;
        assert_eq!(response["isError"], true, "{args} => {response}");
    }
    pool.close().await;
    cleanup.finish().await;
}
