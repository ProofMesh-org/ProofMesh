//! Rust PostgreSQL 16 concurrent `db-load` benchmark harness (#346).
//!
//! Safety invariants:
//! - Target schema MUST begin with `pm_bench_` and be a valid PostgreSQL identifier.
//! - If the target schema already exists, `run_db_load` refuses to run and never
//!   modifies or drops it.
//! - Canonical DDL/triggers are bootstrapped solely via Python `proofmesh.db.ProofMeshDB`
//!   using the shared versioned SQL resources.

use crate::{
    queue_channel_for_schema, ClusterRepository, DataError, PgPoolConfig, PgPoolHandle,
    PgRepositories, VerifierQueueRepository,
};
use pm_domain::{
    ClaimVerificationJobRequest, CompleteVerificationJobRequest, DbLoadReport, PoolOccupancy,
    VerificationTerminalStatus, WorkloadMetrics,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;

/// Required prefix for disposable benchmark schemas.
pub const BENCH_SCHEMA_PREFIX: &str = "pm_bench_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbLoadWorkload {
    Claim,
    Submit,
    Heartbeat,
    ClusterLive,
}

impl DbLoadWorkload {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Submit => "submit",
            Self::Heartbeat => "heartbeat",
            Self::ClusterLive => "cluster_live",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DataError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claim" => Ok(Self::Claim),
            "submit" => Ok(Self::Submit),
            "heartbeat" => Ok(Self::Heartbeat),
            "cluster" | "cluster_live" => Ok(Self::ClusterLive),
            other => Err(DataError::Query(format!(
                "unknown db-load workload: {other}"
            ))),
        }
    }

    pub fn all() -> Vec<Self> {
        vec![
            Self::Claim,
            Self::Submit,
            Self::Heartbeat,
            Self::ClusterLive,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct DbLoadConfig {
    pub dsn: String,
    pub schema: Option<String>,
    pub workers: usize,
    pub ops_per_worker: usize,
    pub max_connections: u32,
    pub workloads: Vec<DbLoadWorkload>,
    pub keep_schema: bool,
    pub repo_root: Option<PathBuf>,
}

impl DbLoadConfig {
    pub fn new(dsn: impl Into<String>) -> Self {
        Self {
            dsn: dsn.into(),
            schema: None,
            workers: 4,
            ops_per_worker: 25,
            max_connections: 16,
            workloads: DbLoadWorkload::all(),
            keep_schema: false,
            repo_root: None,
        }
    }
}

/// Strictly enforce that benchmark schemas live inside the `pm_bench_` namespace
/// and are safe unquoted/quoted PostgreSQL identifiers (max 63 bytes).
pub fn validate_bench_schema_name(schema: &str) -> Result<(), DataError> {
    if !schema.starts_with(BENCH_SCHEMA_PREFIX) || schema.len() <= BENCH_SCHEMA_PREFIX.len() {
        return Err(DataError::Query(format!(
            "benchmark schema must start with '{BENCH_SCHEMA_PREFIX}' followed by a non-empty suffix"
        )));
    }
    let valid_bytes = schema
        .bytes()
        .all(|b| b == b'_' || b.is_ascii_alphanumeric());
    if schema.len() > 63 || !valid_bytes {
        return Err(DataError::Query(
            "invalid PostgreSQL benchmark schema identifier".into(),
        ));
    }
    Ok(())
}

pub fn generate_bench_schema_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{BENCH_SCHEMA_PREFIX}{}_{}",
        std::process::id(),
        nanos % 1_000_000_000_000
    )
}

pub fn compute_percentiles(samples_ms: &mut [f64]) -> (f64, f64, f64, f64) {
    if samples_ms.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    samples_ms.sort_by(f64::total_cmp);
    let pick = |pct: f64| -> f64 {
        let idx = ((pct / 100.0) * (samples_ms.len() - 1) as f64).round() as usize;
        samples_ms[idx.min(samples_ms.len() - 1)]
    };
    (
        pick(50.0),
        pick(95.0),
        pick(99.0),
        *samples_ms.last().unwrap_or(&0.0),
    )
}

fn default_repo_root() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("proofmesh").is_dir() {
            return cwd;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn bootstrap_canonical_schema(
    dsn: &str,
    schema: &str,
    repo_root: Option<&PathBuf>,
) -> Result<(), DataError> {
    const BOOTSTRAP: &str = "
import os, sys
from proofmesh.db import ProofMeshDB
ProofMeshDB(dsn=os.environ['PROOFMESH_DATABASE_URL'], schema=sys.argv[1]).close()
";
    let root = repo_root.cloned().unwrap_or_else(default_repo_root);
    let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = Command::new(python)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PROOFMESH_DATABASE_URL", dsn)
        .arg("-c")
        .arg(BOOTSTRAP)
        .arg(schema)
        .output()
        .map_err(|e| DataError::Unavailable(format!("launch Python schema bootstrapper: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = format!("canonical schema bootstrap failed: {stderr}");
        return Err(DataError::Query(msg));
    }
    Ok(())
}

async fn seed_benchmark_data(
    pool: &PgPoolHandle,
    workers: usize,
    total_jobs: usize,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = pool.begin_read_write().await?;
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('bench_task', 'Bench.Task', 'True', '[]', 'lean')",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('bench_task', 'bench_root', 'OPEN', 'True', '[]')",
    )
    .execute(&mut *tx)
    .await?;

    for idx in 0..workers {
        let worker_id = format!("bench-worker-{idx}");
        sqlx::query(
            "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
             VALUES ($1, 1, 'bench', 'lean', 4, $2)",
        )
        .bind(&worker_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }

    for idx in 0..total_jobs {
        let job_id = format!("bench_job_{idx}");
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at, task_id, node_id)
             VALUES ($1, 'L1', 'lean', 'QUEUED', 'theorem t : True := trivial', $2, 'bench_task', 'bench_root')",
        )
        .bind(&job_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

async fn run_single_workload(
    repo: PgRepositories,
    workload: DbLoadWorkload,
    workers: usize,
    ops_per_worker: usize,
    base_now: f64,
) -> WorkloadMetrics {
    let started = Instant::now();
    let mut set = JoinSet::new();
    for worker_idx in 0..workers {
        let repo = repo.clone();
        set.spawn(async move {
            let worker_id = format!("bench-worker-{worker_idx}");
            let mut latencies = Vec::with_capacity(ops_per_worker);
            let mut errors: BTreeMap<String, u64> = BTreeMap::new();
            for op in 0..ops_per_worker {
                let now = base_now + op as f64 * 0.001;
                let op_start = Instant::now();
                let res: Result<(), DataError> = match workload {
                    DbLoadWorkload::Claim => {
                        let req = ClaimVerificationJobRequest {
                            caller_trusted: true,
                            worker_id: worker_id.clone(),
                            backend: "lean".into(),
                            lease_ttl_seconds: 60.0,
                            now,
                            ..Default::default()
                        };
                        repo.claim_verification_job(&req).await.map(|_| ())
                    }
                    DbLoadWorkload::Submit => {
                        let req = ClaimVerificationJobRequest {
                            caller_trusted: true,
                            worker_id: worker_id.clone(),
                            backend: "lean".into(),
                            lease_ttl_seconds: 60.0,
                            now,
                            ..Default::default()
                        };
                        match repo.claim_verification_job(&req).await {
                            Ok(Some(job)) => {
                                let complete = CompleteVerificationJobRequest {
                                    job_id: job.job_id,
                                    worker_id: worker_id.clone(),
                                    lease_epoch: job.lease_epoch,
                                    terminal_status: VerificationTerminalStatus::Done,
                                    result_json: Some("{\"ok\":true}".into()),
                                    completion_digest: Some("bench".into()),
                                    execution_class: Some("LEAN_DIAG".into()),
                                    retryable: Some(false),
                                    counts_toward_job_outcome: Some(true),
                                    now: now + 0.0005,
                                };
                                repo.complete_verification_job(&complete).await
                            }
                            Ok(None) => Ok(()),
                            Err(err) => Err(err),
                        }
                    }
                    DbLoadWorkload::Heartbeat => repo.touch_worker_heartbeat(&worker_id, now).await,
                    DbLoadWorkload::ClusterLive => {
                        repo.cluster_live_snapshot(now, 300.0).await.map(|_| ())
                    }
                };
                latencies.push(op_start.elapsed().as_secs_f64() * 1000.0);
                if let Err(err) = res {
                    let key = match err {
                        DataError::PoolTimeout(_) => "pool_timeout",
                        DataError::Conflict(_) => "conflict",
                        DataError::Unavailable(_) => "unavailable",
                        DataError::NotFound(_) => "not_found",
                        DataError::Decode(_) => "decode",
                        DataError::Query(_) => "query",
                        DataError::InvalidGitHubSession => "invalid_github_session",
                        DataError::SelfcheckRetired => "selfcheck_retired",
                    };
                    *errors.entry(key.to_string()).or_default() += 1;
                }
            }
            (latencies, errors)
        });
    }

    let mut all_latencies = Vec::with_capacity(workers * ops_per_worker);
    let mut breakdown: BTreeMap<String, u64> = BTreeMap::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((lats, errs)) => {
                all_latencies.extend(lats);
                for (k, v) in errs {
                    *breakdown.entry(k).or_default() += v;
                }
            }
            Err(_) => {
                *breakdown.entry("task_panic".into()).or_default() += 1;
            }
        }
    }

    let elapsed = started.elapsed().as_secs_f64().max(1e-9);
    let ops = all_latencies.len() as u64;
    let errors: u64 = breakdown.values().sum();
    let (p50_ms, p95_ms, p99_ms, max_ms) = compute_percentiles(&mut all_latencies);
    WorkloadMetrics {
        name: workload.as_str().into(),
        ops,
        errors,
        qps: ops as f64 / elapsed,
        p50_ms,
        p95_ms,
        p99_ms,
        max_ms,
        error_breakdown: breakdown,
    }
}

/// Run the concurrent Rust `db-load` benchmark against a fresh `pm_bench_*` schema.
pub async fn run_db_load(config: &DbLoadConfig) -> Result<DbLoadReport, DataError> {
    if config.workers == 0 || config.ops_per_worker == 0 || config.workloads.is_empty() {
        return Err(DataError::Query(
            "workers, ops_per_worker, and workloads must be non-empty".into(),
        ));
    }
    let schema = config
        .schema
        .clone()
        .unwrap_or_else(generate_bench_schema_name);
    validate_bench_schema_name(&schema)?;

    let admin = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 2,
        acquire_timeout: Duration::from_secs(5),
        ..PgPoolConfig::new(&config.dsn)
    })
    .await?;

    let exists: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM information_schema.schemata WHERE schema_name = $1")
            .bind(&schema)
            .fetch_optional(admin.pool())
            .await?;
    if exists.is_some() {
        admin.close().await;
        return Err(DataError::Conflict(format!(
            "benchmark schema '{schema}' already exists; requires a fresh schema it creates and owns"
        )));
    }

    // Create WITHOUT `IF NOT EXISTS` so a concurrent collision fails instead of adopting a schema.
    let create_sql = format!("CREATE SCHEMA \"{schema}\"");
    if let Err(err) = sqlx::query(&create_sql).execute(admin.pool()).await {
        admin.close().await;
        return Err(err.into());
    }

    let run_result = execute_owned_schema(config, &schema).await;

    if !config.keep_schema {
        let drop_sql = format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE");
        let _ = sqlx::query(&drop_sql).execute(admin.pool()).await;
    }
    admin.close().await;
    run_result
}

async fn execute_owned_schema(
    config: &DbLoadConfig,
    schema: &str,
) -> Result<DbLoadReport, DataError> {
    bootstrap_canonical_schema(&config.dsn, schema, config.repo_root.as_ref())?;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: config.max_connections.max(2),
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&config.dsn).with_schema(schema)
    })
    .await?;

    let needs_jobs = config
        .workloads
        .iter()
        .filter(|w| matches!(w, DbLoadWorkload::Claim | DbLoadWorkload::Submit))
        .count();
    let total_jobs = needs_jobs * config.workers * config.ops_per_worker;
    let base_now = 1_700_000_000.0;
    seed_benchmark_data(&pool, config.workers, total_jobs, base_now).await?;

    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(schema)));
    let started = Instant::now();
    let mut workloads = Vec::with_capacity(config.workloads.len());
    for &workload in &config.workloads {
        let metrics = run_single_workload(
            repo.clone(),
            workload,
            config.workers,
            config.ops_per_worker,
            base_now,
        )
        .await;
        workloads.push(metrics);
    }
    let elapsed_secs = started.elapsed().as_secs_f64();
    let occupancy = PoolOccupancy {
        size: pool.pool().size(),
        idle: pool.pool().num_idle(),
    };
    pool.close().await;

    Ok(DbLoadReport {
        schema: schema.to_string(),
        workers: config.workers,
        elapsed_secs,
        pool: occupancy,
        workloads,
    })
}
