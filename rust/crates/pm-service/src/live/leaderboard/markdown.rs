use serde_json::Value;

/// Retired `service.member_markdown` + `get_leaderboard` assembly, verbatim:
/// the board header plus one indented line per member, or the empty-board line.
pub(in crate::live) fn leaderboard_markdown(members: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(rows) = members.as_array() {
        for row in rows {
            let Some(name) = row.get("member").and_then(Value::as_str) else {
                continue;
            };
            let float_of = |key: &str| row.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            // Token totals can exceed u64. Preserve the exact integer from the
            // aggregate instead of silently rendering it as zero.
            let int_of = |key: &str| {
                row.get(key)
                    .filter(|v| v.is_number())
                    .map_or_else(|| "0".into(), Value::to_string)
            };
            lines.push(format!(
                "    {} | {:.2} pts ({:.1}%) | {} leaves, {} decompositions, {} handoffs, {} replan triggers | {} exploration events ({} exploration tokens) | {:.2} active min [SERVER-MEASURED] | {} tokens [SELF-REPORTED]",
                collapse_whitespace(&pm_domain::clean_peer_text(name)),
                float_of("total_score"),
                float_of("share_pct"),
                int_of("verified_leaves"),
                int_of("accepted_decompositions"),
                int_of("assisted_handoffs"),
                int_of("useful_replan_triggers"),
                int_of("research_events"),
                int_of("research_self_reported_tokens"),
                float_of("active_minutes"),
                int_of("self_reported_tokens"),
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No contributions yet.".to_string());
    }
    let mut board = vec!["### ProofMesh leaderboard".to_string(), String::new()];
    board.extend(lines);
    board.join("\n")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
