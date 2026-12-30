use super::{
    BackoffTracker, CycleConfig, HostErrorKind, MultiMergeHostApi, ProjectVerifier, TaskRunRecord,
};
use crate::builder::{export_ndjson_to_project, sign_outcome};
use pm_domain::MultiMergePendingTask;
use std::fs;
use std::time::Instant;

pub(super) fn process_one_task(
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
