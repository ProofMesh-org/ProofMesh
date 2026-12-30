use super::ExternalVerifierPoolSnapshot;
use serde_json::Value;
use std::collections::BTreeMap;

const JOB_STATUSES: [&str; 8] = [
    "QUEUED",
    "CLAIMED",
    "DONE",
    "FAILED",
    "FAILED_ENV",
    "FAILED_RESOURCE",
    "FAILED_TRANSPORT",
    "EXPIRED",
];

pub(super) fn zero_jobs() -> BTreeMap<&'static str, i64> {
    JOB_STATUSES.into_iter().map(|status| (status, 0)).collect()
}

pub(super) fn project_jobs(pool: &ExternalVerifierPoolSnapshot) -> BTreeMap<&'static str, i64> {
    let mut jobs = zero_jobs();
    for &status in &JOB_STATUSES {
        if let Some(&count) = pool.job_counts.get(status) {
            jobs.insert(status, count.max(0));
        }
    }
    if jobs.get("FAILED_ENV").copied().unwrap_or(0) == 0 {
        let worker_env_faults: i64 = pool
            .workers
            .iter()
            .filter_map(|w| w.get("environment_faults").and_then(Value::as_i64))
            .filter(|&v| v > 0)
            .sum();
        if worker_env_faults > 0 {
            jobs.insert("FAILED_ENV", worker_env_faults);
        }
    }
    jobs.insert("QUEUED", pool.queued_jobs.max(0));
    jobs.insert("CLAIMED", pool.leased_jobs.max(pool.busy_slots).max(0));
    jobs
}
