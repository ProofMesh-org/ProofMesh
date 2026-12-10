use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolHostRecord {
    pub mode: String,
    pub backend: String,
    pub worker_stale_seconds: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerDispatchRecord {
    pub leased: i64,
    pub advanced: bool,
    pub principal_until: Option<f64>,
    pub cooldown_reason: Option<String>,
    pub cooldown_note: Option<String>,
    pub selfcheck_interval: Option<f64>,
    pub selfcheck_due_at: Option<f64>,
    pub selfcheck_at: Option<f64>,
    pub selfcheck_state: Option<String>,
    pub selfcheck_result: Option<String>,
    pub selfcheck_challenge: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildDetailRecord {
    pub module: String,
    pub status: String,
    pub attempts: i32,
    pub diagnostic: String,
    pub assigned_worker: Option<String>,
    pub waiting_jobs: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveCapacityRaw {
    pub host: Option<PoolHostRecord>,
    pub workers: BTreeMap<String, WorkerDispatchRecord>,
    pub queued: BTreeMap<String, i64>,
    pub deferred: BTreeMap<String, i64>,
    pub module_builds: BTreeMap<String, i64>,
    pub quorum_conflicts: i64,
    pub build_details: Vec<BuildDetailRecord>,
}

impl LiveCapacityRaw {
    pub fn settings<'a>(
        &'a self,
        mode: &'a str,
        backend: &'a str,
        stale: f64,
    ) -> (&'a str, &'a str, f64) {
        self.host.as_ref().map_or((mode, backend, stale), |h| {
            (h.mode.as_str(), h.backend.as_str(), h.worker_stale_seconds)
        })
    }
}
