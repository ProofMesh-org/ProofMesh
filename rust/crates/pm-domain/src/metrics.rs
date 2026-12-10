//! Pure Prometheus metrics domain models and text-exposition renderer.
//!
//! Strictly I/O-free: mirrors the canonical metric families in `proofmesh/metrics.py`
//! and adds Rust host pool/reclaimer/HTTP telemetry without pulling in any HTTP
//! or SQL dependencies.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::VerifierPoolMetrics;

/// Prometheus text exposition content type matching `proofmesh/metrics.py`.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Single durable counter sample stored in `proofmesh_metrics`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricCounterSample {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub value: f64,
}

/// Aggregated verification job count partitioned by status and memory tier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationJobBucket {
    pub status: String,
    pub memory_tier: String,
    pub count: i64,
}

/// Prometheus summary aggregate (`_count` and `_sum`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SummaryAggregate {
    pub count: i64,
    pub sum: f64,
}

/// Read-only PostgreSQL metrics snapshot aligned with `proofmesh/metrics.py::render`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DbMetricsSnapshot {
    pub counters: Vec<MetricCounterSample>,
    pub verification_jobs: Vec<VerificationJobBucket>,
    pub verification_wait_seconds: SummaryAggregate,
    pub verification_execution_seconds: SummaryAggregate,
    pub shared_sampling_total: f64,
    pub circuit_breaker_trips_total: f64,
}

/// Live in-process runtime metrics emitted by `pm-host` (`sqlx` pool, reclaimer,
/// `LISTEN/NOTIFY` listener, and router request latency).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct HostRuntimeMetrics {
    pub db_pool_connections: u32,
    pub db_pool_idle_connections: usize,
    pub reclaim_leader_runs_total: u64,
    pub reclaim_skipped_runs_total: u64,
    pub reclaimed_items_total: u64,
    pub queue_notify_events_total: u64,
    pub queue_notify_reconnects_total: u64,
    pub http_requests_total: u64,
    pub http_request_duration_seconds_sum: f64,
    pub http_request_duration_seconds_count: u64,
}

/// Escapes a Prometheus label value (`\`, `\n`, `"`), matching `proofmesh/metrics.py`.
pub fn escape_prometheus_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn format_metric_value(value: f64) -> String {
    if !value.is_finite() || value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn format_labels(labels: &BTreeMap<String, String>) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let mut out = String::from("{");
    for (idx, (key, value)) in labels.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{key}=\"{}\"", escape_prometheus_label(value));
    }
    out.push('}');
    out
}

fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn write_sample(out: &mut String, name: &str, labels: &BTreeMap<String, String>, value: f64) {
    let label_text = format_labels(labels);
    let rendered = format_metric_value(value);
    let _ = writeln!(out, "{name}{label_text} {rendered}");
}

/// Renders the Prometheus text exposition body matching `proofmesh/metrics.py`,
/// optionally appending Rust verifier pool and host runtime telemetry.
pub fn render_prometheus_metrics(
    db: &DbMetricsSnapshot,
    pool: Option<&VerifierPoolMetrics>,
    runtime: Option<&HostRuntimeMetrics>,
) -> String {
    let mut out = String::with_capacity(2048);

    let mut errors_samples: Vec<&MetricCounterSample> = Vec::new();
    let mut cache_samples: Vec<&MetricCounterSample> = Vec::new();
    let mut backoff_samples: Vec<&MetricCounterSample> = Vec::new();
    let mut extra_counters: BTreeMap<&str, Vec<&MetricCounterSample>> = BTreeMap::new();

    for sample in &db.counters {
        match sample.name.as_str() {
            "proofmesh_shared_sampling_total" | "proofmesh_circuit_breaker_trips_total" => {
                // Live aggregates already include durable counter rows.
            }
            "proofmesh_verification_errors_total" => errors_samples.push(sample),
            "proofmesh_verification_cache_total" => cache_samples.push(sample),
            "proofmesh_worker_memory_backoff_total" => backoff_samples.push(sample),
            other => extra_counters.entry(other).or_default().push(sample),
        }
    }

    // 1. Verification jobs gauge
    write_header(
        &mut out,
        "proofmesh_verification_jobs",
        "gauge",
        "Verification jobs by status and required memory tier.",
    );
    for bucket in &db.verification_jobs {
        let mut labels = BTreeMap::new();
        labels.insert("memory_tier".to_string(), bucket.memory_tier.clone());
        labels.insert("status".to_string(), bucket.status.clone());
        write_sample(
            &mut out,
            "proofmesh_verification_jobs",
            &labels,
            bucket.count as f64,
        );
    }

    // 2. Enqueue-to-first-claim wait summary
    write_header(
        &mut out,
        "proofmesh_verification_wait_seconds",
        "summary",
        "Time from enqueue to first claim in seconds.",
    );
    let _ = writeln!(
        out,
        "proofmesh_verification_wait_seconds_sum {}",
        format_metric_value(db.verification_wait_seconds.sum)
    );
    let _ = writeln!(
        out,
        "proofmesh_verification_wait_seconds_count {}",
        db.verification_wait_seconds.count
    );

    // 3. Execution duration summary
    write_header(
        &mut out,
        "proofmesh_verification_execution_seconds",
        "summary",
        "Claimed verification execution time in seconds.",
    );
    let _ = writeln!(
        out,
        "proofmesh_verification_execution_seconds_sum {}",
        format_metric_value(db.verification_execution_seconds.sum)
    );
    let _ = writeln!(
        out,
        "proofmesh_verification_execution_seconds_count {}",
        db.verification_execution_seconds.count
    );

    // 4. Error counter
    write_header(
        &mut out,
        "proofmesh_verification_errors_total",
        "counter",
        "Completed verification attempts by error class.",
    );
    for sample in errors_samples {
        write_sample(&mut out, &sample.name, &sample.labels, sample.value);
    }

    // 5. Cache counter
    write_header(
        &mut out,
        "proofmesh_verification_cache_total",
        "counter",
        "Verification cache lookups by outcome.",
    );
    for sample in cache_samples {
        write_sample(&mut out, &sample.name, &sample.labels, sample.value);
    }

    // 6. Shared sampling counter
    write_header(
        &mut out,
        "proofmesh_shared_sampling_total",
        "counter",
        "Shared-worker replay jobs created.",
    );
    let _ = writeln!(
        out,
        "proofmesh_shared_sampling_total {}",
        format_metric_value(db.shared_sampling_total)
    );

    // 7. Circuit breaker trips counter
    write_header(
        &mut out,
        "proofmesh_circuit_breaker_trips_total",
        "counter",
        "Shared-worker circuits tripped.",
    );
    let _ = writeln!(
        out,
        "proofmesh_circuit_breaker_trips_total {}",
        format_metric_value(db.circuit_breaker_trips_total)
    );

    // 8. Worker memory backoff counter
    write_header(
        &mut out,
        "proofmesh_worker_memory_backoff_total",
        "counter",
        "Worker entries into host-memory backoff.",
    );
    for sample in backoff_samples {
        write_sample(&mut out, &sample.name, &sample.labels, sample.value);
    }

    // Extra dynamic counters from `proofmesh_metrics` (e.g., OOM escalations)
    for (name, samples) in extra_counters {
        write_header(&mut out, name, "counter", "ProofMesh operational counter.");
        for sample in samples {
            write_sample(&mut out, name, &sample.labels, sample.value);
        }
    }

    if let Some(pool) = pool {
        write_header(
            &mut out,
            "proofmesh_verifier_workers",
            "gauge",
            "Registered verifier workers by state.",
        );
        let _ = writeln!(
            out,
            "proofmesh_verifier_workers{{state=\"total\"}} {}",
            pool.total_workers
        );
        let _ = writeln!(
            out,
            "proofmesh_verifier_workers{{state=\"online\"}} {}",
            pool.online_workers
        );
        let _ = writeln!(
            out,
            "proofmesh_verifier_workers{{state=\"cooldown\"}} {}",
            pool.cooldown_workers
        );

        write_header(
            &mut out,
            "proofmesh_verifier_slots",
            "gauge",
            "Online verifier concurrency slots by state.",
        );
        let _ = writeln!(
            out,
            "proofmesh_verifier_slots{{state=\"busy\"}} {}",
            pool.busy_slots
        );
        let _ = writeln!(
            out,
            "proofmesh_verifier_slots{{state=\"total\"}} {}",
            pool.total_slots
        );
    }

    if let Some(runtime) = runtime {
        let total = runtime.db_pool_connections as usize;
        let idle = runtime.db_pool_idle_connections.min(total);
        let active = total.saturating_sub(idle);

        write_header(
            &mut out,
            "proofmesh_rust_db_pool_connections",
            "gauge",
            "Rust host PostgreSQL pool connections by state.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_db_pool_connections{{state=\"active\"}} {active}"
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_db_pool_connections{{state=\"idle\"}} {idle}"
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_db_pool_connections{{state=\"total\"}} {total}"
        );

        write_header(
            &mut out,
            "proofmesh_rust_reclaim_runs_total",
            "counter",
            "Rust host background lease reclaim sweeps by leadership outcome.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_reclaim_runs_total{{outcome=\"leader\"}} {}",
            runtime.reclaim_leader_runs_total
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_reclaim_runs_total{{outcome=\"skipped\"}} {}",
            runtime.reclaim_skipped_runs_total
        );

        write_header(
            &mut out,
            "proofmesh_rust_reclaimed_items_total",
            "counter",
            "Expired leases and queue items reclaimed by the Rust host.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_reclaimed_items_total {}",
            runtime.reclaimed_items_total
        );

        write_header(
            &mut out,
            "proofmesh_rust_queue_notify_events_total",
            "counter",
            "PostgreSQL LISTEN/NOTIFY queue events observed by the Rust host.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_queue_notify_events_total {}",
            runtime.queue_notify_events_total
        );

        write_header(
            &mut out,
            "proofmesh_rust_queue_notify_reconnects_total",
            "counter",
            "PostgreSQL LISTEN/NOTIFY reconnect attempts by the Rust host.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_queue_notify_reconnects_total {}",
            runtime.queue_notify_reconnects_total
        );

        write_header(
            &mut out,
            "proofmesh_rust_http_requests_total",
            "counter",
            "HTTP requests handled by the Rust host router.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_http_requests_total {}",
            runtime.http_requests_total
        );

        write_header(
            &mut out,
            "proofmesh_rust_http_request_duration_seconds",
            "summary",
            "HTTP request latency handled by the Rust host router in seconds.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_http_request_duration_seconds_sum {}",
            format_metric_value(runtime.http_request_duration_seconds_sum)
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_http_request_duration_seconds_count {}",
            runtime.http_request_duration_seconds_count
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_escaping_matches_prometheus_exposition_spec() {
        assert_eq!(escape_prometheus_label("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }

    #[test]
    fn renders_canonical_python_compatible_families_and_rust_runtime_metrics() {
        let mut err_labels = BTreeMap::new();
        err_labels.insert("error_code".to_string(), "RESOURCE_LIMIT".to_string());
        let mut cache_hit_labels = BTreeMap::new();
        cache_hit_labels.insert("outcome".to_string(), "hit".to_string());
        let mut oom_labels = BTreeMap::new();
        oom_labels.insert("from_tier".to_string(), "8g".to_string());
        oom_labels.insert("to_tier".to_string(), "16g".to_string());

        let db = DbMetricsSnapshot {
            counters: vec![
                MetricCounterSample {
                    name: "proofmesh_verification_errors_total".to_string(),
                    labels: err_labels,
                    value: 3.0,
                },
                MetricCounterSample {
                    name: "proofmesh_verification_cache_total".to_string(),
                    labels: cache_hit_labels,
                    value: 7.0,
                },
                MetricCounterSample {
                    name: "proofmesh_worker_memory_backoff_total".to_string(),
                    labels: BTreeMap::new(),
                    value: 1.0,
                },
                MetricCounterSample {
                    name: "proofmesh_verification_oom_escalations_total".to_string(),
                    labels: oom_labels,
                    value: 2.0,
                },
                // Duplicate live aggregates in raw counters must be deduplicated.
                MetricCounterSample {
                    name: "proofmesh_shared_sampling_total".to_string(),
                    labels: BTreeMap::new(),
                    value: 2.0,
                },
            ],
            verification_jobs: vec![VerificationJobBucket {
                status: "DONE".to_string(),
                memory_tier: "8g".to_string(),
                count: 5,
            }],
            verification_wait_seconds: SummaryAggregate {
                count: 5,
                sum: 1.25,
            },
            verification_execution_seconds: SummaryAggregate {
                count: 5,
                sum: 12.5,
            },
            shared_sampling_total: 2.0,
            circuit_breaker_trips_total: 1.0,
        };
        let pool = VerifierPoolMetrics {
            total_workers: 4,
            online_workers: 3,
            cooldown_workers: 1,
            busy_slots: 2,
            total_slots: 12,
            ..Default::default()
        };
        let runtime = HostRuntimeMetrics {
            db_pool_connections: 8,
            db_pool_idle_connections: 5,
            reclaim_leader_runs_total: 10,
            reclaim_skipped_runs_total: 2,
            reclaimed_items_total: 3,
            queue_notify_events_total: 19,
            queue_notify_reconnects_total: 0,
            http_requests_total: 42,
            http_request_duration_seconds_sum: 0.75,
            http_request_duration_seconds_count: 42,
        };

        let body = render_prometheus_metrics(&db, Some(&pool), Some(&runtime));
        assert!(body.contains("# HELP proofmesh_verification_jobs "));
        assert!(body.contains("# TYPE proofmesh_verification_jobs gauge"));
        assert!(
            body.contains("proofmesh_verification_jobs{memory_tier=\"8g\",status=\"DONE\"} 5\n")
        );
        assert!(body.contains("proofmesh_verification_wait_seconds_sum 1.25\n"));
        assert!(body.contains("proofmesh_verification_wait_seconds_count 5\n"));
        assert!(
            body.contains("proofmesh_verification_errors_total{error_code=\"RESOURCE_LIMIT\"} 3\n")
        );
        assert!(body.contains("proofmesh_verification_cache_total{outcome=\"hit\"} 7\n"));
        assert!(body.contains("proofmesh_shared_sampling_total 2\n"));
        assert_eq!(body.matches("proofmesh_shared_sampling_total 2").count(), 1);
        assert!(body.contains("proofmesh_circuit_breaker_trips_total 1\n"));
        assert!(body.contains("proofmesh_worker_memory_backoff_total 1\n"));
        assert!(body.contains(
            "proofmesh_verification_oom_escalations_total{from_tier=\"8g\",to_tier=\"16g\"} 2\n"
        ));
        assert!(body.contains("proofmesh_verifier_workers{state=\"online\"} 3\n"));
        assert!(body.contains("proofmesh_verifier_slots{state=\"busy\"} 2\n"));
        assert!(body.contains("proofmesh_rust_db_pool_connections{state=\"active\"} 3\n"));
        assert!(body.contains("proofmesh_rust_db_pool_connections{state=\"idle\"} 5\n"));
        assert!(body.contains("proofmesh_rust_reclaim_runs_total{outcome=\"leader\"} 10\n"));
        assert!(body.contains("proofmesh_rust_http_requests_total 42\n"));
        assert!(body.ends_with('\n'));
    }
}
