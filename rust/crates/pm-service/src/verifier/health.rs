//! Verifier worker dispatch health evaluation and exponential cooldown backoff.

use pm_domain::{HealthPolicyConfig, VerifierPoolMetrics, WorkerControlRecord, WorkerHealthStatus};
use serde_json::{json, Value};

/// Effective cooldown deadline across worker, manual, and member cooldowns.
pub fn effective_cooldown_until(worker: &WorkerControlRecord) -> f64 {
    worker
        .cooldown_until
        .unwrap_or(0.0)
        .max(worker.manual_cooldown_until.unwrap_or(0.0))
        .max(worker.member_cooldown_until.unwrap_or(0.0))
}

/// Evaluate capability self-check status aligned with `proofmesh/verifier_health.py::capability_status`.
pub fn capability_status(
    worker: &WorkerControlRecord,
    probe_path: &str,
    now: f64,
) -> WorkerHealthStatus {
    if worker.selfcheck_interval.is_none() {
        return WorkerHealthStatus::Legacy;
    }
    let state: Value = worker
        .selfcheck_state_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| json!({}));
    let Some(entry) = state.get(probe_path).and_then(Value::as_object) else {
        return WorkerHealthStatus::SelfcheckPending;
    };
    let Some(ok) = entry.get("ok").and_then(Value::as_bool) else {
        return WorkerHealthStatus::SelfcheckPending;
    };
    if !ok {
        return WorkerHealthStatus::SelfcheckFailed;
    }
    let due_at = entry.get("due_at").and_then(Value::as_f64).unwrap_or(0.0);
    if due_at <= now {
        return WorkerHealthStatus::SelfcheckStale;
    }
    WorkerHealthStatus::Healthy
}

/// Overall worker health status aligned with `proofmesh/verifier_health.py::health_status`.
pub fn compute_worker_health_status(worker: &WorkerControlRecord, now: f64) -> WorkerHealthStatus {
    if effective_cooldown_until(worker) > now {
        return WorkerHealthStatus::Cooldown;
    }
    capability_status(worker, "L1", now)
}

/// Check whether a worker is eligible to receive new dispatches right now.
pub fn is_worker_dispatch_healthy(
    worker: &WorkerControlRecord,
    probe_path: &str,
    now: f64,
    stale_seconds: f64,
) -> bool {
    if now - worker.last_heartbeat_at > stale_seconds {
        return false;
    }
    if effective_cooldown_until(worker) > now {
        return false;
    }
    let caps: Value = serde_json::from_str(&worker.capabilities_json).unwrap_or_else(|_| json!({}));
    if caps
        .pointer("/memory_pressure/paused")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    matches!(
        capability_status(worker, probe_path, now),
        WorkerHealthStatus::Healthy | WorkerHealthStatus::Legacy
    )
}

pub use pm_domain::AutoCooldownDecision;

/// Preview one fault for a caller with a worker snapshot. Completions use
/// the same policy on the persisted streak returned by the counter update.
pub fn evaluate_env_fault_cooldown(
    worker: &WorkerControlRecord,
    policy: &HealthPolicyConfig,
    now: f64,
) -> Option<AutoCooldownDecision> {
    policy.env_fault_cooldown(
        &worker.worker_id,
        now,
        worker.env_streak.saturating_add(1),
        worker.cooldown_level,
        worker.cooldown_until,
    )
}

/// Aggregate fleet metrics across all registered workers for Prometheus `/metrics`.
pub fn aggregate_pool_metrics(
    workers: &[WorkerControlRecord],
    now: f64,
    stale_seconds: f64,
) -> VerifierPoolMetrics {
    let mut metrics = VerifierPoolMetrics {
        total_workers: workers.len(),
        ..Default::default()
    };
    for w in workers {
        let online = now - w.last_heartbeat_at <= stale_seconds;
        if online {
            metrics.online_workers += 1;
            metrics.busy_slots += i64::from(w.active_jobs);
            metrics.total_slots += i64::from(w.max_concurrency);
        }
        if effective_cooldown_until(w) > now {
            metrics.cooldown_workers += 1;
        }
        metrics.jobs_completed_total += i64::from(w.jobs_completed);
        metrics.jobs_failed_total += i64::from(w.jobs_failed);
        metrics.jobs_failed_env_total += i64::from(w.jobs_failed_env);
        metrics.jobs_failed_resource_total += i64::from(w.jobs_failed_resource);
        metrics.jobs_failed_transport_total += i64::from(w.jobs_failed_transport);
        metrics.total_compile_ms += w.total_compile_ms;
    }
    metrics
}
