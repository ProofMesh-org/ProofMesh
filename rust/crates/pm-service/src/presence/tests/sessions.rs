#[tokio::test]
async fn pure_ping_writes_nothing_to_repo_and_keeps_member_connected_until_ttl() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let t0 = 1_700_000_000.0;

    for step in 0..5u32 {
        let now = t0 + f64::from(step) * 60.0;
        let calls_before = fx.repo.total_calls.load(Ordering::SeqCst);
        let out = fx.rpc(&ada, "ping", json!({}), now).await;
        let McpOutcome::Reply(reply) = out else {
            panic!("ping must return a JSON-RPC reply");
        };
        assert_eq!(reply["result"], json!({}));
        assert!(reply.get("error").is_none());
        assert_eq!(fx.repo.total_calls.load(Ordering::SeqCst), calls_before);
        assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
        assert!(fx.repo.presence.lock().unwrap().is_empty());

        let snap = fx.snap(now, false).await;
        assert_eq!(prover_state(&snap, "Ada"), Some("connected"));
        assert_eq!(member_row(&snap, "Ada").unwrap()["active_leased_nodes"], 0);
        assert_eq!(member_row(&snap, "Ada").unwrap()["leased_nodes"], 0);
        assert_eq!(snap["online"]["provers"]["connected_count"], 1);
        assert_eq!(snap["online"]["provers"]["working_count"], 0);
        assert_eq!(snap["online"]["provers"]["count"], 1);
        assert_eq!(snap["online"]["provers"]["active_leased_nodes"], 0);
    }

    let last_ping = t0 + 240.0;
    assert_eq!(
        prover_state(&fx.snap(last_ping + 179.0, false).await, "Ada"),
        Some("connected")
    );
    let after_ttl = fx.snap(last_ping + 180.0, false).await;
    assert!(member_row(&after_ttl, "Ada").is_none());
    assert_eq!(after_ttl["online"]["provers"]["connected_count"], 0);
    assert_eq!(after_ttl["online"]["provers"]["count"], 0);
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anonymous_unbound_and_verifier_sessions_do_not_populate_tracker() {
    let fx = Fixture::simple();
    // member_id = None (e.g. host token): not recorded.
    let unbound = McpSession::from_auth(AuthContext {
        primary_role: Some("prover".into()),
        ..Default::default()
    });
    fx.rpc(&unbound, "ping", json!({}), 100.0).await;
    assert!(fx.tracker.is_empty());

    // Verifier role is rejected with -32003 before ping handling: not recorded.
    let verifier = Fixture::session("Verif", "verifier");
    let out = fx.rpc(&verifier, "ping", json!({}), 100.0).await;
    let McpOutcome::Reply(reply) = out else {
        panic!("reply")
    };
    assert_eq!(reply["error"]["code"], -32003);
    assert!(fx.tracker.is_empty());

    // Planner-only ping refreshes tracker but is excluded from provers.
    let planner = Fixture::session("Plan", "planner");
    fx.rpc(&planner, "ping", json!({}), 100.0).await;
    assert_eq!(fx.tracker.stored_len(), 1);
    assert!(member_row(&fx.snap(101.0, false).await, "Plan").is_none());
}

#[tokio::test]
async fn handshake_only_tools_list_is_connected_not_working_and_expires_at_ttl() {
    let fx = Fixture::simple();
    let bob = Fixture::session("Bob", "prover");
    let t0 = 1_700_000_000.0;

    fx.rpc(
        &bob,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
        t0,
    )
    .await;
    assert_eq!(fx.repo.total_calls.load(Ordering::SeqCst), 0);
    fx.rpc(&bob, "tools/list", json!({}), t0 + 1.0).await;

    let pg_row = fx
        .repo
        .presence
        .lock()
        .unwrap()
        .get("Bob")
        .cloned()
        .unwrap();
    assert_eq!(pg_row.last_action, "tools/list");

    let snap = fx.snap(t0 + 30.0, false).await;
    assert_eq!(prover_state(&snap, "Bob"), Some("connected"));
    assert_eq!(snap["online"]["provers"]["working_count"], 0);
    assert_eq!(snap["online"]["provers"]["connected_count"], 1);

    // PG member_presence is still inside 300s SQL window at t0+185, yet TTL expired.
    assert_eq!(fx.repo.raw(t0 + 185.0, 300.0, true).presence.len(), 1);
    let after = fx.snap(t0 + 185.0, false).await;
    assert!(member_row(&after, "Bob").is_none());
    assert_eq!(after["online"]["provers"]["connected_count"], 0);
}
