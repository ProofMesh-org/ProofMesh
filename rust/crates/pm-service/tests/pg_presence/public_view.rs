#[tokio::test]
async fn pg_public_redaction_online_section_and_etag_compatibility() {
    let Some(fx) = PgFixture::fixture().await else {
        return;
    };
    fx.insert_task_and_node("t-pub", "node-private-id").await;
    // Seed expiring lease + presence with secret-bearing strings via report_presence.
    sqlx::query(
        "UPDATE nodes SET status='LEASED', claimed_by='Ada:slot1', lease_expires_at=$2, lease_epoch=4, model_id=$3, harness='cli' WHERE node_id=$1",
    )
    .bind("node-private-id")
    .bind(T0 + 60.0)
    .bind(format!("model-{SECRET_TOKEN}"))
    .execute(fx.pool.pool())
    .await
    .unwrap();
    fx.repo
        .report_presence(&pm_domain::ReportPresenceRequest {
            member_key: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("h-{SECRET_TOKEN}"),
            model_id: format!("m-{SECRET_TOKEN}"),
            last_action: "claim_node".into(),
            now: T0,
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,member_key,started_at,last_activity_at,ended_at,outcome) \
         VALUES ('t-pub','node-private-id',1,3,'Ada:slot1','Ada', $1, $2, $2, 'VERIFIED')",
    )
    .bind(T0 - 100.0)
    .bind(T0 - 10.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at) \
         VALUES ('t-pub','node-private-id','Ada','prover','proof_idea','member','PRIVATE_NOTE_XYZ',$1)",
    )
    .bind(T0)
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // Ping Ada via in-memory tracker (also verify no PG overwrite).
    let presence_before = fx.member_presence_rows().await;
    fx.rpc("Ada", "ping", json!({}), T0 + 5.0).await;
    assert_eq!(fx.member_presence_rows().await, presence_before);

    let public_snap = fx.snap(T0 + 10.0, true).await;
    let private_snap = fx.snap(T0 + 10.0, false).await;
    let online_section = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            T0 + 10.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Online,
        )
        .await
        .unwrap();

    for snap in [&public_snap, &private_snap, &online_section.payload] {
        let p = &snap["online"]["provers"];
        assert!(p["count"].is_i64() || p["count"].is_u64());
        assert!(p["members"].is_array());
        assert!(p["active_leased_nodes"].is_i64());
        assert!(p["working_count"].is_u64());
        assert!(p["connected_count"].is_u64());
        let row = member_row(snap, "Ada").expect("Ada present");
        for legacy in [
            "member",
            "last_seen_at",
            "last_action",
            "harness",
            "model_id",
            "leased_nodes",
            "model_tier",
        ] {
            assert!(row.get(legacy).is_some(), "missing legacy field {legacy}");
        }
        assert_eq!(row["state"], "working");
        assert_eq!(row["active_leased_nodes"], 1);
        assert_eq!(row["leased_nodes"], 1);
        assert!(member_row(snap, "Ada").is_some());
    }
    assert_eq!(public_snap["online"]["provers"]["working_count"], 1);
    assert_eq!(public_snap["online"]["provers"]["connected_count"], 0);

    // Privacy boundaries preserved on public + view=online snapshots.
    for snap in [&public_snap, &online_section.payload] {
        let text = snap.to_string();
        assert!(!text.contains(SECRET_TOKEN), "secret leaked: {text}");
        assert!(!text.contains("PRIVATE_NOTE_XYZ"), "private note leaked");
        if let Some(activity) = snap.get("recent_activity") {
            assert_eq!(activity["recent_notes"], json!([]));
            if let Some(completions) = activity["recent_completions"].as_array() {
                for c in completions {
                    assert!(c.get("member_key").is_none(), "member_key leaked in public");
                }
            }
        }
        if let Some(alerts) = snap["alerts"].as_array() {
            for a in alerts {
                assert!(
                    !a.to_string().contains("node-private-id"),
                    "node id leaked in public alert"
                );
            }
        }
    }
    assert_eq!(
        private_snap["recent_activity"]["recent_notes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    fx.close().await;
}
