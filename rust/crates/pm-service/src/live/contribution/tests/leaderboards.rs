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
