//! Verifier worker dispatch health evaluation and exponential cooldown backoff.

use pm_domain::{
    HealthPolicyConfig, NewHealthEvent, VerifierPoolMetrics, WorkerControlRecord,
    WorkerHealthStatus,
};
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

/// Auto-cooldown escalation decision when consecutive `ENV_FAULT` completions hit `policy.env_streak`.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoCooldownDecision {
    pub until: f64,
    pub reason: String,
    pub level: i32,
    pub event: NewHealthEvent,
}

pub fn evaluate_env_fault_cooldown(
    worker: &WorkerControlRecord,
    policy: &HealthPolicyConfig,
    now: f64,
) -> Option<AutoCooldownDecision> {
    let next_streak = worker.env_streak + 1;
    if next_streak < policy.env_streak {
        return None;
    }
    let shift = worker.cooldown_level.clamp(0, 16) as u32;
    let multiplier = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
    let duration = policy
        .cooldown_min_seconds
        .saturating_mul(multiplier)
        .clamp(policy.cooldown_min_seconds, policy.cooldown_max_seconds);
    let until = now + duration as f64;
    let next_level = worker.cooldown_level.saturating_add(1);
    let reason = "ENV_FAULT_STREAK".to_string();
    let payload = json!({
        "worker_id": worker.worker_id,
        "at": now,
        "event": "WORKER_AUTO_COOLDOWN",
        "reason": reason,
        "cooldown_until": until,
        "previous_cooldown_until": worker.cooldown_until,
        "cooldown_level": next_level,
        "env_streak": next_streak,
    });
    Some(AutoCooldownDecision {
        until,
        reason,
        level: next_level,
        event: NewHealthEvent {
            worker_id: worker.worker_id.clone(),
            at: now,
            event: "WORKER_AUTO_COOLDOWN".into(),
            payload_json: payload.to_string(),
        },
    })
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
