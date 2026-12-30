#[tokio::test]
async fn skeleton_scope_agrees_for_direct_and_automatic_claims() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
           VALUES ('t','Demo.T','True','[]','lean'), ('u','Demo.U','True','[]','lean');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,difficulty,version) VALUES
           ('t','p','DECOMPOSED','True','[]','normal',1),
           ('t','q','DECOMPOSED','True','[]','normal',1),
           ('t','r','DECOMPOSED','True','[]','normal',1),
           ('t','old','OPEN','True','[]','normal',1),
           ('t','new','OPEN','True','[]','normal',1),
           ('t','hard','OPEN','True','[]','hard',1),
           ('t','edited','OPEN','True','[]','normal',2),
           ('t','low','OPEN','True','[]','normal',1),
           ('u','foreign','OPEN','True','[]','normal',1);
           INSERT INTO contribution_sessions(task_id,node_id,lease_epoch,agent_id,member_key,model_id,started_at,last_activity_at,outcome)
           SELECT 't',node_id,1,'maker','maker','gpt-6-luna',1,2,'DECOMPOSED' FROM nodes WHERE status='DECOMPOSED';
           INSERT INTO submission_receipts(operation,member_id,agent_id,node_id,lease_epoch,submission_id,request_digest,result_json)
           VALUES ('submit_skeleton','maker','maker','p',1,'1','a','{"children":[{"node_id":"new"},{"node_id":"hard"},{"node_id":"edited"},{"node_id":"foreign"}]}'),
                  ('submit_skeleton','maker','maker','q',1,'2','b','{"author_tier":"B","holes":[{"node_id":"old"}]}'),
                  ('submit_skeleton','maker','maker','r',1,'3','c','{"author_tier":"C","holes":[{"node_id":"low"}]}');"#,
    ).execute(pool.pool()).await.unwrap();
    let repo = PgRepositories::new(pool.clone());
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    let claim = async |model: &str, mut args: Value| {
        args["model_id"] = json!(model);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"claim_node","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected MCP reply");
        };
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        if reply["result"]["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str::<Value>(text).unwrap())
    };
    for node in ["foreign", "hard", "edited", "low"] {
        let error = claim("glm-5.3", json!({"node_id":node})).await.unwrap_err();
        assert!(error.contains("higher-tier skeleton"), "{node}: {error}");
    }
    assert_eq!(
        claim("unknown", json!({"node_id":"old"})).await.unwrap()["node_id"],
        "old"
    );
    assert_eq!(claim("glm-5.3", json!({})).await.unwrap()["node_id"], "new");
    assert_eq!(
        claim("unknown", json!({})).await.unwrap()["dispatched"],
        false
    );
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn open_nodes_pages_survive_claiming_the_cursor_node() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('toy','Demo.Toy','True','[]','lean'), ('other','Demo.Other','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
         ('toy','z','OPEN','True','[]'), ('other','x','OPEN','True','[]'),
         ('toy','pruned','PRUNED','True','[]'), ('toy','a','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let service = McpService::new(PgRepositories::new(pool.clone()), McpConfig::default());
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    let list = async |mut args: Value| {
        args["view"] = json!("open_nodes");
        args["task_id"] = json!("toy");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"list_work","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 100.).await else {
            panic!("expected MCP reply");
        };
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        if result["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str::<Value>(text).unwrap())
    };

    let all = list(json!({})).await.unwrap();
    assert_eq!(all["nodes"].as_array().unwrap().len(), 2);
    assert!(all.get("next_after_node_id").is_none());
    let first = list(json!({"limit":1})).await.unwrap();
    assert_eq!(first["nodes"], json!([all["nodes"][0]]));
    assert_eq!(first["next_after_node_id"], "z");
    sqlx::query("UPDATE nodes SET status='LEASED', claimed_by='Bob', lease_expires_at=300 WHERE node_id='z'")
        .execute(pool.pool()).await.unwrap();
    let last = list(json!({"limit":1,"after_node_id":first["next_after_node_id"]}))
        .await
        .unwrap();
    assert_eq!(last["nodes"], json!([all["nodes"][1]]));
    assert_eq!(last["next_after_node_id"], Value::Null);
    let other = list(json!({"limit":1,"after_node_id":"x"})).await.unwrap();
    assert_eq!(other["nodes"], json!([]));
    assert!(list(json!({"after_node_id":"z"}))
        .await
        .unwrap_err()
        .contains("requires limit"));
    assert!(list(json!({"limit":1,"after_node_id":"  "}))
        .await
        .unwrap_err()
        .contains("after_node_id"));
    for bad in [json!(0), json!(-1), json!(201), json!(1.5)] {
        assert!(list(json!({"limit":bad}))
            .await
            .unwrap_err()
            .contains("limit"));
    }
    pool.close().await;
    cleanup.finish().await;
}
