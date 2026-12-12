//! Source rows used to calculate live contribution scores at a single database snapshot.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContributionInputs {
    pub nodes: Vec<ContributionNode>,
    pub sessions: Vec<ContributionSession>,
    pub events: Vec<ContributionEvent>,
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
