#[tokio::test]
async fn failed_renew_and_nonexistent_node_are_connected_only_success_is_working() {
    let ctx = Ctx::new();
    let ada = Ctx::session("Ada", "prover");

    // Canonical manage_lease(action="renew") -> target renew_lease, repo NotFound.
    let out = ctx
        .tool(
            &ada,
            "manage_lease",
            json!({"action":"renew","node_id":"n-missing"}),
            100.0,
        )
        .await;
    assert_eq!(out["result"]["isError"], true);
    assert_eq!(out["result"]["content"][0]["type"], "text");
    ctx.assert_connected_not_working("Ada", 100.0);
    assert_eq!(
        ctx.entry("Ada", 100.0).unwrap().last_action,
        "manage_lease",
        "pre-execute liveness & display metadata still recorded"
    );
    assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 1);

    // A second failed renewal only updates last_seen_at.
    let out = ctx
        .tool(
            &ada,
            "manage_lease",
            json!({"action":"renew", "node_id":"n-missing-2"}),
            120.0,
        )
        .await;
    assert_eq!(out["result"]["isError"], true);
    ctx.assert_connected_not_working("Ada", 120.0);
    assert_eq!(ctx.entry("Ada", 120.0).unwrap().last_seen_at, 120.0);

    // Successful renewals refresh last_work_at for each member.
    *ctx.repo.renew_ok.lock().unwrap() = true;
    let ok = ctx
        .tool(
            &ada,
            "manage_lease",
            json!({"action":"renew","node_id":"n-ok"}),
            150.0,
        )
        .await;
    assert_eq!(ok["result"]["isError"], false);
    ctx.assert_working("Ada", 150.0);

    let bob = Ctx::session("Bob", "prover");
    let ok = ctx
        .tool(
            &bob,
            "manage_lease",
            json!({"action":"renew", "node_id":"n-bob"}),
            160.0,
        )
        .await;
    assert_eq!(ok["result"]["isError"], false);
    ctx.assert_working("Bob", 160.0);
}

#[tokio::test]
async fn claim_next_empty_poll_is_connected_and_success_is_working() {
    let ctx = Ctx::new();
    let ada = Ctx::session("Ada", "prover");
    let bob = Ctx::session("Bob", "prover");

    // Empty claim_next_node returns isError:false with claimed:false -> connected only.
    let empty = ctx.tool(&ada, "claim_node", json!({}), 100.0).await;
    assert_eq!(empty["result"]["isError"], false);
    ctx.assert_connected_not_working("Ada", 100.0);

    // Canonical claim_node without node_id also resolves to claim_next_node.
    let canon_empty = ctx.tool(&ada, "claim_node", json!({}), 110.0).await;
    assert_eq!(canon_empty["result"]["isError"], false);
    ctx.assert_connected_not_working("Ada", 110.0);

    // Successful automatic claims count as work.
    *ctx.repo.claim_next_lease.lock().unwrap() = Some(sample_lease("n-next", 120.0));
    let ok = ctx.tool(&ada, "claim_node", json!({}), 120.0).await;
    assert_eq!(ok["result"]["isError"], false);
    ctx.assert_working("Ada", 120.0);

    *ctx.repo.claim_next_lease.lock().unwrap() = Some(sample_lease("n-bob", 130.0));
    let ok = ctx.tool(&bob, "claim_node", json!({}), 130.0).await;
    assert_eq!(ok["result"]["isError"], false);
    ctx.assert_working("Bob", 130.0);

    // Targeted claim_node: nonexistent node fails -> connected; success -> working.
    let cara = Ctx::session("Cara", "prover");
    let miss = ctx
        .tool(&cara, "claim_node", json!({"node_id":"n-missing"}), 140.0)
        .await;
    assert_eq!(miss["result"]["isError"], true);
    ctx.assert_connected_not_working("Cara", 140.0);

    // force_takeover by non-planner is NativeToolError::Domain(Forbidden) -> connected.
    let force = ctx
        .tool(
            &cara,
            "claim_node",
            json!({"node_id":"n-x","force_takeover":true}),
            145.0,
        )
        .await;
    assert_eq!(force["result"]["isError"], true);
    ctx.assert_connected_not_working("Cara", 145.0);

    *ctx.repo.claim_node_lease.lock().unwrap() = Some(sample_lease("n-real", 150.0));
    let ok = ctx
        .tool(&cara, "claim_node", json!({"node_id":"n-real"}), 150.0)
        .await;
    assert_eq!(ok["result"]["isError"], false);
    ctx.assert_working("Cara", 150.0);
}
