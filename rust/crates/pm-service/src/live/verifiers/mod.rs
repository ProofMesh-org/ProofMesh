//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).
//!
//! Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
//! retired in migration 0026 (#1018) when verification moved to the independent
//! `ProofMesh-Verifier` repository. These projections preserve the stable JSON
//! wire contracts and enrich live pools from external verifier endpoints.

mod capacity;
mod client;
mod jobs;
mod overview;
mod pool;
mod worker;

#[cfg(test)]
pub(super) use overview::project_admin_live;
pub(super) use overview::{
    project_admin_live_with_workers, project_broadcasts_overview, project_member_workers,
};
pub(super) use pool::{live_verifiers_summary, project_verifier_pool};

use super::import_evidence::WorkerImportState;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tokio::sync::{Mutex, OnceCell};
use worker::normalize_worker_row;

/// Loopback configuration for reading live external verifier pool counts from
/// `pm-legacy-verifier-bridge` (or directly from `pm-draft-server` when no
/// bridge is configured).
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalVerifierPoolConfig {
    pub url: String,
    pub token: Option<String>,
}

impl fmt::Debug for ExternalVerifierPoolConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalVerifierPoolConfig")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ExternalVerifierPoolSnapshot {
    #[serde(default)]
    pub online_workers: usize,
    #[serde(default)]
    pub total_workers: usize,
    #[serde(default)]
    pub busy_slots: i64,
    #[serde(default)]
    pub total_slots: i64,
    #[serde(default, alias = "queued_draft_jobs")]
    pub queued_jobs: i64,
    #[serde(skip)]
    pub(super) queue_split: Option<(i64, i64)>,
    #[serde(default)]
    pub leased_jobs: i64,
    #[serde(default)]
    pub job_counts: BTreeMap<String, i64>,
    #[serde(default)]
    pub workers: Vec<Value>,
    #[serde(default)]
    pub attempt_classes: BTreeMap<String, i64>,
    #[serde(default)]
    pub queue_metrics_by_worker: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    pub queue_metrics_by_member: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    pub queued_max_wait_ms: Option<i64>,
    #[serde(default)]
    pub queue_wait_ms: Option<Value>,
    #[serde(default)]
    pub worker_attempt_ms: Option<Value>,
    #[serde(default)]
    pub peak_rss_mb: Option<Value>,
}

struct PoolSample {
    completed: Instant,
    snapshot: Option<ExternalVerifierPoolSnapshot>,
}

pub struct ExternalVerifierPoolClient {
    http: reqwest::Client,
    summary: Option<(String, Option<String>)>,
    trusted: Vec<(String, String)>,
    cache: Mutex<Arc<OnceCell<PoolSample>>>,
    latest_import_snapshot: Arc<RwLock<Option<Vec<WorkerImportState>>>>,
}

/// Stable weak ETag for `GET /api/verifiers`, stripping wall-clock-sensitive
/// heartbeat timestamps and queued wait age so idle polls hit `304 Not Modified`.
pub fn verifiers_etag(payload: &Value) -> String {
    let mut state = payload.clone();
    if let Some(workers) = state.get_mut("workers").and_then(Value::as_array_mut) {
        for worker in workers.iter_mut().filter_map(Value::as_object_mut) {
            for volatile in [
                "last_heartbeat_at",
                "last_seen",
                "capacity_expires_at",
                "hardware_at",
                "last_selfcheck",
                "selfcheck_due_at",
                "cooldown_until",
            ] {
                worker.remove(volatile);
            }
        }
    }
    if let Some(queued) = state.get_mut("queued") {
        *queued = json!({"count": queued["count"]});
    }
    let mut encoded = String::new();
    super::snapshot::python_json(&json!([false, state]), &mut encoded);
    format!("W/\"{}\"", hex::encode(Sha256::digest(encoded.as_bytes())))
}

#[cfg(test)]
mod tests;
