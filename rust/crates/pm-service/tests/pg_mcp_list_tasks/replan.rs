#[tokio::test]
async fn replan_requires_checked_glue_and_rejects_repeated_reviews() {
    use pm_domain::{DomainError, PlannerActor, RejectReplanProposalInput};
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES ('r','Demo.Plan','True','[]','lean')").execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES ('r','n','OPEN','True','[]')").execute(pool.pool()).await.unwrap();

    // Proposals require an external verifier. Retired tools return JSON-RPC errors,
    // while canonical replan requests expose validation failures as tool errors.
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(
        repo.clone(),
        McpConfig::default().with_planner_tools(planner),
    );
    let admin = McpSession::from_auth(AuthContext {
        member_id: Some("Admin".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".to_string()]),
        ..Default::default()
    });
    let call_mcp = async |name: &str, args: serde_json::Value| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let McpOutcome::Reply(resp) = service.dispatch(&admin, &req, 100.).await else {
            panic!("expected native MCP reply")
        };
        resp["result"].clone()
    };

    let propose_err = call_mcp(
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n",
            "child_specs": [{"node_id": "n_c1", "statement": "True"}],
            "glue_proof": "exact n_c1",
            "rationale": "fixture",
        }),
    )
    .await;
    assert_eq!(propose_err["isError"], true, "{propose_err}");
    assert!(
        propose_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{propose_err}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES ('p','r','n','Ada','[{\"node_id\":\"n_c1\",\"statement\":\"True\"}]','exact n_c1','test',1,1)").execute(pool.pool()).await.unwrap();
    let planner_svc = pm_service::PlannerWriteService::new(repo.clone());
    let actor = |who: &str| PlannerActor {
        role: "planner".into(),
        member_id: Some(who.into()),
    };
    assert!(matches!(
        planner_svc
            .approve_replan_proposal(&actor("Plan"), None, "p", "", 2.)
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let reject = |who: &str| {
        let svc = pm_service::PlannerWriteService::new(repo.clone());
        let who_actor = actor(who);
        async move {
            svc.reject_replan_proposal(
                &who_actor,
                RejectReplanProposalInput {
                    proposal_id: "p".into(),
                    review_note: String::new(),
                    small_case: String::new(),
                    counterexample: String::new(),
                },
                2.,
            )
            .await
        }
    };
    let (a, b) = tokio::join!(reject("Plan"), reject("Other"));
    let winner = match (a, b) {
        (Ok(w), Err(DomainError::Conflict(_))) | (Err(DomainError::Conflict(_)), Ok(w)) => w,
        pair => panic!("one review must commit: {pair:?}"),
    };
    let row: (String, String) =
        sqlx::query_as("SELECT status,reviewed_by FROM replan_proposals WHERE proposal_id='p'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(row.0, "REJECTED");
    assert_eq!(winner.reviewed_by, row.1);
    let retired_call = async |name: &str, args: serde_json::Value| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let McpOutcome::Reply(resp) = service.dispatch(&admin, &req, 100.).await else {
            panic!("expected native MCP reply")
        };
        resp
    };
    let secret = format!("pmi_{}", "a".repeat(24));
    for bad in [
        json!({"request_key":"k1","body":"pause","audience":"human","action":"pause"}),
        json!({"request_key":"k2","body":"pause","audience":"agent","action":"pause","task_id":"r"}),
        json!({"request_key":"k3","body":secret,"audience":"agent"}),
    ] {
        let res = retired_call("publish_global_notice", bad.clone()).await;
        assert_eq!(res["error"]["code"], -32602, "{bad} => {res}");
    }
    let bad_rev = retired_call(
        "review_replan_proposal",
        json!({"proposal_id":"p","decision":"maybe"}),
    )
    .await;
    assert_eq!(bad_rev["error"]["code"], -32602, "{bad_rev}");

    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) VALUES
         ('r','child','n','OPEN','True','[]'),
         ('r','ext',NULL,'DECOMPOSED','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('r','ext','child')")
        .execute(pool.pool())
        .await
        .unwrap();
    let keep_no_glue = call_mcp(
        "replan_node",
        json!({"node_id":"n","keep_children":["child"]}),
    )
    .await;
    assert_eq!(keep_no_glue["isError"], true, "{keep_no_glue}");
    assert!(
        keep_no_glue["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("glue_proof"),
        "{keep_no_glue}"
    );
    let keep_err = call_mcp(
        "replan_node",
        json!({"node_id":"n","keep_children":["child"],"glue_proof":"exact child"}),
    )
    .await;
    assert_eq!(keep_err["isError"], true, "{keep_err}");
    assert!(
        keep_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{keep_err}"
    );
    let shared_err = call_mcp("replan_node", json!({"node_id":"n"})).await;
    assert_eq!(shared_err["isError"], true, "{shared_err}");
    assert!(
        shared_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("shared by an active parent"),
        "{shared_err}"
    );

    pool.close().await;
    cleanup.finish().await;
}
