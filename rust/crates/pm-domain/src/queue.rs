use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub acquired_lock: bool,
    pub expired_nodes: u64,
    #[serde(default)]
    pub expired_dispatch_guards: u64,
}

impl ReclaimReport {
    pub fn total_reclaimed(&self) -> u64 {
        self.expired_nodes + self.expired_dispatch_guards
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkloadMetrics {
    pub name: String,
    pub ops: u64,
    pub errors: u64,
    pub qps: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub error_breakdown: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolOccupancy {
    pub size: u32,
    pub idle: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DbLoadReport {
    pub schema: String,
    pub workers: usize,
    pub elapsed_secs: f64,
    pub pool: PoolOccupancy,
    pub workloads: Vec<WorkloadMetrics>,
}
