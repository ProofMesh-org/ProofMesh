use super::*;
use pm_domain::{ContributionEvent, ContributionNode, ContributionSession};

fn node(
    id: &str,
    parent: Option<&str>,
    author: &str,
    status: &str,
    statement: &str,
) -> ContributionNode {
    ContributionNode {
        node_id: id.into(),
        parent_node_id: parent.map(str::to_owned),
        contributor: Some(author.into()),
        status: status.into(),
        difficulty: "hard".into(),
        statement: statement.into(),
        version: 2,
        model_id: "MODEL".into(),
        harness: Some("codex".into()),
        ..Default::default()
    }
}
fn report(inputs: &ContributionInputs) -> Report {
    aggregate(
        inputs,
        &BTreeSet::from(["A".to_owned()]),
        &TierConfig {
            tier_overrides: vec![("model".into(), "S".into())],
            ..Default::default()
        },
        Boards::Full,
    )
    .unwrap()
}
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
#[test]
fn wide_token_counts_survive_grouping_and_json_encoding() {
    let amount = (1u128 << 64) + 7;
    let raw = ContributionInputs {
        nodes: vec![node("n", None, "Ada", "VERIFIED", "P")],
        sessions: vec![ContributionSession {
            node_id: "n".into(),
            member_key: "Ada".into(),
            model_id: "unknown".into(),
            harness: "unknown".into(),
            reported_total_tokens: amount,
            reported_input_tokens: amount - 1,
            reported_output_tokens: 1,
            ..Default::default()
        }],
        events: vec![ContributionEvent {
            operator: "Ada".into(),
            kind: "claimed".into(),
            tokens_used: 2,
            ..Default::default()
        }],
        ..Default::default()
    };
    let r = report(&raw);
    assert_eq!(
        r.tokens["self_reported_total"].to_string(),
        (amount + 2).to_string()
    );
    assert_eq!(
        r.leaderboards["members"][0]["self_reported_input_tokens"].to_string(),
        (amount - 1).to_string()
    );
    assert_eq!(
        r.leaderboards["models"][1]["self_reported_tokens"],
        r.tokens["self_reported_total"]
    );
}
#[test]
fn zero_point_ties_use_member_order_and_empty_reports_have_numeric_outcomes() {
    let mut raw = ContributionInputs::default();
    let empty = report(&raw);
    assert_eq!(empty.outcomes["verified_leaves"], 0);
    assert_eq!(empty.leaderboards["members"], json!([]));
    for name in ["B", "A"] {
        raw.events.push(ContributionEvent {
            operator: name.into(),
            kind: "claimed".into(),
            tokens_used: 0,
            ..Default::default()
        });
    }
    let r = report(&raw);
    assert_eq!(r.leaderboards["members"][0]["member"], "A");
    assert_eq!(r.leaderboards["members"][0]["share_pct"], 0.);
    assert_eq!(r.leaderboards["members"][0]["models"], json!(["unknown"]));
    assert_eq!(round(2.675, 2), 2.67);
}

#[test]
fn abnormal_attribution_keys_fold_to_other_in_leaderboards() {
    let long_harness = format!("h{}", "a".repeat(200));
    let long_model = format!("m{}", "b".repeat(200));
    let mut solved = node("solved", None, "Ada", "VERIFIED", "P");
    solved.model_id = long_model.clone();
    solved.harness = Some(long_harness.clone());
    let sess = ContributionSession {
        task_id: "demo".into(),
        node_id: "solved".into(),
        member_key: "Bo".into(),
        node_version: 2,
        model_id: "bad\u{200B}model".into(),
        harness: "bad\u{0007}harness".into(),
        ..Default::default()
    };
    let raw = ContributionInputs {
        nodes: vec![solved],
        sessions: vec![sess],
        ..Default::default()
    };
    let rep = report(&raw);
    let harnesses = rep.leaderboards["harnesses"].as_array().unwrap();
    assert!(
        harnesses.iter().any(|h| h["harness"] == "other"),
        "{harnesses:?}"
    );
    for h in harnesses {
        let name = h["harness"].as_str().unwrap();
        assert!(
            name.len() <= MAX_PUBLIC_HARNESS_BYTES,
            "oversize harness key {name}"
        );
    }
    let models = rep.leaderboards["models"].as_array().unwrap();
    assert!(
        models.iter().any(|m| m["model_id"] == "other"),
        "{models:?}"
    );
    for m in models {
        let name = m["model_id"].as_str().unwrap();
        assert!(
            name.len() <= MAX_PUBLIC_MODEL_BYTES,
            "oversize model key {name}"
        );
    }
    let text = rep.leaderboards.to_string();
    assert!(!text.contains(&long_harness));
    assert!(!text.contains(&long_model));
}

#[test]
fn counted_sources_have_the_same_report_as_inline_proofs() {
    let delimiters = [
        '\r', '\n', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ];
    let text = delimiters
        .iter()
        .map(|c| format!("a{c}\u{1f}\u{2003}{c}"))
        .collect::<String>();
    assert_eq!(pm_domain::count_proof_lines(&text), delimiters.len());
    let mut leaf = node("leaf", Some("root"), "Ada", "VERIFIED", "leaf");
    leaf.verified_body = Some(text.clone());
    leaf.verified_helpers = "helper\n".into();
    let mut root = node("root", None, "Bo", "DECOMPOSED", "root");
    root.glue_proof = None;
    root.glue_helpers = text;
    let mut inputs = ContributionInputs {
        nodes: vec![root, leaf],
        ..Default::default()
    };
    let raw = report(&inputs);
    inputs.nodes[0].glue_helpers.clear();
    inputs.nodes[0].proof_lines = Some(10);
    inputs.nodes[1].verified_helpers.clear();
    inputs.nodes[1].verified_body = None;
    inputs.nodes[1].proof_lines = Some(11);
    let from_counts = report(&inputs);
    assert_eq!(from_counts.outcomes["verified_lines"], 21);
    assert_eq!(from_counts.outcomes, raw.outcomes);
    assert_eq!(from_counts.leaderboards, raw.leaderboards);
}

#[test]
fn session_rollup_matches_raw_sessions_across_boards_and_edge_cases() {
    use pm_domain::{SessionBucketRollup, SessionNodeRef, SessionRollup};
    use std::sync::Arc;

    let solved = node("solved", None, "Ada:slot", "VERIFIED", "P");
    let s1 = ContributionSession {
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
        reported_input_tokens: 30_000,
        reported_output_tokens: 20_000,
        reported_total_tokens: 50_000,
        outcome: "CHECKPOINT".into(),
    };
    let s2 = ContributionSession {
        node_version: 1,
        saved_checkpoint: false,
        outcome: "FAILED_FALSE".into(),
        model_id: "bad\u{200B}model".into(),
        harness: "unknown".into(),
        active_seconds: 60.5,
        verify_calls: 1,
        compile_ms: 500,
        reported_input_tokens: 100,
        reported_output_tokens: 200,
        reported_total_tokens: 300,
        ..s1.clone()
    };
    let raw = ContributionInputs {
        nodes: vec![solved.clone()],
        sessions: vec![s1.clone(), s1.clone(), s2.clone()],
        ..Default::default()
    };
    let rollup = SessionRollup {
        buckets: vec![
            SessionBucketRollup {
                member_key: "Bo".into(),
                model_id: "Model".into(),
                harness: "codex".into(),
                sessions: 2,
                active_seconds: 3600.,
                verify_calls: 4,
                compile_ms: 2468,
                reported_input_tokens: 60_000,
                reported_output_tokens: 40_000,
                reported_total_tokens: 100_000,
            },
            SessionBucketRollup {
                member_key: "Bo".into(),
                model_id: "bad\u{200B}model".into(),
                harness: "unknown".into(),
                sessions: 1,
                active_seconds: 60.5,
                verify_calls: 1,
                compile_ms: 500,
                reported_input_tokens: 100,
                reported_output_tokens: 200,
                reported_total_tokens: 300,
            },
        ],
        checkpoint_refs: vec![SessionNodeRef {
            member_key: "Bo".into(),
            task_id: "demo".into(),
            node_id: "solved".into(),
            node_version: 2,
        }],
        failed_false_refs: vec![SessionNodeRef {
            member_key: "Bo".into(),
            task_id: "demo".into(),
            node_id: "solved".into(),
            node_version: 1,
        }],
        token_overflow: false,
    };
    let compact = ContributionInputs {
        nodes: vec![solved],
        session_rollup: Some(Arc::new(rollup)),
        ..Default::default()
    };
    let online = BTreeSet::from(["Bo".to_owned()]);
    let tiers = TierConfig {
        tier_overrides: vec![("model".into(), "S".into())],
        ..Default::default()
    };
    for boards in [Boards::Full, Boards::Public, Boards::Omit] {
        let a = aggregate(&raw, &online, &tiers, boards).unwrap();
        let b = aggregate(&compact, &online, &tiers, boards).unwrap();
        assert_eq!(a.outcomes, b.outcomes);
        assert_eq!(a.tokens, b.tokens);
        assert_eq!(a.leaderboards, b.leaderboards);
    }
}
