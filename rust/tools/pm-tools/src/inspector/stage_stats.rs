//! Latency reporting for original v1 rows. Normalized v2 envelopes cannot recover
//! the original stage labels, fractional latency, slow flag or anomaly counters.
use pm_domain::CHECKPOINT_SCHEMA;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const STAGES: &[&str] = &[
    "account.prover_or_revoke.done",
    "auth.resolve.done",
    "cache.live.lookup",
    "db.pool.init",
    "db.py.reclaim",
    "db.tx.error",
    "gb.gateway.cycle.done",
    "gb.outbox.dispatch",
    "gb.outbox.transition",
    "gb.sync.full.done",
    "gb.sync.priority.done",
    "gb.task.transition",
    "http.request.done",
    "mcp.checkpoint_or_fail.done",
    "mcp.claim.done",
    "mcp.commit_proof.done",
    "mcp.decompose.done",
    "mcp.dispatch.route",
    "mcp.enqueue.done",
    "mcp.renew.done",
    "mcp.verify_sync.done",
    "notify.loop.event",
    "planner.policy_or_notice.done",
    "reclaim.sweep.done",
    "vjob.claim.host",
    "vjob.complete.host",
    "vjob.heartbeat.host",
    "worker.heartbeat.send",
    "worker.memory_pressure.transition",
    "worker.slot.claim",
    "worker.slot.compile",
    "worker.slot.complete",
];
const FLAGS: &[&str] = &[
    "auto_cooldown_triggered",
    "blank_checkpoint_marked_saved",
    "bwrap_overlay_missing",
    "cert_ready_null_artifact",
    "cgroup_oom_detected",
    "commit_before_verify",
    "complete_409_conflict",
    "confirmed_oom",
    "dispatching_reclaimed_concurrently",
    "double_retire_poison",
    "empty_cert_admission",
    "enqueue_no_worker_bridge",
    "epoch_vs_attempts_mismatch",
    "expired_takeover_budget_risk",
    "failed_false_missing",
    "fallback_404",
    "fallback_without_upstream",
    "gateway_host_404",
    "http_5xx",
    "illegal_state_transition",
    "init_deadline_uncapped",
    "instance_non_prover_issuer",
    "lease_lost_mid_compile",
    "lease_shrunk_on_renew",
    "lock_order_sessions_first",
    "memory_pressure_paused",
    "module_builds_empty_container",
    "notify_reconnect_loop",
    "paged_inventory_stalled",
    "pg_deadlock_40P01",
    "pg_invalid_json_22P02",
    "pg_pool_timeout",
    "pg_statement_timeout_57014",
    "pg_unique_23505_summary",
    "pmx_non_mcp_rejected",
    "post_commit_verify_failed",
    "priority_limit_32_saturated",
    "priority_rate_limited",
    "probe_before_backoff_expiry",
    "reclaim_storm",
    "reopen_poisoned_proved",
    "request_timeout",
    "revoke_without_lease_release",
    "silent_drop_exploration_fields",
    "slot_thread_fatal_exception",
    "slow_stage",
    "stale_exec_class_on_done",
    "statement_timeout_disabled",
    "submission_attempt_left_open",
    "terminal_on_first_attempt",
    "untrusted_claimed_authoritative",
    "upstream_timeout",
    "vjob_expired_null_result",
    "wire_missing_required_key",
];

#[derive(Default)]
pub(super) struct StageStats {
    groups: BTreeMap<&'static str, Group>,
    v1_rows: u64,
    normalized_rows: u64,
    invalid_latency: u64,
}
#[derive(Default)]
struct Group {
    latency: Vec<f64>,
    errors: u64,
    slow: u64,
    flags: BTreeMap<&'static str, u64>,
    services: BTreeSet<String>,
}

fn label(v: &str, vocabulary: &'static [&'static str]) -> &'static str {
    vocabulary
        .binary_search(&v)
        .map(|i| vocabulary[i])
        .unwrap_or("other")
}

pub(super) fn safe_stage(s: &str) -> &'static str {
    label(s, STAGES)
}
pub(super) fn safe_flag(s: &str) -> &'static str {
    label(s, FLAGS)
}

// Formatting the binary float directly matches Python round(x, precision),
// including ties (scaling by 100 before rounding introduces another rounding).
fn rounded(v: f64, precision: usize) -> f64 {
    format!("{v:.precision$}")
        .parse()
        .expect("formatted finite number")
}
fn percentile(sorted: &[f64], percent: f64) -> f64 {
    let rank = (percent / 100.) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    rounded(
        sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo as f64),
        2,
    )
}
impl StageStats {
    pub(super) fn observe(&mut self, row: &Value, normalized: &Value) {
        if row["schema"] != CHECKPOINT_SCHEMA {
            self.normalized_rows += 1;
            return;
        }
        let latency = match &row["elapsed_ms"] {
            Value::Null => 0.0,
            Value::Number(n) => match n.as_f64().filter(|v| v.is_finite() && *v >= 0.) {
                Some(v) => v,
                None => {
                    self.invalid_latency += 1;
                    return;
                }
            },
            _ => {
                self.invalid_latency += 1;
                return;
            }
        };
        self.v1_rows += 1;
        let stage = safe_stage(row["stage"].as_str().unwrap_or(""));
        let group = self.groups.entry(stage).or_default();
        group.latency.push(latency);
        group.errors += u64::from(!matches!(row["outcome"].as_str(), Some("ok" | "fallback")));
        group.slow += u64::from(row["slow"].as_bool() == Some(true));
        group.services.insert(
            normalized["service"]
                .as_str()
                .expect("normalized service")
                .into(),
        );
        if let Some(flags) = row["anomaly_flags"].as_array() {
            for flag in flags
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                *group.flags.entry(safe_flag(flag)).or_default() += 1;
            }
        }
    }
    pub(super) fn finish(self) -> (Value, Value) {
        let mut groups = BTreeMap::new();
        for (name, mut group) in self.groups {
            let samples = &mut group.latency;
            samples.sort_by(f64::total_cmp);
            let count = samples.len();
            let max = samples[count - 1];
            let sum: f64 = samples.iter().sum();
            let average = if sum.is_finite() {
                sum / count as f64
            } else {
                // Avoid overflow for very large but finite durations.
                let scaled_sum: f64 = samples.iter().map(|v| v / max).sum();
                max * (scaled_sum / count as f64)
            };
            groups.insert(
                name,
                json!({
                    "count": count,
                    "errors": group.errors,
                    "error_rate": rounded(group.errors as f64 / count as f64,4),
                    "slow_count": group.slow,
                    "avg_ms": rounded(average,2),
                    "p50_ms": percentile(samples,50.),
                    "p95_ms": percentile(samples,95.),
                    "p99_ms": percentile(samples,99.),
                    "max_ms": rounded(max,2),
                    "services": group.services,
                    "anomaly_flags": group.flags,
                }),
            );
        }
        (
            json!(groups),
            json!({"v1_rows":self.v1_rows,"normalized_v2_rows_excluded":self.normalized_rows,"invalid_latency_rows_excluded":self.invalid_latency}),
        )
    }
}
