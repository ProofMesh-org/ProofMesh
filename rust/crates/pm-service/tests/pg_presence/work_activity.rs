#[tokio::test]
async fn pg_failed_renew_empty_claim_poll_and_rejections_do_not_mark_working() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-m1", "n-free").await;

    // 1. Failed renew on a nonexistent node and on an unleased (non-LEASED) node:
    //    native error (`isError: true`) -> `connected` only, never `working`.
    let missing = fx
        .rpc(
            "RenewMiss",
            "tools/call",
            json!({"name":"manage_lease","arguments":{"action":"renew","node_id":"n-absent"}}),
            T0,
        )
        .await;
    let McpOutcome::Reply(r_missing) = missing else {
        panic!("reply expected");
    };
    assert_eq!(r_missing["result"]["isError"], true);

    let free = fx
        .rpc(
            "RenewFree",
            "tools/call",
            json!({"name":"manage_lease","arguments":{"action":"renew","node_id":"n-free"}}),
            T0 + 1.0,
        )
        .await;
    let McpOutcome::Reply(r_free) = free else {
        panic!("reply expected");
    };
    assert_eq!(r_free["result"]["isError"], true);

    let snap_fail = fx.snap(T0 + 10.0, false).await;
    assert_eq!(prover_state(&snap_fail, "RenewMiss"), Some("connected"));
    assert_eq!(prover_state(&snap_fail, "RenewFree"), Some("connected"));
    assert_eq!(snap_fail["online"]["provers"]["working_count"], 0);
    assert_eq!(snap_fail["online"]["provers"]["connected_count"], 2);
    // Pre-execute `touch_mcp_presence` still recorded liveness metadata in PG.
    let mp = fx.member_presence_rows().await;
    assert!(mp
        .iter()
        .any(|r| r.0 == "RenewMiss" && r.1 == "manage_lease"));
    assert!(mp
        .iter()
        .any(|r| r.0 == "RenewFree" && r.1 == "manage_lease"));

    // 2. `claim_node` without node_id resolves to `claim_next_node`: empty poll on a
    //    nonexistent task filter returns `claimed:false` with `isError:false` -> connected.
    let poll = fx
        .rpc(
            "Poller",
            "tools/call",
            json!({"name":"claim_node","arguments":{"task_id":"t-does-not-exist"}}),
            T0 + 20.0,
        )
        .await;
    let McpOutcome::Reply(r_poll) = poll else {
        panic!("reply expected");
    };
    assert_eq!(r_poll["result"]["isError"], false, "{r_poll}");
    let poll_text = r_poll["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    let poll_payload: Value = serde_json::from_str(poll_text).expect("JSON tool text");
    assert_eq!(poll_payload["claimed"], false);
    assert_eq!(
        prover_state(&fx.snap(T0 + 30.0, false).await, "Poller"),
        Some("connected")
    );

    // Once an open node is claimable, the same call succeeds -> `working`.
    fx.insert_task_and_node("t-m1-open", "n-claimable").await;
    let claimed = fx
        .rpc(
            "Poller",
            "tools/call",
            json!({"name":"claim_node","arguments":{"model_id":"gpt-6-luna"}}),
            T0 + 40.0,
        )
        .await;
    let McpOutcome::Reply(r_claimed) = claimed else {
        panic!("reply expected");
    };
    assert_eq!(r_claimed["result"]["isError"], false, "{r_claimed}");
    assert_eq!(
        prover_state(&fx.snap(T0 + 50.0, false).await, "Poller"),
        Some("working")
    );

    // 3. RBAC rejection, unknown tool, resolve failure and non-object params write
    //    neither tracker liveness nor PG `member_presence`.
    let before_mp = fx.member_presence_rows().await;
    let rejected_calls = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_work","arguments":{"view":"tasks"}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope_tool","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"manage_lease","arguments":{"action":"bogus"}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"ping","params":"bad"}),
        json!({"jsonrpc":"2.0","method":"ping"}),
    ];
    for msg in rejected_calls {
        let out = fx
            .mcp
            .dispatch(&PgFixture::session("GhostPro"), &msg, T0 + 60.0)
            .await;
        if let McpOutcome::Reply(r) = out {
            assert!(
                r.get("error").is_some() || r["result"]["isError"] == true,
                "expected error reply: {r}"
            );
        }
    }
    assert_eq!(fx.member_presence_rows().await, before_mp);
    assert!(member_row(&fx.snap(T0 + 70.0, false).await, "GhostPro").is_none());

    fx.close().await;
}

#[tokio::test]
async fn pg_multi_role_planner_pings_do_not_extend_prover_h_or_hide_sw_in_w() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-multi", "n-multi").await;
    let planner_only_multi = McpSession::from_auth(AuthContext {
        member_id: Some("Multi".into()),
        roles: BTreeSet::from(["planner".into()]),
        primary_role: Some("planner".into()),
        ..Default::default()
    });
    let pure_planner = McpSession::from_auth(AuthContext {
        member_id: Some("PurePlan".into()),
        roles: BTreeSet::from(["planner".into()]),
        primary_role: Some("planner".into()),
        ..Default::default()
    });

    // Prover substantive search (no lease) at T0.
    fx.call_tool(
        "Multi",
        "search_knowledge",
        json!({"scope": "lemmas", "query": "ring"}),
        T0,
    )
    .await;
    let presence_after_work = fx.member_presence_rows().await;
    assert_eq!(presence_after_work.len(), 1);
    assert_eq!(presence_after_work[0].1, "search_knowledge");

    // Planner-only pings for the same member keep general tracker liveness fresh
    // without writing PG `member_presence` or refreshing `last_prover_seen_at`.
    for now in [T0 + 60.0, T0 + 120.0, T0 + 180.0, T0 + 240.0] {
        for s in [&planner_only_multi, &pure_planner] {
            let out = fx
                .mcp
                .dispatch(
                    s,
                    &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
                    now,
                )
                .await;
            assert!(matches!(out, McpOutcome::Reply(ref r) if r["result"] == json!({})));
        }
    }
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    // Within W=300s from last Prover work: still `working` even though Prover TTL
    // (180s from T0) expired and only planner heartbeats continued.
    let in_w = fx.snap(T0 + 250.0, false).await;
    assert_eq!(prover_state(&in_w, "Multi"), Some("working"));
    assert_eq!(in_w["online"]["provers"]["count"], 1);
    assert_eq!(in_w["online"]["provers"]["working_count"], 1);
    assert_eq!(in_w["online"]["provers"]["connected_count"], 0);
    assert!(member_row(&in_w, "PurePlan").is_none());

    // Past W while planner-only heartbeats continue (T0+290, T0+300): Multi is
    // removed from `online.provers` despite tracker liveness and lingering PG row.
    for now in [T0 + 290.0, T0 + 300.0] {
        fx.mcp
            .dispatch(
                &planner_only_multi,
                &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
                now,
            )
            .await;
    }
    let past_w = fx.snap(T0 + 305.0, false).await;
    assert!(member_row(&past_w, "Multi").is_none());
    assert!(member_row(&past_w, "PurePlan").is_none());
    assert_eq!(past_w["online"]["provers"]["count"], 0);
    assert_eq!(past_w["online"]["provers"]["working_count"], 0);
    assert_eq!(past_w["online"]["provers"]["connected_count"], 0);
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    // One Prover ping re-connects Multi; pure planner ping still does not.
    let out = fx.rpc("Multi", "ping", json!({}), T0 + 310.0).await;
    assert!(matches!(out, McpOutcome::Reply(ref r) if r["result"] == json!({})));
    fx.mcp
        .dispatch(
            &pure_planner,
            &json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {}}),
            T0 + 311.0,
        )
        .await;
    let re = fx.snap(T0 + 320.0, false).await;
    assert_eq!(prover_state(&re, "Multi"), Some("connected"));
    assert!(member_row(&re, "PurePlan").is_none());
    assert_eq!(re["online"]["provers"]["count"], 1);
    assert_eq!(re["online"]["provers"]["connected_count"], 1);
    assert_eq!(re["online"]["provers"]["working_count"], 0);
    assert_eq!(fx.member_presence_rows().await, presence_after_work);

    fx.close().await;
}
