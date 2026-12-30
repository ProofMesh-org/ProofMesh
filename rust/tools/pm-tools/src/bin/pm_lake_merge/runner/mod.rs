//! Per-task error-isolated cycle coordinator and backoff tracker for
//! `pm-lake-merge run-once` / `daemon` (prevents head-of-line blocking).

mod backoff;
mod task;
#[cfg(test)]
mod tests;

use super::builder::{verify_exported_project, ExportOptions, VerifyOptions, VerifyOutcome};
pub use backoff::BackoffTracker;
use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;
use task::process_one_task;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostErrorKind {
    /// HTTP 409 (e.g. task `merge_version` moved concurrently).
    Conflict,
    /// Non-409 4xx response.
    ClientError,
    /// Network, timeout, 429, or 5xx transient error.
    Transient,
}

#[derive(Debug, Clone)]
pub struct HostError {
    pub kind: HostErrorKind,
    pub message: String,
}

impl HostError {
    pub fn new(kind: HostErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Host API boundary mocked in unit tests to verify per-task error isolation.
pub trait MultiMergeHostApi {
    fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, HostError>;
    fn download_export_ndjson(
        &self,
        task_id: &str,
        merge_version: Option<i32>,
        dest_path: &Path,
    ) -> Result<u64, HostError>;
    fn settle_task(
        &self,
        task_id: &str,
        signed: &SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, HostError>;
}

/// Compiler boundary mocked in unit tests so queue scheduling tests run fast
/// without invoking Mathlib.
pub trait ProjectVerifier {
    fn verify_project(&self, project_dir: &Path, build_dir: &Path)
        -> Result<VerifyOutcome, String>;
}

pub struct RealProjectVerifier<'a> {
    pub opts: &'a VerifyOptions,
}

impl ProjectVerifier for RealProjectVerifier<'_> {
    fn verify_project(
        &self,
        project_dir: &Path,
        build_dir: &Path,
    ) -> Result<VerifyOutcome, String> {
        let baseline = self.opts.resolve_lean_path(project_dir)?;
        verify_exported_project(project_dir, build_dir, self.opts, &baseline)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskRunRecord {
    SkippedBackoff {
        task_id: String,
        merge_version: i32,
        retry_after_secs: u64,
    },
    Settled {
        task_id: String,
        merge_version: i32,
        outcome: String,
        applied: bool,
        elapsed_ms: u64,
        modules_compiled: usize,
        modules_cached: usize,
    },
    DeterministicExportError {
        task_id: String,
        merge_version: i32,
        error: String,
        retry_after_secs: u64,
    },
    RetryableError {
        task_id: String,
        merge_version: i32,
        stage: &'static str,
        error: String,
        retry_after_secs: u64,
    },
}

#[derive(Debug, Clone, Default)]
pub struct CycleReport {
    pub pending_count: usize,
    pub settled: usize,
    pub skipped_backoff: usize,
    pub deterministic_errors: usize,
    pub retryable_errors: usize,
    pub records: Vec<TaskRunRecord>,
}

pub struct CycleConfig<'a> {
    pub work_dir: &'a Path,
    pub archive_dir: Option<&'a PathBuf>,
    pub export_opts: &'a ExportOptions,
    pub receipt_key: &'a str,
}

/// Processes every pending `multi_file` task with strict per-task error
/// isolation: a failing task records backoff measured from the monotonic clock
/// at failure time (`now_fn()`) and NEVER blocks subsequent tasks.
pub fn run_cycle(
    host: &dyn MultiMergeHostApi,
    verifier: &dyn ProjectVerifier,
    cfg: &CycleConfig<'_>,
    backoff: &mut BackoffTracker,
    now_fn: &dyn Fn() -> Instant,
) -> Result<CycleReport, HostError> {
    let pending = host.list_pending_tasks()?;
    backoff.prune_absent(&pending);
    eprintln!(
        "[pm-lake-merge] found {} pending multi_file task(s)",
        pending.len()
    );

    let mut report = CycleReport {
        pending_count: pending.len(),
        ..Default::default()
    };

    for task in &pending {
        if let Some((remaining, last_err)) =
            backoff.cooldown_remaining(&task.task_id, task.merge_version, now_fn())
        {
            let secs = remaining.as_secs().max(1);
            eprintln!(
                "[pm-lake-merge] skipping {} v{} (cooldown {}s remaining; last error: {last_err})",
                task.task_id, task.merge_version, secs
            );
            report.skipped_backoff += 1;
            report.records.push(TaskRunRecord::SkippedBackoff {
                task_id: task.task_id.clone(),
                merge_version: task.merge_version,
                retry_after_secs: secs,
            });
            continue;
        }

        let record = process_one_task(host, verifier, cfg, task, backoff, now_fn);
        match &record {
            TaskRunRecord::Settled { .. } => report.settled += 1,
            TaskRunRecord::SkippedBackoff { .. } => report.skipped_backoff += 1,
            TaskRunRecord::DeterministicExportError { .. } => report.deterministic_errors += 1,
            TaskRunRecord::RetryableError { .. } => report.retryable_errors += 1,
        }
        if let Ok(line) = serde_json::to_string(&record) {
            println!("{line}");
        }
        report.records.push(record);
    }

    if report.pending_count > 0 {
        eprintln!(
            "[pm-lake-merge] cycle summary: pending={} records={} settled={} skipped={} deterministic_err={} retryable_err={}",
            report.pending_count,
            report.records.len(),
            report.settled,
            report.skipped_backoff,
            report.deterministic_errors,
            report.retryable_errors
        );
    }

    Ok(report)
}
