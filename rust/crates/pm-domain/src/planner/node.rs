use super::PlannerActor;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuidanceBaseline {
    pub version: i32,
    pub planner_guidance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeGuidanceResult {
    pub node_id: String,
    pub planner_guidance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingInput {
    pub node_id: String,
    pub difficulty: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(t))` = set tier.
    pub min_tier: Option<Option<String>>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(t))` = set tier.
    pub preferred_tier: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingDbParams {
    pub actor: PlannerActor,
    pub node_id: String,
    pub difficulty: Option<String>,
    pub min_tier: Option<Option<String>>,
    pub preferred_tier: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingResult {
    pub node_id: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeDispatchInput {
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub reason: String,
    pub category: String,
    pub force_release: bool,
    /// Guard a single-node pause and release against a replacement lease.
    pub expected_lease_epoch: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetNodeDispatchDbParams {
    pub actor: PlannerActor,
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub reason: String,
    pub category: String,
    pub force_release: bool,
    /// Guard a single-node pause and release against a replacement lease.
    pub expected_lease_epoch: Option<i32>,
    pub actor_label: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeDispatchResult {
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub force_released: bool,
    pub released_node_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForceReleaseNodeResult {
    pub node_id: String,
    pub status: String,
    pub released: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveFailureAggregateResult {
    pub aggregate_id: i64,
    pub status: String,
    pub reason: String,
    pub resumed_node_ids: Vec<String>,
    pub skipped_manual_pause_ids: Vec<String>,
}
