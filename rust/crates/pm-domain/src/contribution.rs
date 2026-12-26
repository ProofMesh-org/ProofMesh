//! Source rows used to calculate live contribution scores at a single database snapshot.
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The leaderboard, settlement and administrator preview must agree on identity.
pub fn canonical_member(agent: &str) -> &str {
    agent.split(':').next().unwrap_or(agent).trim()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributorCorrection {
    pub contributor: String,
    pub reason: String,
    /// Omitted means unconditional. Explicit null compares against a NULL contributor.
    #[serde(default, deserialize_with = "expected_contributor")]
    pub expected_contributor: Option<Option<String>>,
}

fn expected_contributor<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Serialize)]
pub struct NodeAttribution {
    pub node_id: String,
    pub task_id: String,
    pub status: String,
    pub difficulty: String,
    pub contributor: Option<String>,
    pub canonical_member: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ContributorChange {
    pub id: i64,
    pub actor: String,
    pub old_contributor: Option<String>,
    pub new_contributor: String,
    pub reason: String,
    pub at: f64,
}

#[derive(Debug, Serialize)]
pub struct AdminNodeDetail {
    #[serde(flatten)]
    pub node: NodeAttribution,
    pub history: Vec<ContributorChange>,
}

#[derive(Debug, Serialize)]
pub struct ContributorCorrectionResult {
    #[serde(flatten)]
    pub node: NodeAttribution,
    pub changed: bool,
    pub old_contributor: Option<String>,
    pub new_contributor: String,
    pub audit_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContributionInputs {
    pub nodes: Vec<ContributionNode>,
    pub sessions: Vec<ContributionSession>,
    pub events: Vec<ContributionEvent>,
    /// Pre-aggregated session rollup populated by compact PostgreSQL live and
    /// leaderboard projections (where FK `contribution_sessions.node_id -> nodes.node_id`
    /// holds in the same `REPEATABLE READ` snapshot). When present,
    /// `pm-service` folds this compact rollup instead of scanning raw `sessions`.
    #[serde(skip)]
    pub session_rollup: Option<Arc<SessionRollup>>,
}

/// Pre-aggregated statistics for one `(member_key, model_id, harness)` triple
/// across all `contribution_sessions` in a read snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionBucketRollup {
    pub member_key: String,
    pub model_id: String,
    pub harness: String,
    pub sessions: usize,
    pub active_seconds: f64,
    pub verify_calls: i64,
    pub compile_ms: i128,
    pub reported_input_tokens: u128,
    pub reported_output_tokens: u128,
    pub reported_total_tokens: u128,
}

/// Distinct `(member_key, task_id, node_id, node_version)` reference used to
/// compute assisted handoffs and useful replan triggers against snapshot `nodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionNodeRef {
    pub member_key: String,
    pub task_id: String,
    pub node_id: String,
    pub node_version: i32,
}

/// Compact shared projection of `contribution_sessions` derived inside
/// `pm-data`'s `LiveCache` so live dashboard, leaderboard, and admin overview
/// reads share one cached rollup without cloning 100k+ raw session rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionRollup {
    pub buckets: Vec<SessionBucketRollup>,
    pub checkpoint_refs: Vec<SessionNodeRef>,
    pub failed_false_refs: Vec<SessionNodeRef>,
    pub token_overflow: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContributionNode {
    pub node_id: String,
    pub parent_node_id: Option<String>,
    pub version: i32,
    pub status: String,
    pub difficulty: String,
    pub contributor: Option<String>,
    pub model_id: String,
    pub harness: Option<String>,
    pub statement: String,
    pub verified_body: Option<String>,
    pub verified_helpers: String,
    pub glue_proof: Option<String>,
    pub glue_helpers: String,
    /// Present when a read projection has replaced both source strings by their count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_lines: Option<usize>,
}

/// Shared by the database projection and in-memory contribution reports.
pub fn count_proof_lines(text: &str) -> usize {
    text.split([
        '\r', '\n', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ])
    .filter(|line| {
        !line
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{1f}')
            .is_empty()
    })
    .count()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContributionSession {
    pub task_id: String,
    pub node_id: String,
    pub node_version: i32,
    pub member_key: String,
    pub model_id: String,
    pub harness: String,
    pub active_seconds: f64,
    pub verify_calls: i32,
    pub compile_ms: i64,
    pub saved_checkpoint: bool,
    pub reported_input_tokens: u128,
    pub reported_output_tokens: u128,
    pub reported_total_tokens: u128,
    pub outcome: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContributionEvent {
    pub model_id: Option<String>,
    pub harness: Option<String>,
    pub operator: String,
    pub kind: String,
    pub tokens_used: u128,
}
