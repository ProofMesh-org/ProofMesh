#[tokio::test]
async fn snapshots_views_privacy_and_etag_semantics_hold() {
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Ada".to_string(), vec![("*".to_string(), "S".to_string())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
        ..Default::default()
    };
    let secret_cfg = StaticTokenConfig {
        public_dashboard: true,
        host_token: Some("pm_hosttoken_0123456789abcdef0123456789abcdef".into()),
        ..Default::default()
    };
    let fx = Fixture::new(tiers, &secret_cfg);
    fx.repo.recent_notes.lock().unwrap().push(TaskNote {
        note_id: 1,
        task_id: "secret-task".into(),
        node_id: None,
        author_member: "Ada".into(),
        author_role: "prover".into(),
        kind: "proof_idea".into(),
        authority: "member".into(),
        content: "private note must not leak".into(),
        created_at: 1.0,
    });

    let t0 = 1_700_000_000.0;
    fx.repo.seed_lease("node-secret-id", "Ada", t0 + 3600.0);
    let ada = Fixture::session("Ada", "prover");
    fx.rpc(&ada, "ping", json!({}), t0).await;
    let bob = Fixture::session("Bob", "prover");
    fx.rpc(&bob, "ping", json!({}), t0 + 10.0).await;

    let auth_viewer = AuthContext {
        member_id: Some("Viewer".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let admin = AuthContext {
        member_id: Some("Ops".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    };

    let owner_priv = fx
        .live
        .cluster_live(
            &AuthContext {
                member_id: Some("Ada".into()),
                ..auth_viewer.clone()
            },
            t0 + 20.0,
            false,
            Some(0.0),
            300.0,
        )
        .await
        .unwrap()
        .payload;
    let viewer_priv = fx
        .live
        .cluster_live(&auth_viewer, t0 + 20.0, false, Some(0.0), 300.0)
        .await
        .unwrap()
        .payload;
    let public_full = fx.snap(t0 + 20.0, true).await;
    let online_pub = fx.online_section(t0 + 20.0, true).await;
    let dash_omit = fx
        .live
        .cluster_live_sections(
            &AuthContext::default(),
            t0 + 20.0,
            true,
            Some(0.0),
            300.0,
            LiveSections::Dashboard {
                tasks_summary: false,
                leaderboards: false,
            },
        )
        .await
        .unwrap()
        .payload;

    for snap in [
        &owner_priv,
        &viewer_priv,
        &public_full,
        &online_pub,
        &dash_omit,
    ] {
        let provers = &snap["online"]["provers"];
        assert_eq!(
            provers["count"],
            provers["members"].as_array().unwrap().len() as u64
        );
        assert_eq!(provers["working_count"], 1);
        assert_eq!(provers["connected_count"], 1);
        assert_eq!(
            provers["count"],
            provers["working_count"].as_u64().unwrap()
                + provers["connected_count"].as_u64().unwrap()
        );
        assert_eq!(provers["active_leased_nodes"], 1);
        assert_eq!(prover_state(snap, "Ada"), Some("working"));
        assert_eq!(prover_state(snap, "Bob"), Some("connected"));
        assert_eq!(member_row(snap, "Ada").unwrap()["active_leased_nodes"], 1);
        assert_eq!(member_row(snap, "Bob").unwrap()["active_leased_nodes"], 0);
        assert!(!snap
            .to_string()
            .contains("pm_hosttoken_0123456789abcdef0123456789abcdef"));
        assert!(!provers.to_string().contains("node-secret-id"));
        assert_eq!(snap["online"]["total_nodes"], 2);
    }
    assert_eq!(online_pub["online"]["window_seconds"], 300.0);
    assert_ne!(member_row(&viewer_priv, "Ada").unwrap()["model_tier"], "S");
    assert_eq!(member_row(&public_full, "Ada").unwrap()["model_tier"], "U");
    assert_eq!(member_row(&owner_priv, "Ada").unwrap()["model_tier"], "S");
    assert_eq!(public_full["recent_activity"]["recent_notes"], json!([]));
    assert!(!public_full
        .to_string()
        .contains("private note must not leak"));

    // ETag stability across pure heartbeat refresh, changes on state/count change.
    let tag1 = snapshot_etag(&public_full, true);
    fx.rpc(&bob, "ping", json!({}), t0 + 30.0).await;
    fx.rpc(&ada, "ping", json!({}), t0 + 31.0).await;
    let public_after_ping = fx.snap(t0 + 32.0, true).await;
    assert_eq!(snapshot_etag(&public_after_ping, true), tag1);

    fx.tool(
        &bob,
        "search_knowledge",
        json!({"scope": "lemmas", "query": "ring"}),
        t0 + 40.0,
    )
    .await;
    let public_working = fx.snap(t0 + 41.0, true).await;
    assert_eq!(prover_state(&public_working, "Bob"), Some("working"));
    assert_eq!(public_working["online"]["provers"]["working_count"], 2);
    assert_eq!(public_working["online"]["provers"]["connected_count"], 0);
    assert_ne!(snapshot_etag(&public_working, true), tag1);

    let admin_summary = fx
        .live
        .admin_live_summary(&admin, t0 + 41.0, Some(0.0), 300.0)
        .await
        .unwrap();
    assert_eq!(admin_summary["online"]["provers"], 2);

    // Leaderboard online flags use non-empty contribution rows: connected (Bob) and
    // working (Ada) members are online=true; an offline contributor is online=false.
    for (id, who) in [("n-ada", "Ada"), ("n-bob", "Bob"), ("n-eve", "EveOffline")] {
        fx.repo
            .contributions
            .lock()
            .unwrap()
            .nodes
            .push(ContributionNode {
                node_id: id.into(),
                version: 1,
                status: "VERIFIED".into(),
                difficulty: "hard".into(),
                contributor: Some(who.into()),
                model_id: "m".into(),
                harness: Some("cli".into()),
                statement: "True".into(),
                verified_body: Some("by trivial".into()),
                ..Default::default()
            });
    }
    let lb = fx.live.leaderboard(t0 + 41.0, 300.0).await.unwrap();
    let members = lb["members"].as_array().expect("non-empty leaderboard");
    assert!(members.len() >= 3, "expected contributor rows: {lb}");
    let online_of = |who: &str| {
        let rows: Vec<&Value> = members
            .iter()
            .filter(|r| r["member"].as_str() == Some(who))
            .collect();
        assert_eq!(rows.len(), 1, "expected one leaderboard row for {who}");
        rows[0]["online"].as_bool().expect("boolean online flag")
    };
    assert!(
        online_of("Ada"),
        "working Ada must be online in leaderboard"
    );
    assert!(
        online_of("Bob"),
        "connected Bob must be online in leaderboard"
    );
    assert!(!online_of("EveOffline"), "offline Eve must be online=false");
    assert!(
        lb.get("online").is_none(),
        "leaderboard has no online count"
    );
}
