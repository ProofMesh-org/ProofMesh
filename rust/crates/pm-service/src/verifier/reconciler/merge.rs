use super::*;
use crate::verifier::assembly::{assemble_closure, assemble_task};
use pm_data::PgRepositories;
use std::time::Instant;

use crate::verifier::client::{
    is_valid_verifier_secret, validate_origin, ExternalVerifierConfig, HttpExternalVerifier,
    TrustedVerifierConfig,
};

fn setting(key: &str) -> Result<String, DomainError> {
    std::env::var(format!("PM_CLOSURE_{key}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| DomainError::ServiceUnavailable(format!("missing PM_CLOSURE_{key}")))
}

// Dedicated data-only scope. Never send executable paths or use the L1 queue.
fn closure_client() -> Result<HttpExternalVerifier, DomainError> {
    let url = validate_origin(&setting("URL")?)
        .map_err(|_| DomainError::ServiceUnavailable("invalid closure origin".into()))?;
    let worker_id = setting("WORKER_ID")?;
    let environment_id = setting("ENVIRONMENT")?;
    let receipt_key = setting("RECEIPT_KEY")?;
    let submit_token = setting("SUBMIT_TOKEN")?;
    if !is_valid_verifier_identifier(&worker_id)
        || worker_id == "*"
        || !is_valid_verifier_identifier(&environment_id)
        || !is_valid_verifier_secret(&receipt_key)
        || !is_valid_verifier_secret(&submit_token)
        || receipt_key == submit_token
    {
        return Err(DomainError::ServiceUnavailable(
            "invalid closure trust configuration".into(),
        ));
    }
    HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            worker_id,
            environment_id,
            receipt_key,
            submit_token,
            fallback_receipt_keys: Vec::new(),
            capability: "lean4:closure-v1".into(),
            required_modules: Default::default(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .map_err(DomainError::Internal)
}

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

impl ExternalVerifierBridge<PgRepositories> {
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
        // Closure evidence never substitutes for the independent FULL check.
        let mut scope = module.content_sha256.clone();
        let mut closure_evidence = None;
        if std::env::var("PM_ENABLE_CLOSURE_V1").as_deref() == Ok("1") {
            let api = closure_client()?;
            let (_, closure_env) = api
                .trusted_scope()
                .ok_or_else(|| DomainError::Internal("closure scope missing".into()))?;
            let closure = assemble_closure(
                &task,
                &setting("TOOLCHAIN")?,
                &setting("LAKE_MANIFEST_SHA256")?,
                &setting("PROJECT_REVISION")?,
            )?;
            scope = hex::encode(Sha256::digest(format!(
                "{}:{}:{}",
                module.content_sha256, closure.content_sha256, closure_env
            )));
            let generation = format!("closure-{}-{}", task.merge_version, &scope[..40]);
            let key = format!("closure/{}", task.task_id);
            let attempt = {
                let mut retries = self
                    .merge_retries
                    .lock()
                    .map_err(|_| DomainError::Internal("merge retry state poisoned".into()))?;
                let retry = retries.entry(key.clone()).or_insert_with(|| MergeRetry {
                    generation: generation.clone(),
                    attempt: 1,
                    retry_at: Instant::now(),
                });
                if retry.generation != generation {
                    *retry = MergeRetry {
                        generation: generation.clone(),
                        attempt: 1,
                        retry_at: Instant::now(),
                    };
                }
                if Instant::now() < retry.retry_at {
                    return Ok(());
                }
                retry.attempt
            };
            // The server already retries infrastructure failures. Bound
            // further requests for a persistently broken snapshot. Restart
            // replays retained receipts. Only a new generation changes IDs.
            if attempt > 3 {
                return Ok(());
            }
            let id = format!("{generation}-{attempt}");
            let request = VerifierRequestEnvelope {
                schema_version: 1,
                request_id: id.clone(),
                project_id: contract_identifier("task", &task.task_id),
                bench_id: "lean4-proof".into(),
                manifest_version: "1".into(),
                work_id: contract_identifier("node", &root.id),
                work_version: task.merge_version as u64,
                delivery_id: id,
                capability: "lean4:closure-v1".into(),
                environment_id: closure_env.into(),
                content_sha256: closure.content_sha256,
            };
            match api.poll_trusted_status(&request).await {
                Ok(TrustedJobStatus::Completed {
                    trusted: true,
                    verified: true,
                    ref outcome,
                    failure_class: None,
                    receipt_json,
                }) if outcome == "passed" => {
                    closure_evidence = Some(format!(
                        "{} sha256={} artifacts={} receipt={}",
                        request.request_id,
                        request.content_sha256,
                        receipt_json["detail"],
                        hex::encode(Sha256::digest(receipt_json.to_string()))
                    ));
                }
                Err(DomainError::NotFound(_)) => {
                    api.enqueue_trusted_lean(&VerifierLeanPayload {
                        request,
                        source: closure.source,
                        signatures: vec![closure.signature],
                        allowed_imports: closure.allowed_imports,
                        target_module: None,
                        allow_sorry: false,
                        submitter_member_id: None,
                    })
                    .await?;
                    self.schedule_merge_retry(
                        &key,
                        &generation,
                        attempt,
                        false,
                        Some(PENDING_POLL_MIN_INTERVAL),
                    )?;
                    return Ok(());
                }
                Ok(TrustedJobStatus::Pending { .. }) => {
                    self.schedule_merge_retry(
                        &key,
                        &generation,
                        attempt,
                        false,
                        Some(PENDING_POLL_MIN_INTERVAL),
                    )?;
                    return Ok(());
                }
                Err(e) => return Err(e),
                Ok(_) => {
                    self.schedule_merge_retry(&key, &generation, attempt, true, None)?;
                    tracing::warn!(task_id=%task.task_id,"closure incomplete; retaining ACTIVE generation");
                    return Ok(());
                }
            }
        }
        let generation = format!("merge-{}-{}-{}", root.seq, task.merge_version, &scope[..32]);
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
        let evidence =
            closure_evidence.map_or_else(|| id.clone(), |c| format!("{id}; internal closure {c}"));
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
            }) if outcome == "passed" => Ok((module.source.as_str(), evidence.as_str())),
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
        self.merge_retries
            .lock()
            .map_err(|_| DomainError::Internal("merge retry state poisoned".into()))?
            .remove(&format!("closure/{}", task.task_id));
        Ok(())
    }
}
