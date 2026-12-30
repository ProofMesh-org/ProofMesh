//! Shared HTTP `GET /api/leaderboard` and MCP `get_leaderboard` projection (`C-018`).

mod markdown;
mod projection;

pub(super) use markdown::leaderboard_markdown;
pub(crate) use projection::leaderboard_with_context;

use super::contribution::{aggregate, Boards};
use super::tier_resolver::ModelTierResolver;
use super::tiers::TierConfig;
use super::LiveService;
use pm_domain::{ContributionInputs, ContributionNode, DomainError, SessionRollup};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};

/// Shared leaderboard configuration, hot-reloaded tier resolver, redaction
/// secrets, and live presence tracker so HTTP `GET /api/leaderboard` and MCP
/// `get_leaderboard` produce identical, redacted projections without coupling
/// MCP to `SystemRepository`.
#[derive(Clone)]
pub struct LeaderboardContext {
    scores: Arc<ScoreCache>,
    tier_resolver: Arc<ModelTierResolver>,
    secrets: Arc<[String]>,
    presence: Arc<crate::presence::PresenceTracker>,
    online_window_seconds: f64,
}

impl Default for LeaderboardContext {
    fn default() -> Self {
        Self {
            scores: Default::default(),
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
            scores: Arc::clone(&self.scores),
            tier_resolver: self.tier_resolver.clone(),
            secrets: self.secrets.clone(),
            presence: self.presence.clone(),
            online_window_seconds,
        }
    }
}

impl LeaderboardContext {
    pub(crate) fn redact_value(&self, value: &mut Value) {
        super::redact::redact(value, &self.secrets);
    }
}

// HTTP misses (including unrelated database writes) and MCP reads can still
// share the expensive proof-tree fold. The repository retains the same rollup
// Arc only while session inputs are unchanged. Never retain an old history.
#[derive(Default)]
pub(super) struct ScoreCache(Mutex<Option<Arc<Scores>>>);

struct Scores {
    sessions: Weak<SessionRollup>,
    tiers: Arc<super::TierSnapshot>,
    nodes: Vec<ContributionNode>,
    boards: Value,
}

impl ScoreCache {
    fn boards(
        &self,
        input: ContributionInputs,
        tiers: Arc<super::TierSnapshot>,
    ) -> Result<Value, DomainError> {
        let compute = || {
            aggregate(&input, &Default::default(), &tiers.config, Boards::Full)
                .map(|report| report.leaderboards)
        };
        let Some(sessions) = input.session_rollup.as_ref() else {
            return compute();
        };
        // One compact projection only. Skip raw proofs, events and oversized
        // corpora. Compare every scoring field, including statement and line
        // count, so even same-version attribution and template edits invalidate.
        if !input.events.is_empty()
            || !input.sessions.is_empty()
            || input.nodes.len() > 32_768
            || input.nodes.iter().any(|n| {
                n.verified_body.is_some()
                    || n.glue_proof.is_some()
                    || !n.verified_helpers.is_empty()
                    || !n.glue_helpers.is_empty()
            })
            || input.nodes.iter().map(|n| n.statement.len()).sum::<usize>() > 8 * 1024 * 1024
        {
            return compute();
        }
        let sessions = Arc::downgrade(sessions);
        // Different presence revisions and MCP can miss together. Serialize
        // the compact fold with its lookup and publication on the blocking pool.
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = slot.as_ref().filter(|entry| {
            Weak::ptr_eq(&entry.sessions, &sessions)
                && Arc::ptr_eq(&entry.tiers, &tiers)
                && entry.nodes == input.nodes
        }) {
            let hit = Arc::clone(hit);
            drop(slot);
            return Ok(hit.boards.clone());
        }
        let boards = compute()?;
        let next = Arc::new(Scores {
            sessions,
            tiers,
            nodes: input.nodes,
            boards: boards.clone(),
        });
        let old = slot.replace(next);
        drop(slot);
        drop(old);
        Ok(boards)
    }
}

/// Private identity of one reusable HTTP board. The online set can change
/// without a database write (tracker updates, expiring leases and time windows).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct LeaderboardRevision {
    database: String,
    tiers: String,
    online: Arc<BTreeSet<String>>,
    window_bits: u64,
}

#[cfg(test)]
mod tests;
