//! Per-task error-isolated cycle coordinator and backoff tracker for
//! `pm-lake-merge run-once` / `daemon` (prevents head-of-line blocking).

use super::builder::{
    export_ndjson_to_project, sign_outcome, verify_exported_project, ExportOptions, VerifyOptions,
    VerifyOutcome,
};
use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DETERMINISTIC_BASE_BACKOFF_SECS: u64 = 600;
const DETERMINISTIC_MAX_BACKOFF_SECS: u64 = 3600;
const RETRYABLE_BASE_BACKOFF_SECS: u64 = 30;
const RETRYABLE_MAX_BACKOFF_SECS: u64 = 600;
const STALE_CONFLICT_BACKOFF_SECS: u64 = 5;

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

#[derive(Debug, Clone)]
struct BackoffEntry {
    merge_version: i32,
    attempts: u32,
    deterministic: bool,
    retry_at: Instant,
    last_error: String,
}

/// Per-`(task_id, merge_version)` cooldown tracker. Automatically resets if a
/// task's `merge_version` advances (e.g. after replanning) or leaves the queue.
#[derive(Debug, Default)]
pub struct BackoffTracker {
    entries: BTreeMap<String, BackoffEntry>,
}

impl BackoffTracker {
    pub fn prune_absent(&mut self, pending: &[MultiMergePendingTask]) {
        let active: BTreeSet<&str> = pending.iter().map(|t| t.task_id.as_str()).collect();
        self.entries.retain(|id, _| active.contains(id.as_str()));
    }

    pub fn cooldown_remaining(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
    ) -> Option<(Duration, String)> {
        let entry = self.entries.get(task_id)?;
        if entry.merge_version != merge_version {
            // Replan bumped merge_version — retry immediately.
            self.entries.remove(task_id);
            return None;
        }
        if now < entry.retry_at {
            Some((
                entry.retry_at.saturating_duration_since(now),
                entry.last_error.clone(),
            ))
        } else {
            None
        }
    }

    pub fn clear(&mut self, task_id: &str) {
        self.entries.remove(task_id);
    }

    pub fn record_deterministic(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
        error: String,
    ) -> Duration {
        let attempts = self.next_attempts(task_id, merge_version, true);
        let shift = attempts.saturating_sub(1).min(4);
        let secs = (DETERMINISTIC_BASE_BACKOFF_SECS.saturating_mul(1u64 << shift))
            .min(DETERMINISTIC_MAX_BACKOFF_SECS);
        let delay = Duration::from_secs(secs);
        self.entries.insert(
            task_id.to_owned(),
            BackoffEntry {
                merge_version,
                attempts,
                deterministic: true,
                retry_at: now + delay,
                last_error: error,
            },
        );
        delay
    }

    pub fn record_retryable(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
        is_stale_conflict: bool,
        error: String,
    ) -> Duration {
        let attempts = self.next_attempts(task_id, merge_version, false);
        let secs = if is_stale_conflict {
            STALE_CONFLICT_BACKOFF_SECS
        } else {
            let shift = attempts.saturating_sub(1).min(6);
            (RETRYABLE_BASE_BACKOFF_SECS.saturating_mul(1u64 << shift))
                .min(RETRYABLE_MAX_BACKOFF_SECS)
        };
        let delay = Duration::from_secs(secs);
        self.entries.insert(
            task_id.to_owned(),
            BackoffEntry {
                merge_version,
                attempts,
                deterministic: false,
                retry_at: now + delay,
                last_error: error,
            },
        );
        delay
    }

    fn next_attempts(&self, task_id: &str, merge_version: i32, deterministic: bool) -> u32 {
        match self.entries.get(task_id) {
            Some(e) if e.merge_version == merge_version && e.deterministic == deterministic => {
                e.attempts.saturating_add(1)
            }
            _ => 1,
        }
    }

    #[cfg(test)]
    pub fn last_error(&self, task_id: &str) -> Option<&str> {
        self.entries.get(task_id).map(|e| e.last_error.as_str())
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

fn process_one_task(
    host: &dyn MultiMergeHostApi,
    verifier: &dyn ProjectVerifier,
    cfg: &CycleConfig<'_>,
    task: &MultiMergePendingTask,
    backoff: &mut BackoffTracker,
    now_fn: &dyn Fn() -> Instant,
) -> TaskRunRecord {
    let scratch = match tempfile::Builder::new()
        .prefix(&format!("mm-{}-v{}-", task.task_id, task.merge_version))
        .tempdir_in(cfg.work_dir)
    {
        Ok(dir) => dir,
        Err(e) => {
            let msg = format!("create scratch dir: {e}");
            let delay = backoff.record_retryable(
                &task.task_id,
                task.merge_version,
                now_fn(),
                false,
                msg.clone(),
            );
            eprintln!(
                "[pm-lake-merge] retryable io error for {} v{}: {msg}",
                task.task_id, task.merge_version
            );
            return TaskRunRecord::RetryableError {
                task_id: task.task_id.clone(),
                merge_version: task.merge_version,
                stage: "scratch",
                error: msg,
                retry_after_secs: delay.as_secs(),
            };
        }
    };
    let ndjson_path = scratch.path().join("export.ndjson");
    let project_dir = scratch.path().join("project");
    // Keep build_dir OUTSIDE project_dir so project_dir is strictly read-only in sandbox.
    let build_dir = scratch.path().join("build");

    eprintln!(
        "[pm-lake-merge] exporting {} v{} ({} nodes, ~{} bytes)",
        task.task_id, task.merge_version, task.node_count, task.estimated_bytes
    );
    if let Err(err) =
        host.download_export_ndjson(&task.task_id, Some(task.merge_version), &ndjson_path)
    {
        let is_conflict = err.kind == HostErrorKind::Conflict;
        let delay = backoff.record_retryable(
            &task.task_id,
            task.merge_version,
            now_fn(),
            is_conflict,
            err.message.clone(),
        );
        eprintln!(
            "[pm-lake-merge] download error for {} v{} (retry in {}s): {}",
            task.task_id,
            task.merge_version,
            delay.as_secs(),
            err.message
        );
        return TaskRunRecord::RetryableError {
            task_id: task.task_id.clone(),
            merge_version: task.merge_version,
            stage: "download",
            error: err.message,
            retry_after_secs: delay.as_secs(),
        };
    }

    if let Err(err) = export_ndjson_to_project(&ndjson_path, &project_dir, cfg.export_opts) {
        let delay =
            backoff.record_deterministic(&task.task_id, task.merge_version, now_fn(), err.clone());
        eprintln!(
            "[pm-lake-merge] deterministic export/assembly error for {} v{} (cooldown {}s): {err}",
            task.task_id,
            task.merge_version,
            delay.as_secs()
        );
        return TaskRunRecord::DeterministicExportError {
            task_id: task.task_id.clone(),
            merge_version: task.merge_version,
            error: err,
            retry_after_secs: delay.as_secs(),
        };
    }
    let _ = fs::remove_file(&ndjson_path);

    let outcome = match verifier.verify_project(&project_dir, &build_dir) {
        Ok(o) => o,
        Err(err) => {
            let delay = backoff.record_retryable(
                &task.task_id,
                task.merge_version,
                now_fn(),
                false,
                err.clone(),
            );
            eprintln!(
                "[pm-lake-merge] verifier error for {} v{} (retry in {}s): {err}",
                task.task_id,
                task.merge_version,
                delay.as_secs()
            );
            return TaskRunRecord::RetryableError {
                task_id: task.task_id.clone(),
                merge_version: task.merge_version,
                stage: "verify",
                error: err,
                retry_after_secs: delay.as_secs(),
            };
        }
    };

    let signed = match sign_outcome(&outcome, cfg.receipt_key) {
        Ok(s) => s,
        Err(err) => {
            let msg = err.to_string();
            let delay = backoff.record_retryable(
                &task.task_id,
                task.merge_version,
                now_fn(),
                false,
                msg.clone(),
            );
            eprintln!(
                "[pm-lake-merge] receipt signing error for {} v{}: {msg}",
                task.task_id, task.merge_version
            );
            return TaskRunRecord::RetryableError {
                task_id: task.task_id.clone(),
                merge_version: task.merge_version,
                stage: "sign",
                error: msg,
                retry_after_secs: delay.as_secs(),
            };
        }
    };

    let settled = match host.settle_task(&task.task_id, &signed) {
        Ok(s) => s,
        Err(err) => {
            let is_conflict = err.kind == HostErrorKind::Conflict;
            let delay = backoff.record_retryable(
                &task.task_id,
                task.merge_version,
                now_fn(),
                is_conflict,
                err.message.clone(),
            );
            eprintln!(
                "[pm-lake-merge] settle error for {} v{} (retry in {}s): {}",
                task.task_id,
                task.merge_version,
                delay.as_secs(),
                err.message
            );
            return TaskRunRecord::RetryableError {
                task_id: task.task_id.clone(),
                merge_version: task.merge_version,
                stage: "settle",
                error: err.message,
                retry_after_secs: delay.as_secs(),
            };
        }
    };

    if outcome.receipt_payload.outcome == "infra_fault" {
        let detail = outcome
            .receipt_payload
            .detail
            .clone()
            .unwrap_or_else(|| "infra_fault".into());
        let delay = backoff.record_retryable(
            &task.task_id,
            task.merge_version,
            now_fn(),
            false,
            detail.clone(),
        );
        return TaskRunRecord::RetryableError {
            task_id: task.task_id.clone(),
            merge_version: task.merge_version,
            stage: "infra_fault",
            error: detail,
            retry_after_secs: delay.as_secs(),
        };
    }

    backoff.clear(&task.task_id);
    if let (Some(arch), true) = (cfg.archive_dir, outcome.receipt_payload.outcome == "passed") {
        let dest = arch.join(format!("{}-v{}", task.task_id, task.merge_version));
        let _ = fs::remove_dir_all(&dest);
        let _ = fs::rename(&project_dir, &dest);
    }

    TaskRunRecord::Settled {
        task_id: task.task_id.clone(),
        merge_version: task.merge_version,
        outcome: outcome.receipt_payload.outcome,
        applied: settled.applied,
        elapsed_ms: outcome.receipt_payload.elapsed_ms,
        modules_compiled: outcome.modules_compiled,
        modules_cached: outcome.modules_cached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::{
        MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode,
        MultiMergeReceiptPayload,
    };
    use pm_service::verifier::assembly::multi_file::MultiFileManifestSummary;
    use std::sync::Mutex;

    struct FakeHost {
        pending: Mutex<Vec<MultiMergePendingTask>>,
        exports: Mutex<BTreeMap<(String, i32), Result<String, HostError>>>,
        downloads: Mutex<Vec<(String, i32)>>,
        settled: Mutex<Vec<(String, i32, String)>>,
    }

    impl MultiMergeHostApi for FakeHost {
        fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, HostError> {
            Ok(self.pending.lock().unwrap().clone())
        }
        fn download_export_ndjson(
            &self,
            task_id: &str,
            merge_version: Option<i32>,
            dest_path: &Path,
        ) -> Result<u64, HostError> {
            let v = merge_version.unwrap_or(1);
            self.downloads.lock().unwrap().push((task_id.to_owned(), v));
            let res = self
                .exports
                .lock()
                .unwrap()
                .get(&(task_id.to_owned(), v))
                .cloned()
                .unwrap_or_else(|| {
                    Err(HostError::new(HostErrorKind::Transient, "missing fixture"))
                });
            let content = res?;
            fs::write(dest_path, &content)
                .map_err(|e| HostError::new(HostErrorKind::Transient, e.to_string()))?;
            Ok(content.len() as u64)
        }
        fn settle_task(
            &self,
            task_id: &str,
            signed: &SignedMultiMergeReceipt,
        ) -> Result<MultiMergeSettleResponse, HostError> {
            let payload: MultiMergeReceiptPayload = serde_json::from_str(&signed.payload).unwrap();
            self.settled.lock().unwrap().push((
                task_id.to_owned(),
                payload.merge_version,
                payload.outcome.clone(),
            ));
            Ok(MultiMergeSettleResponse {
                ok: true,
                applied: true,
                task_id: task_id.to_owned(),
                merge_version: payload.merge_version,
                status: "PREFLIGHT_PASSED".into(),
                manifest_sha256: payload.manifest_sha256,
            })
        }
    }

    struct PassThroughVerifier;

    impl ProjectVerifier for PassThroughVerifier {
        fn verify_project(
            &self,
            project_dir: &Path,
            _build_dir: &Path,
        ) -> Result<VerifyOutcome, String> {
            let manifest: MultiFileManifestSummary =
                serde_json::from_slice(&fs::read(project_dir.join("manifest.json")).unwrap())
                    .unwrap();
            Ok(VerifyOutcome {
                receipt_payload: MultiMergeReceiptPayload {
                    schema_version: 1,
                    task_id: manifest.task_id,
                    merge_version: manifest.merge_version,
                    module_name: manifest.module_name,
                    frozen_statement_sha256: manifest.frozen_statement_sha256,
                    manifest_sha256: manifest.manifest_sha256,
                    node_count: manifest.node_count,
                    total_source_bytes: manifest.total_source_bytes,
                    outcome: "passed".into(),
                    failure_class: None,
                    axioms: vec!["propext".into()],
                    toolchain: "leanprover/lean4:v4.36.0".into(),
                    baseline_manifest_sha256: "0".repeat(64),
                    worker_id: "test-worker".into(),
                    elapsed_ms: 42,
                    detail: None,
                    artifact_uri: None,
                },
                modules_compiled: 3,
                modules_cached: 0,
                modules_total: 3,
            })
        }
    }

    fn ndjson_for(task_id: &str, merge_version: i32, helpers: &str) -> String {
        let header = MultiMergeExportFrame::Header(MultiMergeExportHeader {
            format_version: 1,
            task_id: task_id.into(),
            merge_version,
            module_name: "Demo.Task".into(),
            frozen_statement: "theorem demo_root : True".into(),
            imports: vec!["Init".into()],
            allowed_imports: vec!["Init".into()],
            shared_prelude: String::new(),
        });
        let node = MultiMergeExportFrame::Node(MultiMergeExportNode {
            id: "root".into(),
            seq: 1,
            root: true,
            statement: "theorem demo_root : True".into(),
            imports: vec!["Init".into()],
            deps: vec![],
            children: vec![],
            body: Some("by trivial".into()),
            helpers: helpers.into(),
            decomposed: false,
        });
        format!(
            "{}\n{}\n",
            serde_json::to_string(&header).unwrap(),
            serde_json::to_string(&node).unwrap()
        )
    }

    fn pending_task(task_id: &str, merge_version: i32) -> MultiMergePendingTask {
        MultiMergePendingTask {
            task_id: task_id.into(),
            module_name: "Demo.Task".into(),
            merge_version,
            status: "ACTIVE".into(),
            node_count: 1,
            estimated_bytes: 256,
        }
    }

    #[test]
    fn first_task_assembly_failure_does_not_block_second_task_and_resets_on_replan() {
        let work = tempfile::tempdir().unwrap();
        let mut exports = BTreeMap::new();
        // Task 1 v1 has forbidden `run_tac` -> deterministic assembly/export failure.
        exports.insert(
            ("L-bad".into(), 1),
            Ok(ndjson_for("L-bad", 1, "run_tac pure ()")),
        );
        // Task 1 v2 (after replan) is fixed.
        exports.insert(
            ("L-bad".into(), 2),
            Ok(ndjson_for(
                "L-bad",
                2,
                "private lemma ok_h : True := trivial",
            )),
        );
        // Task 2 v1 is valid.
        exports.insert(("L-good".into(), 1), Ok(ndjson_for("L-good", 1, "")));

        let host = FakeHost {
            pending: Mutex::new(vec![pending_task("L-bad", 1), pending_task("L-good", 1)]),
            exports: Mutex::new(exports),
            downloads: Mutex::new(Vec::new()),
            settled: Mutex::new(Vec::new()),
        };
        let export_opts = ExportOptions {
            toolchain: "leanprover/lean4:v4.36.0".into(),
            mathlib_rev: None,
        };
        let cfg = CycleConfig {
            work_dir: work.path(),
            archive_dir: None,
            export_opts: &export_opts,
            receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
        };
        let mut backoff = BackoffTracker::default();
        let t0 = Instant::now();

        // Cycle 1: L-bad fails assembly deterministically, L-good STILL settles in the same cycle!
        let r1 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t0).unwrap();
        assert_eq!(r1.deterministic_errors, 1);
        assert_eq!(r1.settled, 1);
        assert_eq!(
            *host.settled.lock().unwrap(),
            vec![("L-good".into(), 1, "passed".into())]
        );
        assert!(backoff.last_error("L-bad").unwrap().contains("run_tac"));

        // Cycle 2 (+10s, inside cooldown): L-bad v1 is skipped without re-downloading.
        *host.pending.lock().unwrap() = vec![pending_task("L-bad", 1)];
        let downloads_before = host.downloads.lock().unwrap().len();
        let t2 = t0 + Duration::from_secs(10);
        let r2 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t2).unwrap();
        assert_eq!(r2.skipped_backoff, 1);
        assert_eq!(host.downloads.lock().unwrap().len(), downloads_before);

        // Cycle 3 (+11s, after replan bumps L-bad to v2): cooldown resets immediately and settles!
        *host.pending.lock().unwrap() = vec![pending_task("L-bad", 2)];
        let t3 = t0 + Duration::from_secs(11);
        let r3 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t3).unwrap();
        assert_eq!(r3.settled, 1);
        assert_eq!(r3.deterministic_errors, 0);
        assert_eq!(
            *host.settled.lock().unwrap(),
            vec![
                ("L-good".into(), 1, "passed".into()),
                ("L-bad".into(), 2, "passed".into()),
            ]
        );
    }

    #[test]
    fn transient_download_and_stale_conflict_errors_rate_limit_and_continue_queue() {
        let work = tempfile::tempdir().unwrap();
        let mut exports = BTreeMap::new();
        exports.insert(
            ("L-stale".into(), 1),
            Err(HostError::new(
                HostErrorKind::Conflict,
                "409 stale merge_version",
            )),
        );
        exports.insert(
            ("L-net".into(), 1),
            Err(HostError::new(HostErrorKind::Transient, "502 bad gateway")),
        );
        exports.insert(("L-ok".into(), 1), Ok(ndjson_for("L-ok", 1, "")));

        let host = FakeHost {
            pending: Mutex::new(vec![
                pending_task("L-stale", 1),
                pending_task("L-net", 1),
                pending_task("L-ok", 1),
            ]),
            exports: Mutex::new(exports),
            downloads: Mutex::new(Vec::new()),
            settled: Mutex::new(Vec::new()),
        };
        let export_opts = ExportOptions {
            toolchain: "leanprover/lean4:v4.36.0".into(),
            mathlib_rev: None,
        };
        let cfg = CycleConfig {
            work_dir: work.path(),
            archive_dir: None,
            export_opts: &export_opts,
            receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
        };
        let mut backoff = BackoffTracker::default();
        let t0 = Instant::now();

        let report = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t0).unwrap();
        assert_eq!(report.retryable_errors, 2);
        assert_eq!(report.settled, 1);
        assert_eq!(
            *host.settled.lock().unwrap(),
            vec![("L-ok".into(), 1, "passed".into())]
        );
    }

    #[test]
    fn cooldown_uses_monotonic_clock_at_failure_time_not_cycle_start() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct SlowVerifier<'a> {
            elapsed_secs: &'a AtomicU64,
        }
        impl ProjectVerifier for SlowVerifier<'_> {
            fn verify_project(
                &self,
                project_dir: &Path,
                build_dir: &Path,
            ) -> Result<VerifyOutcome, String> {
                // Simulate a 120s compile on the first task before the second task fails.
                self.elapsed_secs.fetch_add(120, Ordering::SeqCst);
                PassThroughVerifier.verify_project(project_dir, build_dir)
            }
        }

        let work = tempfile::tempdir().unwrap();
        let mut exports = BTreeMap::new();
        exports.insert(("L-slow".into(), 1), Ok(ndjson_for("L-slow", 1, "")));
        exports.insert(
            ("L-fail-after".into(), 1),
            Err(HostError::new(HostErrorKind::Transient, "503 unavailable")),
        );
        let host = FakeHost {
            pending: Mutex::new(vec![
                pending_task("L-slow", 1),
                pending_task("L-fail-after", 1),
            ]),
            exports: Mutex::new(exports),
            downloads: Mutex::new(Vec::new()),
            settled: Mutex::new(Vec::new()),
        };
        let export_opts = ExportOptions {
            toolchain: "leanprover/lean4:v4.36.0".into(),
            mathlib_rev: None,
        };
        let cfg = CycleConfig {
            work_dir: work.path(),
            archive_dir: None,
            export_opts: &export_opts,
            receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
        };
        let mut backoff = BackoffTracker::default();
        let base = Instant::now();
        let elapsed_secs = AtomicU64::new(0);
        let now_fn = || base + Duration::from_secs(elapsed_secs.load(Ordering::SeqCst));

        let r1 = run_cycle(
            &host,
            &SlowVerifier {
                elapsed_secs: &elapsed_secs,
            },
            &cfg,
            &mut backoff,
            &now_fn,
        )
        .unwrap();
        assert_eq!(r1.settled, 1);
        assert_eq!(r1.retryable_errors, 1);

        // At t0 + 140s (20s after L-fail-after failed at t0 + 120s), its 30s
        // cooldown MUST still have ~10s remaining (would have expired at t0+30s
        // if computed from cycle start t0!).
        let rem = backoff
            .cooldown_remaining("L-fail-after", 1, base + Duration::from_secs(140))
            .expect("cooldown must be measured from failure time t0+120s");
        assert_eq!(rem.0.as_secs(), 10);
    }
}
