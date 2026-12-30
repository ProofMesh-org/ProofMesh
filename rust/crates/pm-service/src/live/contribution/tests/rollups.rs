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
