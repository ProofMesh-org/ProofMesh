//! Lightweight Prometheus metrics exporter after built-in Verifier retirement
//! (migration 0026 / #985 / #1018).

use pm_domain::{render_prometheus_metrics, HostRuntimeMetrics};

/// Service exposing `GET /metrics` from in-process host runtime telemetry.
#[derive(Debug, Default, Clone, Copy)]
pub struct MetricsExportService;

impl MetricsExportService {
    pub fn new() -> Self {
        Self
    }

    pub fn render_prometheus_metrics(&self, runtime: Option<&HostRuntimeMetrics>) -> String {
        render_prometheus_metrics(runtime)
    }
}
