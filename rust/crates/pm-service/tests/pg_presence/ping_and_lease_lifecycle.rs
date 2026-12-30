#[tokio::test]
async fn pg_pure_ping_never_writes_member_presence_or_extends_leases() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-ping", "n-ping").await;

    // Real claim_node via MCP -> real lease + member_presence row.
    fx.call_tool(
        "Ada",
        "claim_node",
        json!({"node_id": "n-ping", "agent_id": "Ada:1", "model_id": "gpt-6.2-astra"}),
        T0,
    )
    .await;
    let presence_before = fx.member_presence_rows().await;
    let leases_before = fx.node_lease_rows().await;
    assert_eq!(presence_before.len(), 1);
    assert_eq!(presence_before[0].0, "Ada");
    assert_eq!(leases_before.len(), 1);
    let expires_at = leases_before[0].2.unwrap();
    let epoch = leases_before[0].3;
    assert!(
        expires_at > T0 + 450.0,
        "initial lease expiry {expires_at} should exceed T0+450"
    );

    // 50 pure MCP heartbeats from multiple authenticated members + initialize.
    for step in 0..50 {
        let now = T0 + 10.0 + f64::from(step);
        for member in ["Ada", "Bob", "Cara"] {
            let out = fx.rpc(member, "ping", json!({}), now).await;
            let McpOutcome::Reply(reply) = out else {
                panic!("ping reply expected");
            };
            assert_eq!(reply["result"], json!({}));
        }
        fx.rpc("Bob", "initialize", json!({}), now).await;
    }

    // PG `member_presence` and `nodes` lease fields are byte-for-byte unchanged.
    assert_eq!(fx.member_presence_rows().await, presence_before);
    assert_eq!(fx.node_lease_rows().await, leases_before);

    // Monotonic snapshot reads:
    // 1) At T0+100 Bob/Cara's last heartbeat (T0+59) is still within 180s TTL.
    let snap_100 = fx.snap(T0 + 100.0, false).await;
    assert_eq!(prover_state(&snap_100, "Bob"), Some("connected"));
    assert_eq!(prover_state(&snap_100, "Cara"), Some("connected"));
    assert_eq!(snap_100["online"]["provers"]["connected_count"], 2);
    assert_eq!(prover_state(&snap_100, "Ada"), Some("working"));

    // 2) At T0+450 (>300s after claim, lease still valid) Ada stays working from
    // lease while Bob/Cara's 180s heartbeat TTL has lapsed and they leave.
    let snap = fx.snap(T0 + 450.0, false).await;
    assert_eq!(prover_state(&snap, "Ada"), Some("working"));
    assert_eq!(member_row(&snap, "Ada").unwrap()["active_leased_nodes"], 1);
    assert!(member_row(&snap, "Bob").is_none());
    assert!(member_row(&snap, "Cara").is_none());
    assert_eq!(snap["online"]["provers"]["working_count"], 1);
    assert_eq!(snap["online"]["provers"]["connected_count"], 0);
    assert_eq!(snap["online"]["provers"]["active_leased_nodes"], 1);

    // Far past lease expiry and all TTL windows: heartbeat never extended lease
    // and nobody is synthesized as working.
    let future = fx.snap(expires_at + 1.0, false).await;
    assert_eq!(future["online"]["provers"]["count"], 0);
    assert_eq!(future["online"]["provers"]["working_count"], 0);
    assert_eq!(future["online"]["provers"]["connected_count"], 0);
    assert_eq!(future["online"]["provers"]["active_leased_nodes"], 0);
    assert_eq!(fx.node_lease_rows().await, leases_before);
    assert_eq!(epoch, leases_before[0].3);

    fx.close().await;
}

#[tokio::test]
async fn pg_lease_idle_over_300s_handshake_ttl_and_work_window_lifecycle() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-life", "n-lease").await;

    fx.call_tool(
        "Ada",
        "claim_node",
        json!({"node_id": "n-lease", "agent_id": "Ada:1", "model_id": "gpt-6.2-astra"}),
        T0,
    )
    .await;

    // 400s later (>300s online window) with no MCP since claim: SQL PRESENCE is
    // empty for Ada, yet she stays `working` from the unexpired LEASED lease.
    let now_400 = T0 + 400.0;
    let raw = fx.repo.online_projection(now_400, 300.0).await.unwrap();
    assert!(raw.presence.iter().all(|p| p.member_key != "Ada"));
    assert_eq!(raw.active_leases.len(), 1);

    let priv_snap = fx.snap(now_400, false).await;
    assert_eq!(prover_state(&priv_snap, "Ada"), Some("working"));
    assert_eq!(
        member_row(&priv_snap, "Ada").unwrap()["active_leased_nodes"],
        1
    );
    assert_eq!(priv_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(priv_snap["online"]["provers"]["connected_count"], 0);

    let pub_snap = fx.snap(now_400, true).await;
    assert_eq!(prover_state(&pub_snap, "Ada"), Some("working"));
    assert_eq!(pub_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(
        member_row(&pub_snap, "Ada").unwrap()["last_action"],
        "claim_node"
    );

    // Lease-only pure ping: PG presence is >300s old and Ada's tracker entry from
    // T0 has expired. A fresh tracker `ping` entry must NOT replace lease's display
    // `last_action` ("claim_node") or churn ETag; state/counts stay `working`.
    let online_etag_before = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            now_400,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap()
        .etag;
    fx.rpc("Ada", "ping", json!({}), now_400 + 1.0).await;
    let online_after_ping = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            now_400 + 2.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();
    assert_eq!(online_after_ping.etag, online_etag_before);
    let ada_after_ping = member_row(&online_after_ping.payload, "Ada").unwrap();
    assert_eq!(ada_after_ping["last_action"], "claim_node");
    assert_eq!(ada_after_ping["state"], "working");
    assert_eq!(ada_after_ping["active_leased_nodes"], 1);
    assert_eq!(online_after_ping.payload["online"]["provers"]["count"], 1);
    assert_eq!(
        online_after_ping.payload["online"]["provers"]["working_count"],
        1
    );
    assert_eq!(
        online_after_ping.payload["online"]["provers"]["connected_count"],
        0
    );

    // Handshake-only client Bob: initialize + tools/list -> connected, not working.
    fx.rpc("Bob", "initialize", json!({}), now_400).await;
    fx.rpc("Bob", "tools/list", json!({}), now_400 + 1.0).await;
    let with_bob = fx.snap(now_400 + 30.0, false).await;
    assert_eq!(prover_state(&with_bob, "Bob"), Some("connected"));
    assert_eq!(
        member_row(&with_bob, "Bob").unwrap()["active_leased_nodes"],
        0
    );
    assert_eq!(with_bob["online"]["provers"]["connected_count"], 1);
    assert_eq!(with_bob["online"]["provers"]["working_count"], 1);
    assert_eq!(with_bob["online"]["provers"]["count"], 2);

    // After 1 TTL period from Bob's last handshake (last_seen T0+401 => expires T0+581),
    // Bob is gone even though his `member_presence` row is still inside SQL 300s.
    let after_bob_ttl = fx.snap(now_400 + 185.0, false).await;
    assert!(member_row(&after_bob_ttl, "Bob").is_none());
    assert_eq!(after_bob_ttl["online"]["provers"]["connected_count"], 0);
    assert_eq!(after_bob_ttl["online"]["provers"]["working_count"], 1);
    assert_eq!(prover_state(&after_bob_ttl, "Ada"), Some("working"));

    // Cara: ping and read-only tools keep `connected`, never `working`.
    let carar_t = now_400 + 200.0;
    fx.rpc("Cara", "ping", json!({}), carar_t).await;
    fx.call_tool(
        "Cara",
        "list_work",
        json!({"view": "open_nodes", "task_id": "t-life"}),
        carar_t + 1.0,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(carar_t + 10.0, false).await, "Cara"),
        Some("connected")
    );

    // Substantive `search_knowledge` -> working within W, then decays back to
    // `connected` (still heartbeating) once W lapses, then disappears after TTL.
    let work_t = carar_t + 50.0;
    fx.call_tool(
        "Cara",
        "search_knowledge",
        json!({"scope": "lemmas", "query": "lemma"}),
        work_t,
    )
    .await;
    assert_eq!(
        prover_state(&fx.snap(work_t + 60.0, false).await, "Cara"),
        Some("working")
    );
    // Keep heartbeating so `connected` never lapses. Ping refreshes tracker
    // `last_seen_at` only, never `last_work_at` and never PG `member_presence`.
    fx.rpc("Cara", "ping", json!({}), work_t + 120.0).await;
    let last_ping = work_t + 240.0;
    fx.rpc("Cara", "ping", json!({}), last_ping).await;
    assert_eq!(
        fx.member_presence_rows()
            .await
            .into_iter()
            .find(|r| r.0 == "Cara")
            .map(|r| r.1),
        Some("search_knowledge".into())
    );
    // Past work window (work_t + 320 > work_t + 300) but within connected TTL
    // (last_ping = work_t + 240 -> expires work_t + 420): now `connected`, not `working`.
    let between = fx.snap(work_t + 320.0, false).await;
    assert_eq!(prover_state(&between, "Cara"), Some("connected"));
    assert!(member_row(&between, "Cara").is_some_and(|m| m["active_leased_nodes"] == 0));
    // After connected TTL also lapses (at last_ping + 180): Cara leaves provers.
    let after_all = fx.snap(last_ping + 180.0, false).await;
    assert!(member_row(&after_all, "Cara").is_none());
    assert_eq!(after_all["online"]["provers"]["connected_count"], 0);

    fx.close().await;
}
