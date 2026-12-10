//! Concurrent read-path load driver for the six phase-one hot routes (#317).
//!
//! Drives `workers` tasks against a running ProofMesh Host with a shared op
//! budget, cycling the #326 contract route table, and reports per-route
//! qps / p50 / p95 / p99 plus mismatch and transport-error counts. Exits
//! non-zero when any request missed the contract, so CI and the parity
//! harness can gate on it.
//!
//! Usage: `BENCH_BASE_URL=http://127.0.0.1:8000 cargo run -p pm-bench --bin read_load`
//! Env knobs: `BENCH_WORKERS` (default 4), `BENCH_OPS` per route (default 50),
//! `BENCH_MEMBER_TOKEN` (optional; without it auth routes are probed 401-style).
//!
//! @author 署名：406464 — 大肥鱼 @ DeepSeek Harness

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pm_bench::{expected_status, summarize, RouteStats, READ_ROUTES};

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .max(1)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::var("BENCH_BASE_URL").expect("BENCH_BASE_URL required");
    let base = base.trim_end_matches('/').to_string();
    let workers = env_usize("BENCH_WORKERS", 4);
    let ops = env_usize("BENCH_OPS", 50);
    let token = std::env::var("BENCH_MEMBER_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());
    // Per-request timeout: a wedged Host must surface as a transport error in
    // the report, never hang the run.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    let stats: Arc<Mutex<Vec<RouteStats>>> = Arc::new(Mutex::new(
        READ_ROUTES
            .iter()
            .map(|r| RouteStats::new(r.path))
            .collect(),
    ));
    let total = READ_ROUTES.len() * ops;
    let remaining = Arc::new(AtomicUsize::new(total));
    let started = Instant::now();

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let client = client.clone();
        let stats = Arc::clone(&stats);
        let remaining = Arc::clone(&remaining);
        let token = token.clone();
        let base = base.clone();
        handles.push(tokio::spawn(async move {
            while let Some(slot) = pm_bench::claim_budget(&remaining) {
                let index = slot % READ_ROUTES.len();
                let route = READ_ROUTES[index];
                let expect = expected_status(route, token.is_some());
                let url = format!("{base}{}", route.path);
                let mut request = client
                    .get(&url)
                    .header(reqwest::header::ACCEPT, "application/json");
                if let Some(t) = &token {
                    request = request.bearer_auth(t);
                }
                let began = Instant::now();
                match request.send().await {
                    Ok(response) => {
                        let latency = began.elapsed().as_secs_f64() * 1000.0;
                        let status = response.status().as_u16();
                        let mut matched = status == expect;
                        if matched && status == 200 {
                            let is_json = response
                                .headers()
                                .get(reqwest::header::CONTENT_TYPE)
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|v| v.starts_with("application/json"));
                            match response.bytes().await {
                                Ok(body) => {
                                    matched = is_json
                                        && serde_json::from_slice::<serde_json::Value>(&body)
                                            .is_ok()
                                }
                                Err(_) => matched = false,
                            }
                        }
                        let mut guard = stats.lock().expect("stats lock");
                        guard[index].record(latency, matched);
                    }
                    Err(_) => {
                        let mut guard = stats.lock().expect("stats lock");
                        guard[index].record_transport_error();
                    }
                }
            }
        }));
    }
    for handle in handles {
        handle.await?;
    }

    let elapsed = started.elapsed().as_secs_f64();
    let guard = stats.lock().expect("stats lock");
    println!("{}", summarize(&guard, elapsed));
    let failures: usize = guard
        .iter()
        .map(|s| s.mismatches + s.transport_errors)
        .sum();
    if failures > 0 {
        eprintln!("read_load: {failures} request(s) missed the #326 contract");
        std::process::exit(1);
    }
    Ok(())
}
