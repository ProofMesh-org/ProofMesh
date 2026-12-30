#[tokio::test]
async fn rbac_unknown_resolve_and_non_object_params_never_touch_presence() {
    let ctx = Ctx::new();
    let prover = Ctx::session("Pro", "prover");

    // Stage 1 canonical planner-only RBAC rejection.
    let r1 = ctx
        .tool(&prover, "manage_task", json!({"action":"create"}), 10.0)
        .await;
    assert_eq!(r1["error"]["code"], -32003);
    // Stage 3 resolved-target RBAC rejection (`list_work` -> `list_tasks`).
    let r2 = ctx
        .tool(&prover, "list_work", json!({"view":"tasks"}), 11.0)
        .await;
    assert_eq!(r2["error"]["code"], -32003, "{r2}");
    // Retired planner alias is rejected as an unknown public tool.
    let r3 = ctx.tool(&prover, "create_task", json!({}), 12.0).await;
    assert_eq!(r3["error"]["code"], -32602);
    // Retired admin alias is rejected as an unknown public tool.
    let r4 = ctx
        .tool(
            &prover,
            "revoke_global_notice",
            json!({"notice_id":1}),
            13.0,
        )
        .await;
    assert_eq!(r4["error"]["code"], -32602);

    // Unknown tool, missing tool name, non-object arguments.
    let u1 = ctx.tool(&prover, "no_such_tool_xyz", json!({}), 14.0).await;
    assert_eq!(u1["error"]["code"], -32602);
    let retired = ctx.tool(&prover, "verify_draft", json!({}), 14.5).await;
    assert_eq!(retired["error"]["code"], -32602);
    let planner = Ctx::session("PlanA", "planner");
    let retired_ce = ctx
        .tool(
            &planner,
            "review_count_counterexample",
            json!({
                "node_id": "n_1",
                "failure_id": 1,
                "decision": "dismiss",
                "review_note": "checked"
            }),
            14.7,
        )
        .await;
    assert_eq!(retired_ce["error"]["code"], -32602);
    let u2 = ctx
        .rpc(
            &prover,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"arguments":{}}}),
            15.0,
        )
        .await;
    assert!(matches!(u2, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602));
    let u3 = ctx.rpc(&prover, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"claim_node","arguments":"not-an-object"}}), 16.0).await;
    assert!(matches!(u3, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602));

    // Non-object top-level params on ping, tools/list, initialize, tools/call.
    for method in ["ping", "tools/list", "initialize", "tools/call"] {
        let out = ctx
            .rpc(
                &prover,
                json!({"jsonrpc":"2.0","id":2,"method":method,"params":[1,2]}),
                20.0,
            )
            .await;
        assert!(
            matches!(out, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602),
            "{method}"
        );
    }

    // orthogonal::resolve failures (after RBAC would pass, before note_mcp_activity).
    let f1 = ctx
        .tool(&prover, "manage_lease", json!({"action":"bogus"}), 30.0)
        .await;
    assert_eq!(f1["result"]["isError"], true);
    let f2 = ctx
        .tool(
            &prover,
            "search_knowledge",
            json!({"scope":"signatures","query":"x"}),
            31.0,
        )
        .await;
    assert_eq!(f2["result"]["isError"], true);
    // claim_node force_takeover without node_id fails orthogonal::resolve too.
    let f3 = ctx
        .tool(&prover, "claim_node", json!({"force_takeover":true}), 32.0)
        .await;
    assert_eq!(f3["result"]["isError"], true);

    // None of the above wrote tracker liveness/work or PG presence.
    assert_eq!(ctx.tracker.stored_len(), 0, "tracker must stay empty");
    assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 0);

    // Notifications (no `id`) never record presence and return NotificationAccepted.
    let n1 = ctx
        .rpc(
            &prover,
            json!({"jsonrpc":"2.0","method":"ping","params":{}}),
            40.0,
        )
        .await;
    assert!(matches!(n1, McpOutcome::NotificationAccepted));
    let n2 = ctx.rpc(&prover, json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"search_knowledge","arguments":{"scope":"lemmas","query":"ring"}}}), 41.0).await;
    assert!(matches!(n2, McpOutcome::NotificationAccepted));
    assert_eq!(ctx.tracker.stored_len(), 0);
    assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn planner_only_ping_refreshes_general_liveness_not_prover_liveness_or_work() {
    let ctx = Ctx::new();
    let prover = Ctx::session("Multi", "prover");
    let planner_only = Ctx::session("Multi", "planner");

    let w = ctx
        .tool(
            &prover,
            "search_knowledge",
            json!({"scope":"lemmas","query":"ring"}),
            100.0,
        )
        .await;
    assert_eq!(w["result"]["isError"], false);
    ctx.assert_working("Multi", 100.0);
    assert!(ctx.entry("Multi", 100.0).unwrap().prover_connected);

    // Same member's planner-only session pings: general liveness refreshes
    // and S_W stays intact, while last_prover_seen_at stays at t=100.
    for now in [105.0, 200.0, 285.0] {
        let p = ctx
            .rpc(
                &planner_only,
                json!({"jsonrpc":"2.0","id":2,"method":"ping","params":{}}),
                now,
            )
            .await;
        assert!(matches!(p, McpOutcome::Reply(ref r) if r["result"] == json!({})));
    }
    let e = ctx.entry("Multi", 285.0).unwrap();
    assert!(e.connected, "planner ping keeps general liveness");
    assert!(
        !e.prover_connected,
        "planner-only pings must not refresh prover TTL past 180s"
    );
    assert!(e.work_recent);
    assert_eq!(e.last_work_at, Some(100.0));
    assert_eq!(e.last_seen_at, 285.0);

    // After W also lapses (t0_work + 300 = 400), continued planner-only pings
    // keep the tracker entry alive in general terms but neither S_W nor H.
    ctx.rpc(
        &planner_only,
        json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
        405.0,
    )
    .await;
    let after_w = ctx.entry("Multi", 410.0).unwrap();
    assert!(after_w.connected);
    assert!(!after_w.work_recent);
    assert!(!after_w.prover_connected);

    // One Prover ping restores `prover_connected` without touching S_W.
    ctx.rpc(
        &prover,
        json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
        420.0,
    )
    .await;
    let re = ctx.entry("Multi", 421.0).unwrap();
    assert!(re.prover_connected && re.connected && !re.work_recent);
    assert_eq!(re.last_work_at, Some(100.0));

    // Out-of-order older Prover ping (t=200) cannot pull prover liveness back:
    // at t=585 age from 420 is 165s (<180), from 200 would be 385s (>=180).
    ctx.rpc(
        &prover,
        json!({"jsonrpc":"2.0","id":5,"method":"ping","params":{}}),
        200.0,
    )
    .await;
    let after_stale = ctx.entry("Multi", 585.0).unwrap();
    assert!(after_stale.prover_connected);
    assert_eq!(after_stale.last_seen_at, 420.0);
}
