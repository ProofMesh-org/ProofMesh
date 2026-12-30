#[test]
fn public_aggregates_keep_totals_without_a_named_leaderboard() {
    let raw = ContributionInputs {
        nodes: vec![node("n", None, "PrivateHandle", "VERIFIED", "example")],
        ..Default::default()
    };
    let online = BTreeSet::from(["PrivateHandle".to_owned()]);
    let view = |boards| aggregate(&raw, &online, &TierConfig::default(), boards).unwrap();
    let full = view(Boards::Full);
    let public = view(Boards::Public);
    assert_eq!(full.leaderboards["members"][0]["member"], "PrivateHandle");
    assert_eq!(public.leaderboards["members"], json!([]));
    assert!(!public.leaderboards.to_string().contains("PrivateHandle"));
    for key in ["models", "harnesses", "scoring_formula"] {
        assert_eq!(public.leaderboards[key], full.leaderboards[key]);
    }
    assert_eq!(public.tokens, full.tokens);
    assert_eq!(public.outcomes, full.outcomes);
    assert!(view(Boards::Omit).leaderboards.is_null());
}

#[test]
fn ancestor_shares_ignore_repeated_templates_and_pruned_branches() {
    let mut raw = ContributionInputs {
        nodes: vec![
            node("root", None, "R", "DECOMPOSED", "root"),
            node("parent", Some("root"), "A:slot", "DECOMPOSED", "middle"),
            node(
                "leaf",
                Some("parent"),
                " A:second",
                "VERIFIED",
                "p 2 -- line",
            ),
            node(
                "copy",
                Some("parent"),
                "",
                "OPEN",
                "p /- nested /- block -/ -/ ٣",
            ),
            node("pruned", Some("parent"), "Q", "PRUNED", "different"),
        ],
        ..Default::default()
    };
    let members = report(&raw).leaderboards["members"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["member"], "A");
    assert_eq!(members[0]["impact_score"], 14.);
    assert_eq!(members[0]["online"], true);
    assert_eq!(members[1]["impact_score"], 1.4);
    raw.nodes[3].statement = "q 2".into();
    assert_eq!(
        report(&raw).leaderboards["members"][0]["impact_score"],
        14.7
    );
}
#[test]
fn sessions_and_research_count_once_in_each_projection() {
    let mut solved = node("solved", None, "Ada:slot", "VERIFIED", "P");
    solved.verified_body = Some("line\n \nsecond\rthird".into());
    solved.verified_helpers = "one\u{2028}two".into();
    solved.glue_proof = Some("ignored".into());
    let s = ContributionSession {
        task_id: "demo".into(),
        node_id: "solved".into(),
        member_key: "Bo".into(),
        node_version: 2,
        saved_checkpoint: true,
        model_id: "Model".into(),
        harness: "codex".into(),
        active_seconds: 1800.,
        verify_calls: 2,
        compile_ms: 1234,
        reported_input_tokens: 30000,
        reported_output_tokens: 20000,
        reported_total_tokens: 50000,
        ..Default::default()
    };
    let old = ContributionSession {
        node_version: 1,
        outcome: "FAILED_FALSE".into(),
        ..s.clone()
    };
    let event = ContributionEvent {
        operator: "Bo:research".into(),
        kind: "candidate".into(),
        tokens_used: 300000,
        ..Default::default()
    };
    let ignored = ContributionEvent {
        kind: "published".into(),
        ..event.clone()
    };
    let raw = ContributionInputs {
        nodes: vec![solved],
        sessions: vec![s.clone(), s, old.clone(), old],
        events: vec![event, ignored],
        ..Default::default()
    };
    let r = report(&raw);
    assert_eq!(
        r.outcomes,
        json!({"accepted_decompositions":0,"verified_leaves":1,"verified_lines":5,"assisted_handoffs":1,"useful_replan_triggers":1})
    );
    let person = &r.leaderboards["members"][1];
    assert_eq!(person["member"], "Bo");
    assert_eq!(person["effort_score"], 0.);
    assert_eq!(person["share_pct"], 0.);
    assert_eq!(person["models"], json!(["Model"]));
    assert_eq!(person["harnesses"], json!(["codex"]));
    assert_eq!(person["research_events"], 1);
    assert_eq!(person["verify_calls"], 8);
    assert_eq!(person["compile_seconds"], 4.94);
    assert_eq!(person["self_reported_tokens"], 500000);
    assert_eq!(person["self_reported_input_tokens"], 120000);
    assert_eq!(person["self_reported_output_tokens"], 80000);
    let models = &r.leaderboards["models"];
    assert_eq!(models[0]["model_id"], "model");
    assert_eq!(models[0]["model_tier"], "S");
    assert_eq!(models[0]["sessions"], 4);
    assert_eq!(models[0]["active_minutes"], 120.);
    assert_eq!(models[1]["model_id"], "unknown");
    let other = &r.leaderboards["harnesses"][1];
    assert_eq!(other["harness"], "other");
    assert_eq!(other["research_self_reported_tokens"], 300000);
}
#[test]
fn exploration_events_credit_member_model_and_harness() {
    let raw = ContributionInputs {
        events: vec![
            ContributionEvent {
                operator: "Ada:slot".into(),
                kind: "candidate".into(),
                model_id: Some("Model".into()),
                harness: Some("codex".into()),
                tokens_used: 13,
            },
            ContributionEvent {
                operator: "Bo".into(),
                kind: "claimed".into(),
                tokens_used: 7,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let r = report(&raw);
    let boards = &r.leaderboards;
    for (index, member, model, harness, tokens) in [
        (0, "Ada", "Model", "codex", 13),
        (1, "Bo", "unknown", "unknown", 7),
    ] {
        let person = &boards["members"][index];
        assert_eq!(person["member"], member);
        assert_eq!(person["models"], json!([model]));
        assert_eq!(person["harnesses"], json!([harness]));
        let model_row = &boards["models"][index];
        assert_eq!(model_row["model_id"], model.to_lowercase());
        let harness_row = &boards["harnesses"][index];
        assert_eq!(
            harness_row["harness"],
            if index == 0 { "codex" } else { "other" }
        );
        for row in [person, model_row, harness_row] {
            assert_eq!(row["research_events"], 1);
            assert_eq!(row["research_self_reported_tokens"], tokens);
            assert_eq!(row["self_reported_tokens"], tokens);
        }
    }
    assert_eq!(r.tokens["self_reported_exploration"], 20);
    assert_eq!(r.tokens["self_reported_total"], 20);
}
