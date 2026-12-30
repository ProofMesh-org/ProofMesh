fn member_row(member: &str, total: f64, share: f64) -> Value {
    json!({
        "member": member,
        "total_score": total,
        "share_pct": share,
        "verified_leaves": 3,
        "accepted_decompositions": 1,
        "assisted_handoffs": 2,
        "useful_replan_triggers": 0,
        "research_events": 4,
        "research_self_reported_tokens": 1000,
        "active_minutes": 12.5,
        "self_reported_tokens": 20000,
    })
}

#[test]
fn board_renders_the_retired_member_line() {
    let members = json!([member_row("Ada", 14.0, 87.5)]);
    let board = leaderboard_markdown(&members);
    assert!(board.starts_with("### ProofMesh leaderboard\n\n"));
    assert!(board.contains(
        "    Ada | 14.00 pts (87.5%) | 3 leaves, 1 decompositions, 2 handoffs, 0 replan triggers | 4 exploration events (1000 exploration tokens) | 12.50 active min [SERVER-MEASURED] | 20000 tokens [SELF-REPORTED]"
    ));
}

#[test]
fn markdown_matches_wide_json_counts() {
    let amount = (1u128 << 64) + 7;
    let mut member = member_row("Ada", 14., 100.);
    member["self_reported_tokens"] = json!(amount);
    member["research_self_reported_tokens"] = json!(amount - 1);
    let board = leaderboard_markdown(&json!([member]));
    assert!(board.contains(&format!("{amount} tokens [SELF-REPORTED]")));
    assert!(board.contains(&format!("{} exploration tokens", amount - 1)));
}

#[test]
fn empty_board_says_so() {
    assert_eq!(
        leaderboard_markdown(&json!([])),
        "### ProofMesh leaderboard\n\nNo contributions yet."
    );
    assert!(leaderboard_markdown(&Value::Null).contains("No contributions yet."));
}

#[test]
fn member_names_get_the_legacy_whitespace_treatment() {
    let members = json!([member_row("  Ada   Lovelace ", 1.0, 1.0)]);
    assert!(leaderboard_markdown(&members).contains("    Ada Lovelace |"));
}

#[test]
fn points_leaderboard_schema_rejects_sensitive_fields_and_rebuilds_markdown() {
    let input = serde_json::json!({
        "tasks_total": 1, "tasks_merged": 0,
        "members": [{
            "member": " Ada ", "total_score": 1.0, "impact_score": 1.0,
            "effort_score": 0.0, "solve_score": 1.0, "compute_score": 0.0,
            "verified_leaves": 1, "accepted_decompositions": 0, "share_pct": 100.0,
            "online": false, "models": [], "harnesses": [], "verified_lines": 0,
            "verify_calls": 0, "compile_seconds": 0.0,
            "self_reported_input_tokens": 0, "self_reported_output_tokens": 0,
            "assisted_handoffs": 0, "useful_replan_triggers": 0, "sessions": 0,
            "active_minutes": 0.0, "active_seconds": 0.0, "research_events": 0,
            "research_self_reported_tokens": 0, "self_reported_tokens": 0
        }],
        "models": [], "harnesses": [], "scoring_formula": "public",
        "leaderboard_markdown": "leaked", "scoring_source": "proofmesh-points",
        "reward_highlights": [{"badge": "A", "title": "B", "summary": "C"}]
    });
    let sanitized = crate::points::sanitize_leaderboard(input).expect("public schema");
    assert!(sanitized["leaderboard_markdown"].as_str().unwrap().contains("Ada"));
    assert!(!sanitized["leaderboard_markdown"].as_str().unwrap().contains("leaked"));
    let mut sensitive = sanitized;
    sensitive["secret"] = serde_json::json!("must reject");
    assert!(crate::points::sanitize_leaderboard(sensitive).is_none());
}
