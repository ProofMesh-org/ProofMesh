mod closure;
mod fallback;

use self::closure::{closure_client, poll_closure, setting, ClosureStatus};
use self::fallback::{is_kernel_memory_rejection, should_promote_on_resource_deferral};
use super::*;
use crate::verifier::assembly::{
    assemble_closure, assemble_task, can_promote_single_file_assembly_error,
};
use pm_data::MergeTaskRepository;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PENDING_POLL_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// A scheduling hint for the next global sweep. The persisted retry deadline
/// still decides whether a particular generation may contact the verifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeSweep {
    Idle,
    Enqueued,
    Pending,
    Applied,
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
}

fn merge_retry_backoff(attempt: u64) -> Duration {
    Duration::from_secs(1_u64 << attempt.saturating_sub(1).min(6)).min(Duration::from_secs(60))
}

impl<R: MergeTaskRepository> ExternalVerifierBridge<R> {
    async fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        increment_attempt: bool,
        delay: Option<Duration>,
        now: f64,
    ) -> Result<(), DomainError> {
        let wait = delay.unwrap_or_else(|| merge_retry_backoff(attempt));
        let next_attempt = if increment_attempt {
            attempt.saturating_add(1)
        } else {
            attempt
        };
        let retry_at = now + wait.as_secs_f64();
        self.repo
            .schedule_merge_retry(task_id, generation, attempt, next_attempt, retry_at, now)
            .await
            .map_err(DataError::into_domain)
    }

    /// Poll before enqueueing, so restarts can recover an acknowledged request
    /// without relying on a live client, a proof lease, or a pending MCP job.
    pub async fn reconcile_merge(&self, cursor: &mut String) -> Result<MergeSweep, DomainError> {
        let Some((capability, environment)) = self.api.trusted_scope() else {
            return Ok(MergeSweep::Idle);
        };
        if !is_lean_l1_capability(capability) {
            return Ok(MergeSweep::Idle);
        }
        let Some(lock) = self
            .repo
            .try_acquire_merge_lock()
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(MergeSweep::Idle);
        };
        let result = self
            .reconcile_merge_locked(cursor, capability, environment, None)
            .await;
        lock.release().await;
        result
    }

    async fn reconcile_merge_locked(
        &self,
        cursor: &mut String,
        capability: &str,
        environment: &str,
        fixed_now: Option<f64>,
    ) -> Result<MergeSweep, DomainError> {
        let Some(task) = self
            .repo
            .advance_merge_task(cursor)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(MergeSweep::Idle);
        };
        let module = match assemble_task(&task) {
            Ok(module) => module,
            Err(error) if can_promote_single_file_assembly_error(&task, &error) => {
                let promoted = self
                    .repo
                    .promote_task_to_multi_file(&task.task_id, task.merge_version)
                    .await
                    .map_err(DataError::into_domain)?;
                tracing::info!(
                    task_id = %task.task_id,
                    merge_version = task.merge_version,
                    promoted,
                    %error,
                    "single-file merge assembly requires multi-file isolation; evaluated multi_file promotion"
                );
                return Ok(MergeSweep::Idle);
            }
            Err(error) => {
                self.repo
                    .finish_merge(&task, Err(&error.to_string()))
                    .await
                    .map_err(DataError::into_domain)?;
                return Ok(MergeSweep::Idle);
            }
        };
        let root = task
            .nodes
            .iter()
            .find(|n| n.root)
            .expect("validated by assemble_task");
        let mut scope = module.content_sha256.clone();
        let closure = if std::env::var("PM_ENABLE_CLOSURE_V1").as_deref() == Ok("1") {
            let api = closure_client()?;
            let (_, closure_env) = api
                .trusted_scope()
                .ok_or_else(|| DomainError::Internal("closure scope missing".into()))?;
            let plan = assemble_closure(
                &task,
                &setting("TOOLCHAIN")?,
                &setting("LAKE_MANIFEST_SHA256")?,
                &setting("PROJECT_REVISION")?,
            )?;
            scope = hex::encode(Sha256::digest(format!(
                "{}:{}:{}",
                module.content_sha256, plan.content_sha256, closure_env
            )));
            let env = closure_env.to_owned();
            Some((api, plan, env))
        } else {
            None
        };
        let generation = format!("merge-{}-{}-{}", root.seq, task.merge_version, &scope[..32]);
        let check_now = fixed_now.unwrap_or_else(now_epoch_seconds);
        let Some(attempt) = self
            .repo
            .prepare_merge_retry(&task.task_id, &generation, check_now)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(MergeSweep::Idle);
        };
        let id = format!("{generation}-{attempt}");
        let request = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: id.clone(),
            project_id: contract_identifier("task", &task.task_id),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &root.id),
            work_version: task.merge_version as u64,
            delivery_id: id.clone(),
            capability: capability.into(),
            environment_id: environment.into(),
            content_sha256: module.content_sha256.clone(),
        };
        let evidence = if let Some((api, plan, env)) = closure {
            let payload = VerifierLeanPayload {
                request: VerifierRequestEnvelope {
                    capability: "lean4:closure-v1".into(),
                    environment_id: env,
                    content_sha256: plan.content_sha256,
                    ..request.clone()
                },
                source: plan.source,
                signatures: vec![plan.signature],
                allowed_imports: plan.allowed_imports,
                target_module: None,
                allow_sorry: false,
                submitter_member_id: None,
            };
            let closure_id = format!("closure-{}-{}", task.merge_version, &scope[..40]);
            match poll_closure(&api, payload, &closure_id).await {
                Ok(ClosureStatus::Passed(fact)) => format!("{id}; internal closure {fact}"),
                other => {
                    let (delay, sweep) = match &other {
                        Ok(ClosureStatus::Enqueued) => {
                            (PENDING_POLL_MIN_INTERVAL, MergeSweep::Enqueued)
                        }
                        Ok(ClosureStatus::Pending) => {
                            (PENDING_POLL_MIN_INTERVAL, MergeSweep::Pending)
                        }
                        _ => (Duration::from_secs(60), MergeSweep::Idle),
                    };
                    self.schedule_merge_retry(
                        &task.task_id,
                        &generation,
                        attempt,
                        false,
                        Some(delay),
                        fixed_now.unwrap_or_else(now_epoch_seconds),
                    )
                    .await?;
                    return other.map(|_| sweep);
                }
            }
        } else {
            id.clone()
        };
        let result = match self.api.poll_trusted_status(&request).await {
            Err(DomainError::NotFound(_)) => {
                let payload = VerifierLeanPayload {
                    request,
                    source: module.source,
                    signatures: vec![module.signature],
                    allowed_imports: module.allowed_imports,
                    target_module: None,
                    allow_sorry: false,
                    submitter_member_id: None,
                };
                self.import_metrics.record(
                    ImportPath::SingleFile,
                    ImportProfile::classify(&module.effective_imports),
                );
                match self.api.enqueue_trusted_lean(&payload).await {
                    Ok(_) => {
                        self.schedule_merge_retry(
                            &task.task_id,
                            &generation,
                            attempt,
                            false,
                            Some(PENDING_POLL_MIN_INTERVAL),
                            fixed_now.unwrap_or_else(now_epoch_seconds),
                        )
                        .await?;
                        return Ok(MergeSweep::Enqueued);
                    }
                    Err(error) if is_same_host_plan_size_rejection(&error) => {
                        let promoted = self
                            .repo
                            .promote_task_to_multi_file(&task.task_id, task.merge_version)
                            .await
                            .map_err(DataError::into_domain)?;
                        tracing::info!(
                            task_id = %task.task_id,
                            merge_version = task.merge_version,
                            promoted,
                            %error,
                            "same-host merge plan exceeded 2 MiB; evaluated multi_file promotion"
                        );
                        return Ok(MergeSweep::Idle);
                    }
                    Err(error) => {
                        self.schedule_merge_retry(
                            &task.task_id,
                            &generation,
                            attempt,
                            false,
                            None,
                            fixed_now.unwrap_or_else(now_epoch_seconds),
                        )
                        .await?;
                        return Err(error);
                    }
                }
            }
            Err(err) => {
                self.schedule_merge_retry(
                    &task.task_id,
                    &generation,
                    attempt,
                    false,
                    None,
                    fixed_now.unwrap_or_else(now_epoch_seconds),
                )
                .await?;
                return Err(err);
            }
            Ok(TrustedJobStatus::Pending { .. }) => {
                self.schedule_merge_retry(
                    &task.task_id,
                    &generation,
                    attempt,
                    false,
                    Some(PENDING_POLL_MIN_INTERVAL),
                    fixed_now.unwrap_or_else(now_epoch_seconds),
                )
                .await?;
                return Ok(MergeSweep::Pending);
            }
            Ok(TrustedJobStatus::Completed {
                trusted: true,
                verified: true,
                ref outcome,
                failure_class: None,
                ..
            }) if outcome == "passed" => Ok((module.source.as_str(), evidence.as_str())),
            Ok(TrustedJobStatus::Completed {
                trusted: true,
                verified: false,
                ref outcome,
                failure_class: Some(ref class),
                ref receipt_json,
                ..
            }) if outcome == "failed" && class == "proof_rejected" => {
                if is_kernel_memory_rejection(receipt_json) {
                    let promoted = self
                        .repo
                        .promote_task_to_multi_file(&task.task_id, task.merge_version)
                        .await
                        .map_err(DataError::into_domain)?;
                    tracing::info!(
                        task_id = %task.task_id,
                        request_id = %id,
                        merge_version = task.merge_version,
                        promoted,
                        "single-file merge hit Lean kernel memory cap; evaluated multi_file promotion"
                    );
                    return Ok(MergeSweep::Idle);
                }
                let detail = receipt_json
                    .get("detail")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(2000).collect::<String>());
                let err_msg = match detail {
                    Some(d) => format!("trusted verifier rejected the merged Lean module: {d}"),
                    None => "trusted verifier rejected the merged Lean module".to_string(),
                };
                Err(err_msg)
            }
            Ok(status) => {
                let (outcome, failure_class) = match status {
                    TrustedJobStatus::Completed {
                        outcome,
                        failure_class,
                        ..
                    } => (outcome, failure_class),
                    TrustedJobStatus::DraftCompleted {
                        outcome,
                        failure_class,
                        ..
                    } => (outcome, failure_class),
                    _ => ("exhausted".into(), None),
                };
                if should_promote_on_resource_deferral(failure_class.as_deref(), attempt) {
                    let promoted = self
                        .repo
                        .promote_task_to_multi_file(&task.task_id, task.merge_version)
                        .await
                        .map_err(DataError::into_domain)?;
                    tracing::info!(
                        task_id = %task.task_id,
                        request_id = %id,
                        merge_version = task.merge_version,
                        attempt,
                        %outcome,
                        ?failure_class,
                        promoted,
                        "single-file merge hit repeated resource/timeout limits; evaluated multi_file promotion"
                    );
                    return Ok(MergeSweep::Idle);
                }
                self.schedule_merge_retry(
                    &task.task_id,
                    &generation,
                    attempt,
                    true,
                    None,
                    fixed_now.unwrap_or_else(now_epoch_seconds),
                )
                .await?;
                tracing::warn!(task_id=%task.task_id,request_id=%id,%outcome,?failure_class,"whole-task preflight deferred; task remains ACTIVE");
                return Ok(MergeSweep::Idle);
            }
        };
        let merge_outcome = match &result {
            Ok((src, id)) => Ok((*src, *id)),
            Err(msg) => Err(msg.as_str()),
        };
        let applied = self
            .repo
            .finish_merge(&task, merge_outcome)
            .await
            .map_err(DataError::into_domain)?;
        tracing::info!(task_id=%task.task_id,request_id=%id,applied,passed=result.is_ok(),"whole-task Lean preflight");
        Ok(if applied {
            MergeSweep::Applied
        } else {
            MergeSweep::Idle
        })
    }
}

#[cfg(test)]
mod tests;
