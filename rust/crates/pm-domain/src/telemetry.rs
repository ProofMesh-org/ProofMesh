use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub samples: i64,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AttemptGroup {
    pub samples: i64,
    pub p50_wait_seconds: Option<f64>,
    pub p95_wait_seconds: Option<f64>,
    pub expired_rate: f64,
    pub retry_rate: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueGroups {
    pub by_class: BTreeMap<String, AttemptGroup>,
    pub by_worker: BTreeMap<String, AttemptGroup>,
    pub by_member: BTreeMap<String, AttemptGroup>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueTelemetry {
    pub wait: LatencySummary,
    pub duration: LatencySummary,
    pub groups: QueueGroups,
    pub attempt_classes: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskNote {
    pub note_id: i64,
    pub task_id: String,
    pub node_id: Option<String>,
    pub author_member: String,
    pub author_role: String,
    pub kind: String,
    pub authority: String,
    pub content: String,
    pub created_at: f64,
}
