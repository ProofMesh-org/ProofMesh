use super::*;
use crate::verifier::assembly::assemble_task;
use pm_data::MergeTaskRepository;
use std::time::Instant;

const PENDING_POLL_MIN_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct MergeRetry {
    generation: String,
    attempt: u64,
    retry_at: Instant,
}

impl MergeRetry {
    fn backoff(&self) -> Duration {
        Duration::from_secs(1_u64 << self.attempt.saturating_sub(1).min(6))
            .min(Duration::from_secs(60))
    }
}

impl<R: MergeTaskRepository> ExternalVerifierBridge<R> {
    fn schedule_merge_retry(
        &self,
        task_id: &str,
        generation: &str,
        attempt: u64,
        increment_attempt: bool,
        delay: Option<Duration>,
    ) -> Result<(), DomainError> {
        let mut retries = self
            .merge_retries
            .lock()
            .map_err(|_| DomainError::Internal("merge retry state poisoned".into()))?;
        if let Some(retry) = retries.get_mut(task_id) {
            if retry.generation == generation && retry.attempt == attempt {
                let wait = delay.unwrap_or_else(|| retry.backoff());
                retry.retry_at = Instant::now() + wait;
                if increment_attempt {
                    retry.attempt = retry.attempt.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    /// Poll before enqueueing, so restarts can recover an acknowledged request
    /// without relying on a live client, a proof lease, or a pending MCP job.
    pub async fn reconcile_merge(&self, cursor: &mut String) -> Result<(), DomainError> {
        let Some((capability, environment)) = self.api.trusted_scope() else {
            return Ok(());
        };
        if !is_lean_l1_capability(capability) {
            return Ok(());
        }
        let Some(lock) = self
            .repo
            .try_acquire_merge_lock()
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(());
        };
        let result = self
            .reconcile_merge_locked(cursor, capability, environment)
            .await;
        lock.release().await;
        result
    }

    async fn reconcile_merge_locked(
        &self,
        cursor: &mut String,
        capability: &str,
        environment: &str,
    ) -> Result<(), DomainError> {
        let Some(task) = self
            .repo
            .next_merge_task(cursor)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(());
        };
        cursor.clone_from(&task.task_id);
        let module = match assemble_task(&task) {
            Ok(module) => module,
            Err(error) => {
                self.repo
                    .finish_merge(&task, Err(&error.to_string()))
                    .await
                    .map_err(DataError::into_domain)?;
                return Ok(());
            }
        };
        let root = task
            .nodes
            .iter()
            .find(|n| n.root)
            .expect("validated by assemble_task");
        let generation = format!(
            "merge-{}-{}-{}",
            root.seq,
            task.merge_version,
            &module.content_sha256[..32]
        );
        let attempt = {
            let mut retries = self
                .merge_retries
                .lock()
                .map_err(|_| DomainError::Internal("merge retry state poisoned".into()))?;
            let now = Instant::now();
            let retry = retries
                .entry(task.task_id.clone())
                .or_insert_with(|| MergeRetry {
                    generation: generation.clone(),
                    attempt: 1,
                    retry_at: now,
                });
            if retry.generation != generation {
                *retry = MergeRetry {
                    generation: generation.clone(),
                    attempt: 1,
                    retry_at: now,
                };
            }
            if now < retry.retry_at {
                return Ok(());
            }
            retry.attempt
        };
        let id = format!("{generation}-{attempt}");
        let request = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: id.clone(),
            project_id: contract_identifier("task", &task.task_id),
            bench_id: "lean4-proof".into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &root.id),
            work_version: task.merge_version as u64,
            delivery_id: id.clone(),
            capability: capability.into(),
            environment_id: environment.into(),
            content_sha256: module.content_sha256.clone(),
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
                self.api.enqueue_trusted_lean(&payload).await?;
                self.schedule_merge_retry(
                    &task.task_id,
                    &generation,
                    attempt,
                    false,
                    Some(PENDING_POLL_MIN_INTERVAL),
                )?;
                return Ok(());
            }
            Err(err) => {
                self.schedule_merge_retry(&task.task_id, &generation, attempt, false, None)?;
                return Err(err);
            }
            Ok(TrustedJobStatus::Pending { .. }) => {
                self.schedule_merge_retry(
                    &task.task_id,
                    &generation,
                    attempt,
                    false,
                    Some(PENDING_POLL_MIN_INTERVAL),
                )?;
                return Ok(());
            }
            Ok(TrustedJobStatus::Completed {
                trusted: true,
                verified: true,
                ref outcome,
                failure_class: None,
                ..
            }) if outcome == "passed" => Ok((module.source.as_str(), id.as_str())),
            Ok(TrustedJobStatus::Completed {
                trusted: true,
                verified: false,
                ref outcome,
                failure_class: Some(ref class),
                ..
            }) if outcome == "failed" && class == "proof_rejected" => {
                Err("trusted verifier rejected the merged Lean module")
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
                self.schedule_merge_retry(&task.task_id, &generation, attempt, true, None)?;
                tracing::warn!(task_id=%task.task_id,request_id=%id,%outcome,?failure_class,"whole-task preflight deferred; task remains ACTIVE");
                return Ok(());
            }
        };
        let applied = self
            .repo
            .finish_merge(&task, result)
            .await
            .map_err(DataError::into_domain)?;
        tracing::info!(task_id=%task.task_id,request_id=%id,applied,passed=result.is_ok(),"whole-task Lean preflight");
        self.merge_retries
            .lock()
            .map_err(|_| DomainError::Internal("merge retry state poisoned".into()))?
            .remove(&task.task_id);
        Ok(())
    }
}
