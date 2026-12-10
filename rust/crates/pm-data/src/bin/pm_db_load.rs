//! Concurrent PostgreSQL 16 `db-load` benchmark binary for `pm-data` (#346).

use pm_data::bench::run_db_load;
use pm_data::{DbLoadConfig, DbLoadWorkload};
use std::env;
use std::process::ExitCode;

const USAGE: &str = "Usage: pm_db_load [--dsn URL] [--schema pm_bench_*] [--workers N] [--ops N] \
    [--max-connections N] [--only claim,submit,heartbeat,cluster_live] [--keep] [--json]";

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<(DbLoadConfig, bool), String> {
    let mut iter = args.into_iter().skip(1);
    let mut dsn = env::var("PROOFMESH_DATABASE_URL").unwrap_or_default();
    let mut schema = None;
    let mut workers: usize = 4;
    let mut ops: usize = 25;
    let mut max_connections: u32 = 16;
    let mut only: Vec<DbLoadWorkload> = Vec::new();
    let mut keep_schema = false;
    let mut json_out = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dsn" => {
                dsn = iter.next().ok_or("missing value for --dsn")?;
            }
            "--schema" => {
                schema = Some(iter.next().ok_or("missing value for --schema")?);
            }
            "--workers" => {
                let v = iter.next().ok_or("missing value for --workers")?;
                workers = v.parse().map_err(|_| format!("invalid --workers: {v}"))?;
            }
            "--ops" => {
                let v = iter.next().ok_or("missing value for --ops")?;
                ops = v.parse().map_err(|_| format!("invalid --ops: {v}"))?;
            }
            "--max-connections" => {
                let v = iter.next().ok_or("missing value for --max-connections")?;
                max_connections = v
                    .parse()
                    .map_err(|_| format!("invalid --max-connections: {v}"))?;
            }
            "--only" => {
                let v = iter.next().ok_or("missing value for --only")?;
                for part in v.split(',') {
                    let w = DbLoadWorkload::parse(part).map_err(|e| e.to_string())?;
                    only.push(w);
                }
            }
            "--keep" => keep_schema = true,
            "--json" => json_out = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if dsn.trim().is_empty() {
        return Err("missing PostgreSQL DSN (pass --dsn or set PROOFMESH_DATABASE_URL)".into());
    }

    let mut config = DbLoadConfig::new(dsn);
    config.schema = schema;
    config.workers = workers;
    config.ops_per_worker = ops;
    config.max_connections = max_connections;
    if !only.is_empty() {
        config.workloads = only;
    }
    config.keep_schema = keep_schema;
    Ok((config, json_out))
}

#[tokio::main]
async fn main() -> ExitCode {
    let (config, json_out) = match parse_args(env::args()) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    match run_db_load(&config).await {
        Ok(report) => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("serialize report")
                );
            } else {
                println!(
                    "pm_db_load schema={} workers={} elapsed={:.3}s pool(size={}, idle={})",
                    report.schema,
                    report.workers,
                    report.elapsed_secs,
                    report.pool.size,
                    report.pool.idle
                );
                for w in &report.workloads {
                    println!(
                        "  {:12} ops={:5} err={:3} qps={:8.1} p50={:6.2}ms p95={:6.2}ms p99={:6.2}ms max={:6.2}ms",
                        w.name, w.ops, w.errors, w.qps, w.p50_ms, w.p95_ms, w.p99_ms, w.max_ms
                    );
                }
            }
            let total_errors: u64 = report.workloads.iter().map(|w| w.errors).sum();
            if total_errors > 0 {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("pm_db_load failed: {err}");
            ExitCode::from(1)
        }
    }
}
