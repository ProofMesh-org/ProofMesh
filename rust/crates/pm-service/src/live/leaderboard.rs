use super::contribution::{aggregate, Boards};
use super::presence;
use super::redact::redact;
use super::LiveService;
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::DomainError;
use serde_json::{json, Value};

/// Planner MCP shares the exact leaderboard projection without constructing
/// the HTTP-facing LiveService, whose system adapter is unrelated to MCP.
pub(crate) async fn leaderboard_for_repo<R: ClusterRepository>(
    repo: &R,
    now: f64,
    tiers: &super::TierConfig,
) -> Result<Value, DomainError> {
    let raw = repo
        .leaderboard_projection(now, 90.0)
        .await
        .map_err(DataError::into_domain)?;
    let report = aggregate(
        &raw.contributions,
        &presence::legacy_online_members(&raw),
        &tiers.tier_overrides,
        Boards::Full,
    )?;
    let boards = report.leaderboards;
    let members = boards.get("members").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({
        "tasks_total": raw.tasks.len(),
        "tasks_merged": raw.totals.tasks_merged,
        "members": members,
        "models": boards.get("models").cloned().unwrap_or_else(|| json!([])),
        "harnesses": boards.get("harnesses").cloned().unwrap_or_else(|| json!([])),
        "scoring_formula": boards.get("scoring_formula").cloned().unwrap_or(Value::Null),
        "leaderboard_markdown": leaderboard_markdown(&members),
    }))
}

impl<R: ClusterRepository, S: SystemRepository> LiveService<R, S> {
    /// Cross-task leaderboard for `GET /api/leaderboard` (#416 E).
    ///
    /// The retired readable surface of `service.get_leaderboard`: task counts,
    /// the live member/model/harness breakdowns and the acknowledgment Markdown,
    /// built from the same contribution projection the dashboard uses. The
    /// route layer gates authentication; the payload itself is role-independent.
    pub async fn leaderboard(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        let raw = self
            .repo
            .leaderboard_projection(now, online_window_seconds)
            .await
            .map_err(DataError::into_domain)?;
        let tier_snapshot = self.tier_snapshot();
        let report = aggregate(
            &raw.contributions,
            &self.online_member_keys(&raw, now, online_window_seconds),
            &tier_snapshot.config.tier_overrides,
            Boards::Full,
        )?;
        let leaderboards = report.leaderboards;
        let members = leaderboards
            .get("members")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mut value = json!({
            "tasks_total": raw.tasks.len(),
            "tasks_merged": raw.totals.tasks_merged,
            "members": members,
            "models": leaderboards.get("models").cloned().unwrap_or_else(|| json!([])),
            "harnesses": leaderboards.get("harnesses").cloned().unwrap_or_else(|| json!([])),
            "scoring_formula": leaderboards.get("scoring_formula").cloned().unwrap_or(Value::Null),
            "leaderboard_markdown": leaderboard_markdown(&members),
        });
        redact(&mut value, &self.secrets);
        Ok(value)
    }
}

/// Retired `service.member_markdown` + `get_leaderboard` assembly, verbatim:
/// the board header plus one indented line per member, or the empty-board line.
pub(super) fn leaderboard_markdown(members: &Value) -> String {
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
