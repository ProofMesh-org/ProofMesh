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
