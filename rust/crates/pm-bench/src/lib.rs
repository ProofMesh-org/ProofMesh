//! Black-box read-path load & parity tooling for the phase-one hot routes (#317).
//!
//! The crate only speaks HTTP to a running ProofMesh Host: it links no internal
//! layer and no database driver. `read_load` drives concurrent GETs against the
//! six phase-one read routes and reports qps / p50 / p95 / p99 per route; the
//! parity harness (next slice) reuses the route table and response-shape checks
//! pinned by `scripts/check_host_contract.py` (#326).
//!
//! @author 署名：406464 — 大肥鱼 @ DeepSeek Harness

pub mod parity;

/// One phase-one read route as pinned by the #326 contract suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSpec {
    /// Request path, query included where the contract fixes one.
    pub path: &'static str,
    /// Whether the contract serves this route to anonymous callers.
    pub public: bool,
}

/// The six phase-one hot read routes (#312 Phase 1); contract source:
/// `scripts/check_host_contract.py`.
pub const READ_ROUTES: &[RouteSpec] = &[
    RouteSpec {
        path: "/api/health",
        public: false,
    },
    RouteSpec {
        path: "/api/runtime",
        public: true,
    },
    RouteSpec {
        path: "/api/cluster/live?public=1",
        public: true,
    },
    RouteSpec {
        path: "/api/models/tiers",
        public: true,
    },
    RouteSpec {
        path: "/api/site-notices",
        public: true,
    },
    RouteSpec {
        path: "/api/tasks",
        public: false,
    },
];

/// Expected HTTP status for a route given whether a member token is attached.
/// Anonymous callers on an auth route get 401 (contract-pinned); every other
/// combination expects the happy-path 200.
pub fn expected_status(route: RouteSpec, has_token: bool) -> u16 {
    if !route.public && !has_token {
        401
    } else {
        200
    }
}

/// Claim one unit of a shared op budget without underflow.
///
/// Returns `None` once the budget is exhausted. Concurrent callers each
/// receive a distinct decreasing slot value in `0..budget`; the naive
/// `fetch_sub(1) > 0` pattern wraps the counter to `usize::MAX` when the
/// budget lands exactly on zero and sends the remaining workers into an
/// endless loop, so claiming goes through a compare-exchange instead.
pub fn claim_budget(remaining: &std::sync::atomic::AtomicUsize) -> Option<usize> {
    use std::sync::atomic::Ordering;
    let mut current = remaining.load(Ordering::SeqCst);
    loop {
        if current == 0 {
            return None;
        }
        match remaining.compare_exchange_weak(
            current,
            current - 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return Some(current - 1),
            Err(observed) => current = observed,
        }
    }
}

/// Nearest-rank percentile over an ascending slice, same convention as the
/// pm-queue `queue_load` harness so baselines stay comparable.
pub fn percentile(ordered: &[f64], fraction: f64) -> Option<f64> {
    if ordered.is_empty() {
        return None;
    }
    let index = ((ordered.len() - 1) as f64 * fraction).round() as usize;
    Some(ordered[index])
}

/// Per-route load sample accumulated over one run.
#[derive(Debug, Default)]
pub struct RouteStats {
    pub route: &'static str,
    pub requests: usize,
    pub mismatches: usize,
    pub transport_errors: usize,
    pub latencies_ms: Vec<f64>,
}

impl RouteStats {
    pub fn new(route: &'static str) -> Self {
        Self {
            route,
            ..Self::default()
        }
    }

    /// Record one completed request; `status_matched` means the observed HTTP
    /// status equalled the contract expectation and the body parsed as JSON.
    pub fn record(&mut self, latency_ms: f64, status_matched: bool) {
        self.requests += 1;
        if status_matched {
            self.latencies_ms.push(latency_ms);
        } else {
            self.mismatches += 1;
        }
    }

    pub fn record_transport_error(&mut self) {
        self.requests += 1;
        self.transport_errors += 1;
    }

    /// Successful requests per second over the whole run window.
    pub fn qps(&self, elapsed_s: f64) -> f64 {
        if elapsed_s <= 0.0 {
            return 0.0;
        }
        self.latencies_ms.len() as f64 / elapsed_s
    }

    fn sorted_latencies(&self) -> Vec<f64> {
        let mut lat = self.latencies_ms.clone();
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        lat
    }
}

fn fmt_pct(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v:.1}"),
        None => "-".to_string(),
    }
}

/// One aligned report table: per-route ops / ok / mismatch / transport /
/// qps / p50 / p95 / p99 over the elapsed window.
pub fn summarize(stats: &[RouteStats], elapsed_s: f64) -> String {
    let header = format!(
        "{:<28} {:>6} {:>6} {:>10} {:>11} {:>9} {:>8} {:>8} {:>8}",
        "route", "ops", "ok", "mismatch", "transport", "qps", "p50", "p95", "p99"
    );
    let mut lines = vec![header];
    for s in stats {
        let lat = s.sorted_latencies();
        lines.push(format!(
            "{:<28} {:>6} {:>6} {:>10} {:>11} {:>9.2} {:>8} {:>8} {:>8}",
            s.route,
            s.requests,
            s.latencies_ms.len(),
            s.mismatches,
            s.transport_errors,
            s.qps(elapsed_s),
            fmt_pct(percentile(&lat, 0.50)),
            fmt_pct(percentile(&lat, 0.95)),
            fmt_pct(percentile(&lat, 0.99)),
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_budget_never_underflows_or_double_claims() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let remaining = Arc::new(AtomicUsize::new(1000));
        let slots: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let remaining = Arc::clone(&remaining);
            let slots = Arc::clone(&slots);
            handles.push(std::thread::spawn(move || {
                let mut local = Vec::new();
                while let Some(slot) = crate::claim_budget(&remaining) {
                    local.push(slot);
                }
                slots.lock().expect("slots lock").extend(local);
            }));
        }
        for handle in handles {
            handle.join().expect("claim thread");
        }
        let mut got = slots.lock().expect("slots lock").clone();
        got.sort_unstable();
        assert_eq!(got, (0..1000).collect::<Vec<usize>>());
        assert_eq!(remaining.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn percentile_matches_nearest_rank_convention() {
        assert_eq!(percentile(&[], 0.5), None);
        assert_eq!(percentile(&[7.0], 0.95), Some(7.0));
        let ordered = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&ordered, 0.0), Some(1.0));
        assert_eq!(percentile(&ordered, 1.0), Some(4.0));
        // (4-1)*0.5 = 1.5 rounds away from zero to index 2, matching queue_load.
        assert_eq!(percentile(&ordered, 0.5), Some(3.0));
    }

    #[test]
    fn route_table_pins_six_contract_routes() {
        assert_eq!(READ_ROUTES.len(), 6);
        for route in READ_ROUTES {
            match route.path {
                "/api/health" | "/api/tasks" => {
                    assert!(!route.public, "{} must be auth-gated", route.path)
                }
                "/api/runtime"
                | "/api/cluster/live?public=1"
                | "/api/models/tiers"
                | "/api/site-notices" => assert!(route.public, "{} must be public", route.path),
                other => panic!("unexpected route {other}"),
            }
        }
    }

    #[test]
    fn expected_status_follows_contract_auth_split() {
        let health = READ_ROUTES[0];
        assert_eq!(expected_status(health, false), 401);
        assert_eq!(expected_status(health, true), 200);
        let runtime = READ_ROUTES[1];
        assert_eq!(expected_status(runtime, false), 200);
        assert_eq!(expected_status(runtime, true), 200);
    }

    #[test]
    fn stats_separate_ok_mismatch_and_transport() {
        let mut s = RouteStats::new("/api/health");
        s.record(10.0, true);
        s.record(12.0, true);
        s.record(9.0, false);
        s.record_transport_error();
        assert_eq!(s.requests, 4);
        assert_eq!(s.latencies_ms.len(), 2);
        assert_eq!(s.mismatches, 1);
        assert_eq!(s.transport_errors, 1);
        assert_eq!(s.qps(2.0), 1.0);
        assert_eq!(s.qps(0.0), 0.0);
    }

    #[test]
    fn summarize_reports_every_route_and_percentiles() {
        let mut s = RouteStats::new("/api/health");
        for v in [1.0, 2.0, 3.0, 4.0] {
            s.record(v, true);
        }
        let out = summarize(&[s], 1.0);
        assert!(out.contains("/api/health"));
        assert!(out.contains("p50") && out.contains("p95") && out.contains("p99"));
        // 4 ok requests over a 1 s window.
        assert!(out.contains("4.00"));
    }
}
