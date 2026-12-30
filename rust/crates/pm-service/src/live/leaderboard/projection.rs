use super::{leaderboard_markdown, LeaderboardContext, LeaderboardRevision};
use crate::live::presence::online_member_keys_for_presence;
use crate::live::redact::redact;
use crate::live::{LiveService, TierSnapshot};
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::DomainError;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

struct ValidatedInputs {
    online: Arc<BTreeSet<String>>,
    tiers: Arc<TierSnapshot>,
}

impl<R: ClusterRepository, S: SystemRepository> LiveService<R, S> {
    /// Bind the lazy HTTP projection to the exact presence and tier snapshots
    /// used for lookup. The tracker may expire or reconnect while a miss waits.
    pub async fn prepare_leaderboard(
        &self,
        now: f64,
        online_window_seconds: f64,
        validate: bool,
    ) -> Result<
        (
            Option<LeaderboardRevision>,
            impl std::future::Future<Output = Result<Value, DomainError>> + '_,
        ),
        DomainError,
    > {
        let revision = if validate {
            self.repo
                .leaderboard_revision(now, online_window_seconds)
                .await
                .map_err(DataError::into_domain)?
        } else {
            None
        };
        let (key, inputs) = revision
            .map(|(database, raw)| {
                let online = Arc::new(online_member_keys_for_presence(&self.presence, &raw, now));
                let tiers = self.tier_resolver.snapshot();
                let key = LeaderboardRevision {
                    database,
                    tiers: tiers.digest.clone(),
                    online: Arc::clone(&online),
                    window_bits: online_window_seconds.to_bits(),
                };
                (key, ValidatedInputs { online, tiers })
            })
            .unzip();
        let ctx = self.leaderboard_context(online_window_seconds);
        Ok((key, async move {
            project_leaderboard(&self.repo, &ctx, now, inputs).await
        }))
    }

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
    project_leaderboard(repo, ctx, now, None).await
}

async fn project_leaderboard<R: ClusterRepository>(
    repo: &R,
    ctx: &LeaderboardContext,
    now: f64,
    inputs: Option<ValidatedInputs>,
) -> Result<Value, DomainError> {
    let raw = repo
        .leaderboard_projection_compact(now, ctx.online_window_seconds)
        .await
        .map_err(DataError::into_domain)?;
    let scores = Arc::clone(&ctx.scores);
    let presence = Arc::clone(&ctx.presence);
    let tier_resolver = Arc::clone(&ctx.tier_resolver);
    let secrets = Arc::clone(&ctx.secrets);
    tokio::task::spawn_blocking(move || {
        let ValidatedInputs { online, tiers } = inputs.unwrap_or_else(|| ValidatedInputs {
            online: Arc::new(online_member_keys_for_presence(&presence, &raw, now)),
            tiers: tier_resolver.snapshot(),
        });
        let tasks_total = raw.tasks_total();
        let mut value = scores.boards(raw.contributions, tiers)?;
        // Membership is time-dependent, independent of points and ranking.
        if let Some(rows) = value["members"].as_array_mut() {
            for row in rows {
                row["online"] = json!(row["member"].as_str().is_some_and(|m| online.contains(m)));
            }
        }
        value["tasks_total"] = json!(tasks_total);
        value["tasks_merged"] = json!(raw.totals.tasks_merged);
        value["leaderboard_markdown"] = json!(leaderboard_markdown(&value["members"]));
        redact(&mut value, &secrets);
        Ok(value)
    })
    .await
    .map_err(|_| DomainError::Internal("leaderboard projection interrupted".into()))?
}
