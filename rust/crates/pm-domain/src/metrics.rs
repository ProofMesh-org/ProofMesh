//! Pure Prometheus metrics domain models and text-exposition renderer.
//!
//! Strictly I/O-free: renders Rust host PostgreSQL pool, background lease
//! reclaimer, and HTTP router telemetry in Prometheus text exposition format.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Prometheus text exposition content type.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Live in-process runtime metrics emitted by `pm-host` (`sqlx` pool, reclaimer,
/// and router request latency).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct HostRuntimeMetrics {
    pub db_pool_connections: u32,
    pub db_pool_idle_connections: usize,
    pub reclaim_leader_runs_total: u64,
    pub reclaim_skipped_runs_total: u64,
    pub reclaimed_items_total: u64,
    pub http_requests_total: u64,
    pub http_request_duration_seconds_sum: f64,
    pub http_request_duration_seconds_count: u64,
}

/// Escapes a Prometheus label value (`\`, `\n`, `"`).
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

fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

/// Renders the Prometheus text exposition body for Rust host runtime telemetry.
pub fn render_prometheus_metrics(runtime: Option<&HostRuntimeMetrics>) -> String {
    let mut out = String::with_capacity(1024);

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
            "Expired leases reclaimed by the Rust host.",
        );
        let _ = writeln!(
            out,
            "proofmesh_rust_reclaimed_items_total {}",
            runtime.reclaimed_items_total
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
    fn renders_rust_runtime_metrics() {
        let runtime = HostRuntimeMetrics {
            db_pool_connections: 8,
            db_pool_idle_connections: 5,
            reclaim_leader_runs_total: 10,
            reclaim_skipped_runs_total: 2,
            reclaimed_items_total: 3,
            http_requests_total: 42,
            http_request_duration_seconds_sum: 0.75,
            http_request_duration_seconds_count: 42,
        };

        let body = render_prometheus_metrics(Some(&runtime));
        assert!(body.contains("proofmesh_rust_db_pool_connections{state=\"active\"} 3\n"));
        assert!(body.contains("proofmesh_rust_db_pool_connections{state=\"idle\"} 5\n"));
        assert!(body.contains("proofmesh_rust_db_pool_connections{state=\"total\"} 8\n"));
        assert!(body.contains("proofmesh_rust_reclaim_runs_total{outcome=\"leader\"} 10\n"));
        assert!(body.contains("proofmesh_rust_reclaim_runs_total{outcome=\"skipped\"} 2\n"));
        assert!(body.contains("proofmesh_rust_reclaimed_items_total 3\n"));
        assert!(body.contains("proofmesh_rust_http_requests_total 42\n"));
        assert!(body.contains("proofmesh_rust_http_request_duration_seconds_sum 0.75\n"));
        assert!(body.contains("proofmesh_rust_http_request_duration_seconds_count 42\n"));
        assert!(body.ends_with('\n'));
        assert!(render_prometheus_metrics(None).is_empty());
    }
}
