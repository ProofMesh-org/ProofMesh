//! Unified structured debug checkpoint contract (`pm.checkpoint.v1`) shared across
//! Rust Host layers and Python worker/sync components.
//!
//! Strictly I/O-free: defines schema types, correlation fields, anomaly flags,
//! mandatory secret redaction, and JSONL serialization.

mod event;
mod redaction;
#[cfg(test)]
mod tests;

pub use redaction::redact_checkpoint_text;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema version tag emitted on every checkpoint line.
pub const CHECKPOINT_SCHEMA: &str = "pm.checkpoint.v1";

/// `tracing` event target intercepted by `pm-host`'s checkpoint sink layer.
pub const CHECKPOINT_TARGET: &str = "pm_checkpoint";

/// Environment variable toggling checkpoint logging (`1` / `true` / `yes` / `on`).
pub const CHECKPOINT_ENABLED_ENV: &str = "PROOFMESH_CHECKPOINT_LOG";

/// Optional JSONL append-only file path for checkpoints (defaults to stderr when unset).
pub const CHECKPOINT_PATH_ENV: &str = "PROOFMESH_CHECKPOINT_LOG_PATH";

/// Slow stage threshold in milliseconds (default: 250 ms).
pub const CHECKPOINT_SLOW_MS_ENV: &str = "PROOFMESH_CHECKPOINT_SLOW_MS";

/// Default slow-stage threshold in milliseconds.
pub const DEFAULT_CHECKPOINT_SLOW_MS: f64 = 250.0;

/// Maximum length of redacted free-text detail fields.
pub const MAX_CHECKPOINT_TEXT_BYTES: usize = 512;

/// Standardized outcome classification for a checkpoint hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointOutcome {
    Ok,
    Conflict,
    Timeout,
    Deadlock,
    Fallback,
    Dropped,
    Error,
}

/// Structured single-line checkpoint payload (`pm.checkpoint.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointEvent {
    pub schema: String,
    pub ts_ms: u64,
    pub service: String,
    pub layer: String,
    pub flow: String,
    pub stage: String,
    pub outcome: CheckpointOutcome,
    pub elapsed_ms: f64,
    pub slow: bool,
    pub request_id: Option<String>,
    pub task_id: Option<String>,
    pub node_id: Option<String>,
    pub lease_epoch: Option<i32>,
    pub submission_id: Option<String>,
    pub job_id: Option<String>,
    pub worker_id: Option<String>,
    pub claim_id: Option<String>,
    pub outbox_key: Option<String>,
    pub member_id: Option<String>,
    pub before_state: Option<String>,
    pub after_state: Option<String>,
    pub pg_code: Option<String>,
    pub error_code: Option<String>,
    pub anomaly_flags: Vec<String>,
    pub detail: BTreeMap<String, Value>,
}
