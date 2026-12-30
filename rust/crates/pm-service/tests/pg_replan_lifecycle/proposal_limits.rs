#[tokio::test]
async fn proposal_dedup_caps_and_stale_reclaim_bound_backlog() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t-cap','Demo.Cap','True','[]','lean','Lead');
           INSERT INTO nodes(task_id,node_id,version,status,statement,imports)
           VALUES ('t-cap','n1',1,'NEEDS_REPLAN','True','[]'),
                  ('t-cap','n2',1,'VERIFIED','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let mut cfg = McpConfig::default()
        .with_planner_tools(planner_tools)
        .with_external_verifier(bridge);
    cfg.native_decomposition = true;
    let service = McpService::new(repo.clone(), cfg);
    let prover_for = |member: &str| {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".to_string()]),
            ..Default::default()
        })
    };
    let propose = |member: &str, suffix: &str, now: f64| {
        let sess = prover_for(member);
        let svc = &service;
        let suffix = suffix.to_string();
        async move {
            call_tool(
                svc,
                &sess,
                "replan_node",
                json!({
                    "action": "propose",
                    "node_id": "n1",
                    "child_specs": [{"node_id": format!("c_{suffix}"), "statement": "True"}],
                    "glue_proof": format!("exact c_{suffix}"),
                    "rationale": format!("refine {suffix}")
                }),
                now,
            )
            .await
        }
    };

    // Same proposer submitting twice supersedes their prior PENDING proposal.
    let first = propose("alice", "1", 100.0).await;
    assert_eq!(first["result"]["isError"], false, "{first}");
    let p1 = decode_tool_json(&first)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second = propose("alice", "2", 101.0).await;
    assert_eq!(second["result"]["isError"], false, "{second}");
    let p1_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p1)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p1_status, "SUPERSEDED");

    // 4 more distinct proposers reach the per-node cap of 5; the 6th is rejected.
    for (idx, who) in [(3, "bob"), (4, "carol"), (5, "dave"), (6, "erin")] {
        let res = propose(who, &idx.to_string(), 100.0 + idx as f64).await;
        assert_eq!(res["result"]["isError"], false, "{res}");
    }
    let sixth = propose("frank", "7", 110.0).await;
    assert_eq!(sixth["result"]["isError"], true, "{sixth}");
    assert!(
        sixth["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("limit 5"),
        "{sixth}"
    );

    // Stale PENDING proposal targeting an already VERIFIED node is superseded by reclaim.
    sqlx::query(
        "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,target_version,proposer_member,proposer_tier,keep_children,child_specs,glue_proof,glue_helpers,rationale,status,created_at)
         VALUES ('rp_stale','t-cap','n2',1,'zoe','A','[]','[]','trivial','','old','PENDING',10.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pm_data::LeaseReclaimer::reclaim_if_leader(&repo, 200.0)
        .await
        .unwrap();
    let stale_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp_stale'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stale_status, "SUPERSEDED");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn concurrent_proposals_respect_per_node_cap_and_same_proposer_dedup() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t-race','Demo.Race','True','[]','lean','Lead');
           INSERT INTO nodes(task_id,node_id,version,status,statement,imports)
           VALUES ('t-race','n_cap',1,'NEEDS_REPLAN','True','[]'),
                  ('t-race','n_same',1,'NEEDS_REPLAN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = Arc::new(McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge),
    ));

    let make_session = |member: &str| {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".to_string()]),
            ..Default::default()
        })
    };

    // Seed 4 pending proposals on `n_cap` (limit is 5).
    for (idx, member) in [(1, "m1"), (2, "m2"), (3, "m3"), (4, "m4")] {
        let sess = make_session(member);
        let resp = call_tool(
            &service,
            &sess,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": format!("c_seed_{idx}"), "statement": "True"}],
                "glue_proof": format!("exact c_seed_{idx}"),
                "rationale": "seed"
            }),
            100.0 + idx as f64,
        )
        .await;
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    // Two distinct proposers race for the 5th and final slot concurrently.
    let s5 = make_session("m5");
    let s6 = make_session("m6");
    let svc_a = service.clone();
    let svc_b = service.clone();
    let (r5, r6) = tokio::join!(
        call_tool(
            &svc_a,
            &s5,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": "c_race_5", "statement": "True"}],
                "glue_proof": "exact c_race_5",
                "rationale": "race 5"
            }),
            110.0,
        ),
        call_tool(
            &svc_b,
            &s6,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": "c_race_6", "statement": "True"}],
                "glue_proof": "exact c_race_6",
                "rationale": "race 6"
            }),
            110.0,
        )
    );
    let ok_count = [r5, r6]
        .iter()
        .filter(|r| r["result"]["isError"] == false)
        .count();
    assert_eq!(
        ok_count, 1,
        "exactly one concurrent 5th proposal must succeed"
    );
    let cap_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM replan_proposals WHERE target_node_id = 'n_cap' AND status = 'PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(cap_pending, 5);

    // Two concurrent proposals from the same proposer on `n_same` must leave strictly 1 PENDING.
    let sa1 = make_session("alice");
    let sa2 = make_session("alice");
    let svc_c = service.clone();
    let svc_d = service.clone();
    let (ra1, ra2) = tokio::join!(
        call_tool(
            &svc_c,
            &sa1,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_same",
                "child_specs": [{"node_id": "c_alice_1", "statement": "True"}],
                "glue_proof": "exact c_alice_1",
                "rationale": "rev 1"
            }),
            120.0,
        ),
        call_tool(
            &svc_d,
            &sa2,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_same",
                "child_specs": [{"node_id": "c_alice_2", "statement": "True"}],
                "glue_proof": "exact c_alice_2",
                "rationale": "rev 2"
            }),
            120.0,
        )
    );
    assert_eq!(ra1["result"]["isError"], false, "{ra1}");
    assert_eq!(ra2["result"]["isError"], false, "{ra2}");
    let same_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM replan_proposals WHERE target_node_id = 'n_same' AND status = 'PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(same_pending, 1);

    pool.close().await;
    cleanup.finish().await;
}
