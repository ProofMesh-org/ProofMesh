//! End-to-end multi-role heartbeat and lease-only `last_action`/ETag regressions (#1093).
//! Split out of `presence_tests.rs` to stay within the #880 1000-line module limit
//! while reusing its `Fixture` and MCP/live stubs without duplication.

use super::*;

#[tokio::test]
async fn multi_role_planner_pings_keep_sw_in_w_then_drop_until_prover_ping() {
    let fx = Fixture::simple();
    let prover = Fixture::session("Multi", "prover");
    let planner_only = Fixture::session("Multi", "planner");
    let solo_planner = Fixture::session("SoloPlan", "planner");
    let t0 = 1_700_000_000.0;

    // Prover substantive work at t0 (no lease acquired by search_knowledge).
    let out = fx
        .tool(
            &prover,
            "search_knowledge",
            json!({"scope": "lemmas", "query": "ring"}),
            t0,
        )
        .await;
    assert!(matches!(&out, McpOutcome::Reply(r) if r["result"]["isError"] == false));
    assert_eq!(
        prover_state(&fx.snap(t0 + 1.0, false).await, "Multi"),
        Some("working")
    );

    // Planner-only token keeps pinging: inside W (300s) Ada stays `working`, even
    // after Prover heartbeat TTL (180s) has expired since the last Prover activity.
    for offset in [50.0, 100.0, 150.0, 200.0, 240.0] {
        fx.rpc(&planner_only, "ping", json!({}), t0 + offset).await;
        fx.rpc(&solo_planner, "ping", json!({}), t0 + offset).await;
    }
    let in_w = fx.snap(t0 + 250.0, false).await;
    assert_eq!(prover_state(&in_w, "Multi"), Some("working"));
    assert_eq!(in_w["online"]["provers"]["count"], 1);
    assert_eq!(in_w["online"]["provers"]["working_count"], 1);
    assert_eq!(in_w["online"]["provers"]["connected_count"], 0);
    assert!(member_row(&in_w, "SoloPlan").is_none());
    let tr_in_w = fx
        .tracker
        .active(t0 + 250.0)
        .into_iter()
        .find(|e| e.member_key == "Multi")
        .unwrap();
    assert!(tr_in_w.connected && tr_in_w.work_recent && !tr_in_w.prover_connected);
    assert_eq!(tr_in_w.last_work_at, Some(t0));

    // Past W (t0+300) with continuous planner-only pings: general tracker entry
    // remains alive (`connected`), but member leaves `online.provers` entirely.
    fx.rpc(&planner_only, "ping", json!({}), t0 + 290.0).await;
    fx.rpc(&planner_only, "ping", json!({}), t0 + 300.0).await;
    let past_w = fx.snap(t0 + 301.0, false).await;
    assert!(member_row(&past_w, "Multi").is_none());
    assert!(member_row(&past_w, "SoloPlan").is_none());
    assert_eq!(past_w["online"]["provers"]["count"], 0);
    assert_eq!(past_w["online"]["provers"]["working_count"], 0);
    assert_eq!(past_w["online"]["provers"]["connected_count"], 0);
    let tr_past_w = fx
        .tracker
        .active(t0 + 301.0)
        .into_iter()
        .find(|e| e.member_key == "Multi")
        .expect("planner pings still keep general tracker entry alive");
    assert!(tr_past_w.connected && !tr_past_w.prover_connected && !tr_past_w.work_recent);

    // One subsequent Prover ping reconnects the member (connected, not working).
    fx.rpc(&prover, "ping", json!({}), t0 + 310.0).await;
    let reconnected = fx.snap(t0 + 311.0, false).await;
    assert_eq!(prover_state(&reconnected, "Multi"), Some("connected"));
    assert_eq!(reconnected["online"]["provers"]["count"], 1);
    assert_eq!(reconnected["online"]["provers"]["connected_count"], 1);
    assert_eq!(reconnected["online"]["provers"]["working_count"], 0);
    assert_eq!(
        reconnected["online"]["provers"]["members"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Out-of-order older Prover ping (t0+200) must not pull last_prover_seen_at
    // (t0+310) back: at t0+475 age from t0+310 is 165s (<180), from t0+200 is 275s.
    fx.rpc(&prover, "ping", json!({}), t0 + 200.0).await;
    assert_eq!(
        prover_state(&fx.snap(t0 + 475.0, false).await, "Multi"),
        Some("connected")
    );
    assert!(member_row(&fx.snap(t0 + 490.0, false).await, "Multi").is_none());
}

#[tokio::test]
async fn lease_only_ping_keeps_last_action_etag_and_state_counts() {
    let fx = Fixture::simple();
    let t0 = 1_700_000_000.0;
    fx.repo.seed_lease("node-lease-only", "Ada", t0 + 1_800.0);
    // PG presence row is >300s old (excluded from SQL online window).
    fx.repo.presence.lock().unwrap().insert(
        "Ada".into(),
        MemberPresenceRecord {
            member_key: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: "cli".into(),
            model_id: "model-x".into(),
            last_seen_at: t0 - 10.0,
            last_action: "claim_node".into(),
        },
    );
    assert!(fx.repo.raw(t0 + 400.0, 300.0, false).presence.is_empty());
    assert!(fx.tracker.is_empty());

    let viewer = AuthContext {
        member_id: Some("Viewer".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let priv_before = fx
        .live
        .cluster_live(&viewer, t0 + 400.0, false, Some(0.0), 300.0)
        .await
        .unwrap();
    let pub_before = fx
        .live
        .cluster_live(&viewer, t0 + 400.0, true, Some(0.0), 300.0)
        .await
        .unwrap();
    let online_before = fx
        .live
        .cluster_live_sections(
            &viewer,
            t0 + 400.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();

    let b_row = member_row(&priv_before.payload, "Ada").expect("Ada lease-only present");
    assert_eq!(b_row["last_action"], "claim_node");
    assert_eq!(b_row["state"], "working");
    assert_eq!(priv_before.payload["online"]["provers"]["count"], 1);
    assert_eq!(priv_before.payload["online"]["provers"]["working_count"], 1);
    assert_eq!(
        priv_before.payload["online"]["provers"]["connected_count"],
        0
    );

    // Pure ping after tracker entry expired creates a FRESH tracker entry whose
    // `last_action` is "ping", without touching PG `member_presence`.
    let ada = Fixture::session("Ada", "prover");
    fx.rpc(&ada, "ping", json!({}), t0 + 410.0).await;
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
    let tr_after = &fx.tracker.active(t0 + 411.0)[0];
    assert_eq!(tr_after.last_action, "ping");
    assert!(tr_after.prover_connected && !tr_after.work_recent);

    let priv_after = fx
        .live
        .cluster_live(&viewer, t0 + 411.0, false, Some(0.0), 300.0)
        .await
        .unwrap();
    let pub_after = fx
        .live
        .cluster_live(&viewer, t0 + 411.0, true, Some(0.0), 300.0)
        .await
        .unwrap();
    let online_after = fx
        .live
        .cluster_live_sections(
            &viewer,
            t0 + 411.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();

    assert_eq!(priv_after.etag, priv_before.etag);
    assert_eq!(pub_after.etag, pub_before.etag);
    assert_eq!(online_after.etag, online_before.etag);

    let a_row = member_row(&priv_after.payload, "Ada").unwrap();
    assert_eq!(a_row["last_action"], "claim_node");
    assert_eq!(a_row["state"], "working");
    assert_eq!(a_row["last_seen_at"], t0 + 410.0);
    assert_eq!(a_row["active_leased_nodes"], 1);
    assert_eq!(a_row["leased_nodes"], 1);
    assert_eq!(priv_after.payload["online"]["provers"]["count"], 1);
    assert_eq!(priv_after.payload["online"]["provers"]["working_count"], 1);
    assert_eq!(
        priv_after.payload["online"]["provers"]["connected_count"],
        0
    );
}
