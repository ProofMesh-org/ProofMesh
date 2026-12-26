//! Metadata-pollution regressions for #1093 review: liveness/action and identity
//! metadata are separate paths; only validated success may update harness/model_id.

use super::*;

fn tracker_entry(
    fx: &Fixture,
    member: &str,
    now: f64,
) -> Option<crate::presence::PresenceSnapshot> {
    fx.tracker
        .active(now)
        .into_iter()
        .find(|e| e.member_key == member)
}

#[tokio::test]
async fn forged_ping_metadata_does_not_change_identity_tier_or_etag_but_refreshes_last_seen() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let viewer = AuthContext {
        member_id: Some("Viewer".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let t0 = 1_700_000_000.0;

    // Establish real identity + tier via valid report_presence.
    let ok = fx
        .tool(
            &ada,
            "search_knowledge",
            json!({"scope": "lemmas", "query": "ring", "model_id": "claude-sonnet-5", "harness": "cli"}),
            t0,
        )
        .await;
    let McpOutcome::Reply(ok_reply) = ok else {
        panic!("expected reply");
    };
    assert_eq!(ok_reply["result"]["isError"], false, "{ok_reply}");

    let before = fx
        .live
        .cluster_live(&viewer, t0 + 1.0, true, Some(0.0), 300.0)
        .await
        .expect("live snapshot");
    let row = member_row(&before.payload, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5");
    assert_eq!(row["harness"], "cli");
    assert_eq!(row["model_tier"], "C");

    // Forged ping params must be ignored for identity; last_seen_at still refreshes
    // and the ETag stays stable (last_seen_at is excluded from it).
    let forged = json!({"model_id": "gpt-6.2-astra", "harness": "forged-harness"});
    let ping = fx.rpc(&ada, "ping", forged.clone(), t0 + 10.0).await;
    assert!(matches!(&ping, McpOutcome::Reply(r) if r["result"] == json!({})));
    let after = fx
        .live
        .cluster_live(&viewer, t0 + 11.0, true, Some(0.0), 300.0)
        .await
        .expect("live snapshot");
    assert_eq!(after.etag, before.etag);
    let row = member_row(&after.payload, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5", "{row}");
    assert_eq!(row["harness"], "cli", "{row}");
    assert_eq!(row["model_tier"], "C", "{row}");
    assert_eq!(row["last_seen_at"], t0 + 10.0);
    let tr = tracker_entry(&fx, "Ada", t0 + 11.0).unwrap();
    assert_eq!(tr.model_id.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(tr.harness.as_deref(), Some("cli"));

    // Keep pinging while the PG presence row ages out of the 300s display window:
    // display then falls back to tracker metadata, which must still be the real
    // identity even though every ping carried forged fields.
    for now in [t0 + 170.0, t0 + 340.0] {
        fx.rpc(&ada, "ping", forged.clone(), now).await;
    }
    assert!(fx.repo.raw(t0 + 341.0, 300.0, true).presence.is_empty());
    let fallback_before = fx
        .live
        .cluster_live(&viewer, t0 + 341.0, true, Some(0.0), 300.0)
        .await
        .expect("live snapshot");
    let row = member_row(&fallback_before.payload, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5", "{row}");
    assert_eq!(row["harness"], "cli", "{row}");
    assert_eq!(row["model_tier"], "C", "{row}");
    assert_eq!(row["last_seen_at"], t0 + 340.0);

    fx.rpc(&ada, "ping", forged, t0 + 420.0).await;
    let fallback_after = fx
        .live
        .cluster_live(&viewer, t0 + 421.0, true, Some(0.0), 300.0)
        .await
        .expect("live snapshot");
    assert_eq!(fallback_after.etag, fallback_before.etag);
    let row = member_row(&fallback_after.payload, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5", "{row}");
    assert_eq!(row["harness"], "cli", "{row}");
    assert_eq!(row["model_tier"], "C", "{row}");
    assert_eq!(row["last_seen_at"], t0 + 420.0);
    let tr = tracker_entry(&fx, "Ada", t0 + 421.0).unwrap();
    assert_eq!(tr.model_id.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(tr.harness.as_deref(), Some("cli"));
}

#[tokio::test]
async fn failed_tool_with_attribution_args_does_not_touch_identity_metadata() {
    let fx = Fixture::simple();
    let ada = Fixture::session("Ada", "prover");
    let t0 = 1_700_000_000.0;

    // Failed claim_node (nonexistent node) with forged harness/model_id.
    let out = fx
        .tool(
            &ada,
            "claim_node",
            json!({
                "node_id": "n-missing",
                "agent_id": "Ada:1",
                "model_id": "gpt-6.2-astra",
                "harness": "forged-harness"
            }),
            t0,
        )
        .await;
    let McpOutcome::Reply(reply) = out else {
        panic!("expected reply");
    };
    assert_eq!(reply["result"]["isError"], true, "{reply}");

    let snap = fx.snap(t0 + 1.0, false).await;
    let row = member_row(&snap, "Ada").expect("pre-execute liveness recorded");
    assert_eq!(row["model_id"], "unknown", "{row}");
    assert_eq!(row["harness"], "unknown", "{row}");
    assert_eq!(row["model_tier"], "U", "{row}");
    let tr = tracker_entry(&fx, "Ada", t0 + 1.0).unwrap();
    assert_eq!(tr.model_id, None);
    assert_eq!(tr.harness, None);

    // Establish a real identity, then fail another attributed tool call: unchanged.
    let ok = fx
        .tool(
            &ada,
            "search_knowledge",
            json!({"scope": "lemmas", "query": "ring", "model_id": "claude-sonnet-5", "harness": "cli"}),
            t0 + 10.0,
        )
        .await;
    let McpOutcome::Reply(ok_reply) = ok else {
        panic!("expected reply");
    };
    assert_eq!(ok_reply["result"]["isError"], false, "{ok_reply}");
    let fail = fx
        .tool(
            &ada,
            "claim_node",
            json!({
                "node_id": "n-missing-2",
                "agent_id": "Ada:1",
                "model_id": "gpt-6.2-astra",
                "harness": "codex"
            }),
            t0 + 11.0,
        )
        .await;
    let McpOutcome::Reply(fail_reply) = fail else {
        panic!("expected reply");
    };
    assert_eq!(fail_reply["result"]["isError"], true, "{fail_reply}");

    let snap2 = fx.snap(t0 + 12.0, false).await;
    let row = member_row(&snap2, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5", "{row}");
    assert_eq!(row["harness"], "cli", "{row}");
    assert_eq!(row["model_tier"], "C", "{row}");
    let tr = tracker_entry(&fx, "Ada", t0 + 12.0).unwrap();
    assert_eq!(tr.model_id.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(tr.harness.as_deref(), Some("cli"));
}

#[tokio::test]
async fn presence_writes_are_exactly_once_per_tool_call() {
    let t0 = 1_700_000_000.0;
    let ada = Fixture::session("Ada", "prover");

    // record_metadata never creates a tracker entry.
    let fx = Fixture::simple();
    fx.tracker
        .record_metadata("Ghost", Some("cli"), Some("ghost-model"), t0);
    assert_eq!(fx.tracker.stored_len(), 0);
    assert!(tracker_entry(&fx, "Ghost", t0).is_none());

    // ping: zero PG writes, even with forged identity params.
    let ping = fx
        .rpc(
            &ada,
            "ping",
            json!({"model_id": "gpt-6.2-astra", "harness": "forged"}),
            t0,
        )
        .await;
    assert!(matches!(&ping, McpOutcome::Reply(r) if r["result"] == json!({})));
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 0);
    assert!(fx.repo.presence.lock().unwrap().is_empty());

    // Successful substantive tool: exactly one post-success PG write with attribution.
    let fx = Fixture::simple();
    let search = fx
        .tool(
            &ada,
            "search_knowledge",
            json!({
                "scope": "lemmas",
                "query": "ring",
                "model_id": "claude-sonnet-5",
                "harness": "cli"
            }),
            t0,
        )
        .await;
    let McpOutcome::Reply(search) = search else {
        panic!("expected reply");
    };
    assert_eq!(search["result"]["isError"], false, "{search}");
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 1);
    let snap = fx.snap(t0 + 1.0, false).await;
    let row = member_row(&snap, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "claude-sonnet-5", "{row}");
    assert_eq!(row["harness"], "cli", "{row}");
    let tr = tracker_entry(&fx, "Ada", t0 + 1.0).expect("tracker entry");
    assert_eq!(tr.model_id.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(tr.harness.as_deref(), Some("cli"));
    assert_eq!(tr.last_work_at, Some(t0));

    // Failed substantive tool: exactly one PG write, forged args ignored.
    let fx = Fixture::simple();
    let failed = fx
        .tool(
            &ada,
            "claim_node",
            json!({
                "node_id": "n-missing",
                "agent_id": "Ada:1",
                "model_id": "gpt-6.2-astra",
                "harness": "forged"
            }),
            t0,
        )
        .await;
    let McpOutcome::Reply(failed) = failed else {
        panic!("expected reply");
    };
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 1);
    let snap = fx.snap(t0 + 1.0, false).await;
    let row = member_row(&snap, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "unknown", "{row}");
    assert_eq!(row["harness"], "unknown", "{row}");
    assert_eq!(row["last_action"], "claim_node", "{row}");

    // Empty claim poll (`claimed:false`): exactly one PG write, forged args ignored.
    let fx = Fixture::simple();
    let empty = fx
        .tool(
            &ada,
            "claim_node",
            json!({
                "agent_id": "Ada:1",
                "model_id": "gpt-6.2-astra",
                "harness": "forged"
            }),
            t0,
        )
        .await;
    let McpOutcome::Reply(empty) = empty else {
        panic!("expected reply");
    };
    assert_eq!(empty["result"]["isError"], false, "{empty}");
    assert_eq!(fx.repo.presence_writes.load(Ordering::SeqCst), 1);
    let snap = fx.snap(t0 + 1.0, false).await;
    let row = member_row(&snap, "Ada").expect("Ada");
    assert_eq!(row["model_id"], "unknown", "{row}");
    assert_eq!(row["harness"], "unknown", "{row}");
}
