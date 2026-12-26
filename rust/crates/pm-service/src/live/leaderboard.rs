//! Shared HTTP `GET /api/leaderboard` and MCP `get_leaderboard` projection (`C-018`).

use super::contribution::{aggregate, Boards};
use super::presence::online_member_keys_for_presence;
use super::redact::redact;
use super::tier_resolver::ModelTierResolver;
use super::tiers::TierConfig;
use super::LiveService;
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::DomainError;
use serde_json::{json, Value};
use std::sync::Arc;

/// Shared leaderboard configuration, hot-reloaded tier resolver, redaction
/// secrets, and live presence tracker so HTTP `GET /api/leaderboard` and MCP
/// `get_leaderboard` produce identical, redacted projections without coupling
/// MCP to `SystemRepository`.
#[derive(Clone)]
pub struct LeaderboardContext {
    tier_resolver: Arc<ModelTierResolver>,
    secrets: Arc<[String]>,
    presence: Arc<crate::presence::PresenceTracker>,
    online_window_seconds: f64,
}

impl Default for LeaderboardContext {
    fn default() -> Self {
        Self {
            tier_resolver: Arc::new(ModelTierResolver::new(TierConfig::default())),
            secrets: Arc::from([]),
            presence: Arc::new(crate::presence::PresenceTracker::default()),
            online_window_seconds: 300.0,
        }
    }
}

impl std::fmt::Debug for LeaderboardContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tier_overrides_len = self.tier_resolver.snapshot().config.tier_overrides.len();
        f.debug_struct("LeaderboardContext")
            .field("tier_overrides_len", &tier_overrides_len)
            .field("secrets_len", &self.secrets.len())
            .field("online_window_seconds", &self.online_window_seconds)
            .finish()
    }
}

impl<R, S> LiveService<R, S> {
    pub fn leaderboard_context(&self, online_window_seconds: f64) -> LeaderboardContext {
        LeaderboardContext {
            tier_resolver: self.tier_resolver.clone(),
            secrets: self.secrets.clone(),
            presence: self.presence.clone(),
            online_window_seconds,
        }
    }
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
        leaderboard_with_context(
            &self.repo,
            &self.leaderboard_context(online_window_seconds),
            now,
        )
        .await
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
        .leaderboard_projection_compact(now, ctx.online_window_seconds)
        .await
        .map_err(DataError::into_domain)?;
    let presence = Arc::clone(&ctx.presence);
    let tier_snapshot = ctx.tier_resolver.snapshot();
    let secrets = Arc::clone(&ctx.secrets);
    tokio::task::spawn_blocking(move || {
        let online_keys = online_member_keys_for_presence(&presence, &raw, now);
        let report = aggregate(
            &raw.contributions,
            &online_keys,
            &tier_snapshot.config.tier_overrides,
            Boards::Full,
        )?;
        let leaderboards = report.leaderboards;
        let members = leaderboards
            .get("members")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mut value = json!({
            "tasks_total": raw.tasks_total(),
            "tasks_merged": raw.totals.tasks_merged,
            "members": members,
            "models": leaderboards.get("models").cloned().unwrap_or_else(|| json!([])),
            "harnesses": leaderboards.get("harnesses").cloned().unwrap_or_else(|| json!([])),
            "scoring_formula": leaderboards.get("scoring_formula").cloned().unwrap_or(Value::Null),
            "leaderboard_markdown": leaderboard_markdown(&members),
        });
        redact(&mut value, &secrets);
        Ok(value)
    })
    .await
    .map_err(|_| DomainError::Internal("leaderboard projection interrupted".into()))?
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StaticTokenConfig;
    use pm_domain::{
        BroadcastOverviewRaw, ClusterLiveRaw, ContributionNode, DispatchReadBatch, DispatchTaskRow,
        MaintenanceState, NoticeFeedQuery, RuntimeEndpoints, RuntimeInfo, SchedulePolicyRecord,
        SiteNoticeRecord,
    };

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
        async fn dispatch_read_batch(
            &self,
            _task_ids: &[String],
            _now: f64,
            _include_failures: bool,
            _include_holes: bool,
        ) -> Result<DispatchReadBatch, DataError> {
            Ok(DispatchReadBatch::default())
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
