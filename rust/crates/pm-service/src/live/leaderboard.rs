//! Shared HTTP `GET /api/leaderboard` and MCP `get_leaderboard` projection (`C-018`).

use super::contribution::{aggregate, Boards};
use super::presence::online_member_keys_for_presence;
use super::tiers::TierConfig;
use super::{redact, LiveService};
use pm_data::{ClusterRepository, DataError};
use pm_domain::DomainError;
use serde_json::{json, Value};
use std::sync::Arc;

/// Shared leaderboard configuration, redaction secrets, and live presence tracker
/// so HTTP `GET /api/leaderboard` and MCP `get_leaderboard` produce identical,
/// redacted projections without coupling MCP to `SystemRepository`.
#[derive(Clone)]
pub struct LeaderboardContext {
    tiers: Arc<TierConfig>,
    secrets: Arc<[String]>,
    presence: Arc<crate::presence::PresenceTracker>,
    online_window_seconds: f64,
}

impl Default for LeaderboardContext {
    fn default() -> Self {
        Self {
            tiers: Arc::new(TierConfig::default()),
            secrets: Arc::from([]),
            presence: Arc::new(crate::presence::PresenceTracker::default()),
            online_window_seconds: 300.0,
        }
    }
}

impl std::fmt::Debug for LeaderboardContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaderboardContext")
            .field("tier_overrides_len", &self.tiers.tier_overrides.len())
            .field("secrets_len", &self.secrets.len())
            .field("online_window_seconds", &self.online_window_seconds)
            .finish()
    }
}

impl<R, S> LiveService<R, S> {
    pub fn leaderboard_context(&self, online_window_seconds: f64) -> LeaderboardContext {
        LeaderboardContext {
            tiers: self.tiers.clone(),
            secrets: self.secrets.clone(),
            presence: self.presence.clone(),
            online_window_seconds,
        }
    }
}

/// Shared redacted leaderboard projection for HTTP `GET /api/leaderboard` and
/// MCP `get_leaderboard`.
pub(crate) async fn leaderboard_with_context<R: ClusterRepository>(
    repo: &R,
    ctx: &LeaderboardContext,
    now: f64,
) -> Result<Value, DomainError> {
    let raw = repo
        .leaderboard_projection(now, ctx.online_window_seconds)
        .await
        .map_err(DataError::into_domain)?;
    let online_keys = online_member_keys_for_presence(&ctx.presence, &raw, now);
    let report = aggregate(
        &raw.contributions,
        &online_keys,
        &ctx.tiers.tier_overrides,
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
    redact(&mut value, &ctx.secrets);
    Ok(value)
}

/// Retired `service.member_markdown` + `get_leaderboard` assembly, verbatim:
/// the board header plus one indented line per member, or the empty-board line.
fn leaderboard_markdown(members: &Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StaticTokenConfig;
    use pm_domain::{
        BroadcastOverviewRaw, ClusterLiveRaw, ContributionNode, DispatchNodeRow, DispatchTaskRow,
        MaintenanceState, NoticeFeedQuery, RuntimeEndpoints, RuntimeInfo, SchedulePolicyRecord,
        SiteNoticeRecord, SkeletonHoleReceipt,
    };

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

    struct SecretLeaderboardRepo {
        secret: String,
    }

    #[async_trait::async_trait]
    impl ClusterRepository for SecretLeaderboardRepo {
        async fn health_check(&self) -> Result<(), DataError> {
            Ok(())
        }
        async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
            Ok(MaintenanceState::default())
        }
        async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
            Ok(SchedulePolicyRecord::default())
        }
        async fn notice_feed(
            &self,
            _now: f64,
            _query: &NoticeFeedQuery,
        ) -> Result<Vec<SiteNoticeRecord>, DataError> {
            Ok(Vec::new())
        }
        async fn cluster_live_snapshot(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            let mut raw = ClusterLiveRaw::default();
            raw.contributions.nodes.push(ContributionNode {
                node_id: "leaf-1".into(),
                contributor: Some("Ada".into()),
                model_id: format!("model-{}", self.secret),
                harness: Some(format!("harness-pmt_{}", "a".repeat(43))),
                difficulty: "hard".into(),
                status: "VERIFIED".into(),
                ..Default::default()
            });
            Ok(raw)
        }
        async fn live_projection_with_details(
            &self,
            now: f64,
            online_window_seconds: f64,
            _private: bool,
            _task_details: bool,
        ) -> Result<ClusterLiveRaw, DataError> {
            self.cluster_live_snapshot(now, online_window_seconds).await
        }
        async fn dispatch_tasks(&self, _backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
            Ok(Vec::new())
        }
        async fn dispatch_nodes(
            &self,
            _task_id: &str,
            _now: f64,
        ) -> Result<Vec<DispatchNodeRow>, DataError> {
            Ok(Vec::new())
        }
        async fn negative_cache_families(
            &self,
            _task_id: &str,
        ) -> Result<Vec<(String, String)>, DataError> {
            Ok(Vec::new())
        }
        async fn skeleton_holes(
            &self,
            _task_id: &str,
        ) -> Result<Vec<SkeletonHoleReceipt>, DataError> {
            Ok(Vec::new())
        }
        async fn broadcasts_overview(&self, _now: f64) -> Result<BroadcastOverviewRaw, DataError> {
            Ok(BroadcastOverviewRaw {
                schedule: SchedulePolicyRecord::default(),
                notices: Vec::new(),
                leases: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn leaderboard_context_redacts_secrets_and_matches_live_service() {
        let secret = "static-secret-xyz-0123456789";
        let repo = SecretLeaderboardRepo {
            secret: secret.into(),
        };
        let tracker = Arc::new(crate::presence::PresenceTracker::default());
        tracker.record(
            "Ada",
            &crate::presence::PresenceActivity {
                action: "ping",
                is_prover: true,
                ..Default::default()
            },
            1000.0,
        );
        let info = RuntimeInfo {
            service: pm_domain::SERVICE_NAME.to_string(),
            version: pm_domain::HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let cfg = StaticTokenConfig {
            host_token: Some(secret.into()),
            ..Default::default()
        };
        let svc = LiveService::new(
            SecretLeaderboardRepo {
                secret: secret.into(),
            },
            pm_data::MockSystemRepository::new(info),
            &cfg,
            TierConfig::default(),
        )
        .with_presence_tracker(tracker);

        let via_http = svc.leaderboard(1005.0, 300.0).await.unwrap();
        let via_ctx = leaderboard_with_context(&repo, &svc.leaderboard_context(300.0), 1005.0)
            .await
            .unwrap();
        assert_eq!(via_http, via_ctx);
        let rendered = via_ctx.to_string();
        assert!(!rendered.contains(secret));
        assert!(!rendered.contains("pmt_"));
        assert!(rendered.contains("[redacted]"));
        assert_eq!(via_ctx["members"][0]["online"], json!(true));
    }
}
