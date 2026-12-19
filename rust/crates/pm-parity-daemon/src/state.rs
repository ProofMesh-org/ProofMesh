//! Durable campaign state: sealed checkpoint, layout helpers, event log.
//!
//! `checkpoint.json` is a self-verifying envelope:
//!
//! ```json
//! { "schema_version": 1, "sha256": "<digest>", "payload": { ... } }
//! ```
//!
//! `sha256` is the SHA-256 of the canonical JSON encoding of `payload`
//! (recursively sorted object keys).  The envelope is written with
//! [`crate::fsio::atomic_write`] after **every** completed subtask, so an
//! interrupted run can always be resumed from a complete, integrity-checked
//! state.  A tampered or truncated checkpoint fails closed on load.

use crate::fsio::{atomic_write, atomic_write_json, canonical_sha256, now_unix_ms, sha256_hex};
use crate::spec::CampaignSpec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const CHECKPOINT_ENVELOPE_SCHEMA_VERSION: u32 = 1;
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
pub const DAEMON_VERSION: &str = "1.3.0";

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_IN_PROGRESS: &str = "in_progress";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_BARRIER_SKIPPED: &str = "barrier_skipped";

pub const RUN_COMPLETED: &str = "completed";
pub const RUN_TIME_BUDGET_EXHAUSTED: &str = "time_budget_exhausted";
pub const RUN_MEMORY_WATERMARK_EXCEEDED: &str = "memory_watermark_exceeded";
pub const RUN_CANDIDATE_BUDGET_EXHAUSTED: &str = "candidate_budget_exhausted";

pub fn is_terminal_run_status(status: &str) -> bool {
    status == RUN_COMPLETED
}

pub fn is_terminal_task_state(state: &str) -> bool {
    matches!(
        state,
        STATUS_COMPLETED | STATUS_FAILED | STATUS_BARRIER_SKIPPED
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredLimits {
    pub max_seconds: u64,
    pub max_memory_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarrierState {
    pub red_flag: bool,
    pub hit_ids: Vec<String>,
    pub hit_status_classes: Vec<String>,
    pub report_rel_path: String,
    pub checked_at_unix_ms: u64,
    pub ledger_source: String,
    pub ledger_pinned_commit: String,
    pub ledger_snapshot_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtaskState {
    pub subtask_id: String,
    pub kind: String,
    pub state: String,
    pub candidate_cost: u64,
    #[serde(default)]
    pub result_rel_path: Option<String>,
    #[serde(default)]
    pub result_sha256: Option<String>,
    #[serde(default)]
    pub summary: Option<Value>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub completed_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskState {
    pub task_id: String,
    pub state: String,
    #[serde(default)]
    pub barrier: Option<BarrierState>,
    #[serde(default)]
    pub subtasks: Vec<SubtaskState>,
    #[serde(default)]
    pub request_rel_path: Option<String>,
    #[serde(default)]
    pub task_summary_rel_path: Option<String>,
    #[serde(default)]
    pub config_sha256: Option<String>,
    #[serde(default)]
    pub source_sha256: Option<String>,
    #[serde(default)]
    pub report_sha256: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub started_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub completed_at_unix_ms: Option<u64>,
}

impl TaskState {
    pub fn subtask(&self, subtask_id: &str) -> Option<&SubtaskState> {
        self.subtasks
            .iter()
            .find(|subtask| subtask.subtask_id == subtask_id)
    }

    pub fn subtask_mut(&mut self, subtask_id: &str) -> Option<&mut SubtaskState> {
        self.subtasks
            .iter_mut()
            .find(|subtask| subtask.subtask_id == subtask_id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointPayload {
    pub schema_version: u32,
    pub campaign_id: String,
    pub spec_sha256: String,
    pub limits: StoredLimits,
    pub status: String,
    pub stop_reason: Option<String>,
    pub run_count: u64,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub candidate_budget: u64,
    pub candidate_cost_spent: u64,
    pub peak_memory_mb: u64,
    pub subtasks_completed: u64,
    pub tasks_completed: u64,
    pub tasks_skipped: u64,
    pub tasks_failed: u64,
    pub promotion_requests: u64,
    pub promoted: u64,
    pub tasks: Vec<TaskState>,
}

impl CheckpointPayload {
    pub fn initial(
        spec: &CampaignSpec,
        spec_sha256: &str,
        limits: &StoredLimits,
        now: u64,
    ) -> Self {
        let tasks: Vec<TaskState> = spec
            .tasks
            .iter()
            .map(|task| TaskState {
                task_id: task.task_id.clone(),
                state: STATUS_PENDING.to_string(),
                barrier: None,
                subtasks: task
                    .subtasks
                    .iter()
                    .map(|subtask| SubtaskState {
                        subtask_id: subtask.subtask_id.clone(),
                        kind: subtask.kind_label().to_string(),
                        state: STATUS_PENDING.to_string(),
                        candidate_cost: subtask.candidate_cost(),
                        result_rel_path: None,
                        result_sha256: None,
                        summary: None,
                        elapsed_ms: 0,
                        error: None,
                        completed_at_unix_ms: None,
                    })
                    .collect(),
                request_rel_path: None,
                task_summary_rel_path: None,
                config_sha256: None,
                source_sha256: None,
                report_sha256: None,
                error: None,
                started_at_unix_ms: None,
                completed_at_unix_ms: None,
            })
            .collect();
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            campaign_id: spec.campaign_id.clone(),
            spec_sha256: spec_sha256.to_string(),
            limits: limits.clone(),
            status: STATUS_IN_PROGRESS.to_string(),
            stop_reason: None,
            run_count: 1,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            candidate_budget: spec.candidate_budget,
            candidate_cost_spent: 0,
            peak_memory_mb: 0,
            subtasks_completed: 0,
            tasks_completed: 0,
            tasks_skipped: 0,
            tasks_failed: 0,
            promotion_requests: 0,
            promoted: 0,
            tasks,
        }
    }

    /// Recompute the aggregate counters from the per-task state so resume can
    /// never drift from the durable truth.
    pub fn refresh_counters(&mut self) {
        self.subtasks_completed = 0;
        self.tasks_completed = 0;
        self.tasks_skipped = 0;
        self.tasks_failed = 0;
        self.promotion_requests = 0;
        self.candidate_cost_spent = 0;
        for task in &self.tasks {
            match task.state.as_str() {
                STATUS_COMPLETED => self.tasks_completed += 1,
                STATUS_BARRIER_SKIPPED => self.tasks_skipped += 1,
                STATUS_FAILED => self.tasks_failed += 1,
                _ => {}
            }
            if task.state == STATUS_COMPLETED && task.request_rel_path.is_some() {
                self.promotion_requests += 1;
            }
            for subtask in &task.subtasks {
                if subtask.state == STATUS_COMPLETED {
                    self.subtasks_completed += 1;
                    self.candidate_cost_spent = self
                        .candidate_cost_spent
                        .saturating_add(subtask.candidate_cost);
                }
            }
        }
        // The daemon never promotes; keep the field explicit and zero.
        self.promoted = 0;
    }
}

pub fn seal_checkpoint(payload: &Value) -> Value {
    json!({
        "schema_version": CHECKPOINT_ENVELOPE_SCHEMA_VERSION,
        "sha256": canonical_sha256(payload),
        "payload": payload,
    })
}

/// Verify a checkpoint envelope and return the payload.  Fails closed on any
/// schema, digest or shape mismatch.
pub fn verify_checkpoint_envelope(envelope: &Value) -> Result<Value, String> {
    let schema_version = envelope
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "checkpoint envelope missing schema_version".to_string())?;
    if schema_version != u64::from(CHECKPOINT_ENVELOPE_SCHEMA_VERSION) {
        return Err(format!(
            "unsupported checkpoint envelope schema_version {schema_version}"
        ));
    }
    let recorded = envelope
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "checkpoint envelope missing sha256".to_string())?;
    let payload = envelope
        .get("payload")
        .ok_or_else(|| "checkpoint envelope missing payload".to_string())?;
    let computed = canonical_sha256(payload);
    if computed != recorded {
        return Err(format!(
            "checkpoint digest mismatch: recorded {recorded}, computed {computed}"
        ));
    }
    Ok(payload.clone())
}

/// State-directory layout.  All durable paths are derived here.
#[derive(Debug, Clone)]
pub struct StateLayout {
    pub root: PathBuf,
}

impl StateLayout {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    pub fn spec(&self) -> PathBuf {
        self.root.join("campaign_spec.json")
    }

    pub fn checkpoint(&self) -> PathBuf {
        self.root.join("checkpoint.json")
    }

    pub fn events(&self) -> PathBuf {
        self.root.join("campaign_events.jsonl")
    }

    pub fn report(&self) -> PathBuf {
        self.root.join("CAMPAIGN_REPORT.md")
    }

    pub fn hashes(&self) -> PathBuf {
        self.root.join("hashes.txt")
    }

    pub fn task_dir(&self, task_id: &str) -> PathBuf {
        self.root.join("tasks").join(task_id)
    }

    pub fn task_dir_rel(task_id: &str) -> String {
        format!("tasks/{task_id}")
    }

    pub fn result_rel(task_id: &str, subtask_id: &str) -> String {
        format!("tasks/{task_id}/{subtask_id}.json")
    }

    pub fn barrier_rel(task_id: &str) -> String {
        format!("tasks/{task_id}/barrier.json")
    }

    pub fn evidence_rel(task_id: &str) -> String {
        format!("tasks/{task_id}/evidence.json")
    }

    pub fn task_summary_rel(task_id: &str) -> String {
        format!("tasks/{task_id}/task_summary.json")
    }

    pub fn request_rel(candidate_id: &str) -> String {
        format!("requests/{candidate_id}.json")
    }

    pub fn resolve(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Write the sealed checkpoint atomically and return the payload digest.
    pub fn persist_checkpoint(&self, payload: &CheckpointPayload) -> Result<String, String> {
        let value = serde_json::to_value(payload)
            .map_err(|error| format!("checkpoint payload serialization failed: {error}"))?;
        let envelope = seal_checkpoint(&value);
        atomic_write_json(&self.checkpoint(), &envelope)
            .map_err(|error| format!("write checkpoint failed: {error}"))?;
        Ok(envelope
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Load and verify the checkpoint payload.
    pub fn load_checkpoint(&self) -> Result<CheckpointPayload, String> {
        let raw = fs::read(self.checkpoint())
            .map_err(|error| format!("read checkpoint failed: {error}"))?;
        let envelope: Value = serde_json::from_slice(&raw)
            .map_err(|error| format!("checkpoint is not valid JSON: {error}"))?;
        let payload = verify_checkpoint_envelope(&envelope)?;
        serde_json::from_value(payload)
            .map_err(|error| format!("checkpoint payload does not match schema: {error}"))
    }
}

/// Append one event to `campaign_events.jsonl`; failures are surfaced as
/// strings because losing the audit trail is itself a campaign error.
pub fn append_event(layout: &StateLayout, event: Value) -> Result<(), String> {
    crate::fsio::append_jsonl(&layout.events(), &event)
        .map_err(|error| format!("append campaign event failed: {error}"))
}

pub fn event(run_id: &str, name: &str, fields: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("ts_unix_ms".to_string(), json!(now_unix_ms()));
    object.insert("run_id".to_string(), json!(run_id));
    object.insert("event".to_string(), json!(name));
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            object.insert(key, value);
        }
    }
    Value::Object(object)
}

/// SHA-256 of a file's raw bytes.
pub fn file_sha256(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("read {} failed: {error}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Atomically persist bytes and return their SHA-256 digest.
pub fn write_durable(path: &Path, bytes: &[u8]) -> Result<String, String> {
    atomic_write(path, bytes)
        .map_err(|error| format!("write {} failed: {error}", path.display()))?;
    Ok(sha256_hex(bytes))
}

/// Check that a state directory is fresh enough for a new `run-campaign`.
pub fn ensure_fresh_state_dir(root: &Path) -> Result<(), String> {
    if root.exists() {
        if !root.is_dir() {
            return Err(format!(
                "state path {} exists and is not a directory",
                root.display()
            ));
        }
        let mut entries =
            fs::read_dir(root).map_err(|error| format!("read state dir failed: {error}"))?;
        if entries.next().is_some() {
            return Err(format!(
                "state dir {} is not empty; use resume-campaign for an existing campaign",
                root.display()
            ));
        }
    }
    fs::create_dir_all(root).map_err(|error| format!("create state dir failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_envelope_detects_tampering() {
        let payload = json!({"campaign_id": "c1", "tasks": []});
        let mut envelope = seal_checkpoint(&payload);
        assert_eq!(verify_checkpoint_envelope(&envelope).unwrap(), payload);
        envelope["payload"]["campaign_id"] = json!("tampered");
        let error = verify_checkpoint_envelope(&envelope).unwrap_err();
        assert!(error.contains("digest mismatch"), "{error}");
    }

    #[test]
    fn run_status_and_task_state_predicates_are_explicit() {
        assert!(is_terminal_run_status(RUN_COMPLETED));
        assert!(!is_terminal_run_status(RUN_TIME_BUDGET_EXHAUSTED));
        assert!(is_terminal_task_state(STATUS_FAILED));
        assert!(is_terminal_task_state(STATUS_BARRIER_SKIPPED));
        assert!(!is_terminal_task_state(STATUS_IN_PROGRESS));
    }
}
