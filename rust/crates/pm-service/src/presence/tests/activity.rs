#[tokio::test]
async fn provers_set_is_driven_by_lease_memory_work_and_heartbeat_not_pg_presence() {
    let fx = Fixture::simple();
    // Seed PG member_presence with substantive last_action and fresh last_seen_at,
    // but NO lease and NO in-memory tracker entry.
    fx.repo.presence.lock().unwrap().insert(
        "PgOnly".into(),
        MemberPresenceRecord {
            member_key: "PgOnly".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: "cli".into(),
            model_id: "m".into(),
            last_seen_at: 1000.0,
            last_action: "claim_node".into(),
        },
    );
    let snap = fx.snap(1001.0, false).await;
    assert!(member_row(&snap, "PgOnly").is_none());
}

#[tokio::test]
async fn active_lease_keeps_working_beyond_300s_and_dedups_active_leased_nodes() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let t0 = 1_700_000_000.0;

    fx.repo.seed_lease("node-a", "Ada", t0 + 1800.0);
    let snap_310 = fx.snap(t0 + 310.0, false).await;
    assert_eq!(prover_state(&snap_310, "Ada"), Some("working"));
    assert_eq!(
        member_row(&snap_310, "Ada").unwrap()["active_leased_nodes"],
        1
    );
    assert_eq!(snap_310["online"]["provers"]["working_count"], 1);
    assert_eq!(snap_310["online"]["provers"]["connected_count"], 0);

    // Duplicate lease row for the same node_id must not double active_leased_nodes,
    // while legacy leased_nodes still counts lease rows (3 vs 2).
    fx.repo.seed_lease("node-a", "Ada", t0 + 1800.0);
    fx.repo.seed_lease("node-b", "Ada", t0 + 1800.0);
    let dedup = fx.snap(t0 + 320.0, false).await;
    assert_eq!(member_row(&dedup, "Ada").unwrap()["active_leased_nodes"], 2);
    assert_eq!(member_row(&dedup, "Ada").unwrap()["leased_nodes"], 3);
    // No PG row, no tracker entry and lease last_seen_at=None -> preserve null.
    assert!(member_row(&dedup, "Ada").unwrap()["last_seen_at"].is_null());

    // Ping while holding lease stays working; active_leased_nodes from leases only,
    // and tracker last_seen_at now supplies a numeric timestamp.
    fx.rpc(&ada, "ping", json!({}), t0 + 330.0).await;
    let pinged = fx.snap(t0 + 331.0, false).await;
    assert_eq!(prover_state(&pinged, "Ada"), Some("working"));
    assert_eq!(
        member_row(&pinged, "Ada").unwrap()["active_leased_nodes"],
        2
    );
    assert_eq!(member_row(&pinged, "Ada").unwrap()["leased_nodes"], 3);
    assert_eq!(
        member_row(&pinged, "Ada").unwrap()["last_seen_at"],
        t0 + 330.0
    );
    assert_eq!(pinged["online"]["provers"]["working_count"], 1);
    assert_eq!(pinged["online"]["provers"]["connected_count"], 0);
    assert_eq!(pinged["online"]["provers"]["active_leased_nodes"], 3);

    // Expired lease on another member neither lists them nor confers working.
    fx.repo.seed_lease("node-exp", "Zed", t0 + 400.0);
    let at_600 = fx.snap(t0 + 600.0, false).await;
    assert!(member_row(&at_600, "Zed").is_none());
    assert_eq!(
        member_row(&at_600, "Ada").unwrap()["active_leased_nodes"],
        2
    );
    // Once Ada's leases expire (t0+1800) and tracker TTL/work windows lapse, Ada leaves.
    let after_exp = fx.snap(t0 + 2000.0, false).await;
    assert!(member_row(&after_exp, "Ada").is_none());
    assert_eq!(after_exp["online"]["provers"]["working_count"], 0);
}

#[tokio::test]
async fn substantive_target_whitelist_and_tools_list_does_not_clear_working() {
    let fx = Fixture::simple();
    let t0 = 1_700_000_000.0;

    // manage_lease status/list resolve to non-substantive targets -> connected.
    for (idx, action) in ["status", "list"].into_iter().enumerate() {
        let member = format!("S{idx}");
        let s = Fixture::session(&member, "prover");
        fx.tool(&s, "manage_lease", json!({"action": action}), t0)
            .await;
        assert_eq!(
            prover_state(&fx.snap(t0 + 5.0, false).await, &member),
            Some("connected"),
            "manage_lease({action}) must be connected"
        );
        assert_eq!(
            member_row(&fx.snap(t0 + 5.0, false).await, &member).unwrap()["last_action"],
            "manage_lease"
        );
    }

    // manage_lease renew -> target renew_lease: failure -> connected, success -> working.
    let renew = Fixture::session("Renew", "prover");
    let failed_renew = fx
        .tool(
            &renew,
            "manage_lease",
            json!({"action": "renew", "node_id": "n"}),
            t0,
        )
        .await;
    assert!(matches!(&failed_renew, McpOutcome::Reply(r) if r["result"]["isError"] == true));
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Renew"),
        Some("connected")
    );
    *fx.repo.renew_ok.lock().unwrap() = true;
    fx.tool(
        &renew,
        "manage_lease",
        json!({"action": "renew", "node_id": "n"}),
        t0 + 5.0,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(t0 + 6.0, false).await, "Renew"),
        Some("working")
    );

    // Canonical draft submission: failure -> connected, success -> working.
    let draft = Fixture::session("Draft", "prover");
    fx.tool(&draft, "submit_proof", json!({"mode": "draft"}), t0)
        .await;
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Draft"),
        Some("connected")
    );
    let draft_ok = fx
        .tool(
            &draft,
            "submit_proof",
            json!({"mode": "draft", "node_id": "n-d", "proof_body": "by trivial"}),
            t0 + 2.0,
        )
        .await;
    assert!(matches!(&draft_ok, McpOutcome::Reply(r) if r["result"]["isError"] == false));
    assert_eq!(
        prover_state(&fx.snap(t0 + 5.0, false).await, "Draft"),
        Some("working")
    );

    // Substantive canonical search_knowledge -> working at now+310? No: W=300s.
    let ada = Fixture::session("Ada", "prover");
    fx.rpc(&ada, "tools/list", json!({}), t0).await;
    let out = fx
        .tool(
            &ada,
            "search_knowledge",
            json!({"scope": "lemmas", "query": "ring"}),
            t0 + 20.0,
        )
        .await;
    let McpOutcome::Reply(reply) = out else {
        panic!("reply")
    };
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(
        prover_state(&fx.snap(t0 + 30.0, false).await, "Ada"),
        Some("working")
    );

    // Later tools/list overwrites PG last_action to "tools/list": still working.
    fx.rpc(&ada, "tools/list", json!({}), t0 + 100.0).await;
    assert_eq!(
        fx.repo.presence.lock().unwrap()["Ada"].last_action,
        "tools/list"
    );
    assert_eq!(
        prover_state(&fx.snap(t0 + 200.0, false).await, "Ada"),
        Some("working")
    );

    // After W lapses (last_work t0+20 -> expires before t0+330), becomes connected
    // while ping TTL still live (ping at t0+290 -> expires t0+470), not working.
    fx.rpc(&ada, "ping", json!({}), t0 + 290.0).await;
    let after_w = fx.snap(t0 + 330.0, false).await;
    assert_eq!(prover_state(&after_w, "Ada"), Some("connected"));
}
