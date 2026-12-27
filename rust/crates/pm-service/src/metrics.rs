//! Lightweight Prometheus metrics exporter after built-in Verifier retirement
//! (migration 0026 / #985 / #1018).

mod lean_imports;
pub use lean_imports::LeanImportMetrics;
pub(crate) use lean_imports::{ImportPath, ImportProfile};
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
