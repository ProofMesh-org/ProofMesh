use super::*;
use crate::verifier::assembly::{assemble_task, MERGED_PROOF_TOO_LARGE};
use pm_data::MergeTaskRepository;
use std::time::{SystemTime, UNIX_EPOCH};

const PENDING_POLL_MIN_INTERVAL: Duration = Duration::from_secs(1);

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
    ) -> Result<(), DomainError> {
        let Some(task) = self
            .repo
            .advance_merge_task(cursor)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(());
        };
        let module = match assemble_task(&task) {
            Ok(module) => module,
            Err(error) if error.to_string() == MERGED_PROOF_TOO_LARGE => {
                let promoted = self
                    .repo
                    .promote_task_to_multi_file(&task.task_id, task.merge_version)
                    .await
                    .map_err(DataError::into_domain)?;
                tracing::info!(
                    task_id = %task.task_id,
                    merge_version = task.merge_version,
                    promoted,
                    "whole-task assembled source exceeded 2 MiB; promoted to multi_file merge mode"
                );
                return Ok(());
            }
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
        let check_now = fixed_now.unwrap_or_else(now_epoch_seconds);
        let Some(attempt) = self
            .repo
            .prepare_merge_retry(&task.task_id, &generation, check_now)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(());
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
                        return Ok(());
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
                            "same-host merge plan exceeded 2 MiB; promoted to multi_file merge mode"
                        );
                        return Ok(());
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
                ref receipt_json,
                ..
            }) if outcome == "failed" && class == "proof_rejected" => {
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
                return Ok(());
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::{MergeLockGuard, MergeNode, MergeRetryRecord, MergeTask};
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct MemMergeRepo {
        task: Arc<Mutex<Option<MergeTask>>>,
        retries: Arc<Mutex<HashMap<String, MergeRetryRecord>>>,
        finished: Arc<Mutex<Vec<(String, bool)>>>,
        finished_reasons: Arc<Mutex<Vec<Option<String>>>>,
        promoted: Arc<Mutex<Vec<(String, i32)>>>,
    }

    #[async_trait]
    impl MergeTaskRepository for MemMergeRepo {
        async fn try_acquire_merge_lock(&self) -> Result<Option<MergeLockGuard>, DataError> {
            Ok(None)
        }

        async fn next_merge_task(&self, _after: &str) -> Result<Option<MergeTask>, DataError> {
            Ok(self.task.lock().unwrap().clone())
        }

        async fn finish_merge(
            &self,
            task: &MergeTask,
            result: Result<(&str, &str), &str>,
        ) -> Result<bool, DataError> {
            self.finished
                .lock()
                .unwrap()
                .push((task.task_id.clone(), result.is_ok()));
            self.finished_reasons
                .lock()
                .unwrap()
                .push(result.err().map(str::to_owned));
            self.task.lock().unwrap().take();
            self.retries.lock().unwrap().remove(&task.task_id);
            Ok(true)
        }

        async fn prepare_merge_retry(
            &self,
            task_id: &str,
            generation: &str,
            now: f64,
        ) -> Result<Option<u64>, DataError> {
            let mut retries = self.retries.lock().unwrap();
            if let Some(existing) = retries.get(task_id) {
                if existing.generation == generation {
                    if now < existing.retry_at {
                        return Ok(None);
                    }
                    return Ok(Some(existing.attempt));
                }
            }
            retries.insert(
                task_id.to_owned(),
                MergeRetryRecord {
                    task_id: task_id.to_owned(),
                    generation: generation.to_owned(),
                    attempt: 1,
                    retry_at: now,
                    updated_at: now,
                },
            );
            Ok(Some(1))
        }

        async fn schedule_merge_retry(
            &self,
            task_id: &str,
            generation: &str,
            attempt: u64,
            next_attempt: u64,
            retry_at: f64,
            now: f64,
        ) -> Result<(), DataError> {
            let mut retries = self.retries.lock().unwrap();
            if let Some(existing) = retries.get_mut(task_id) {
                if existing.generation == generation && existing.attempt == attempt {
                    existing.attempt = next_attempt;
                    existing.retry_at = retry_at;
                    existing.updated_at = now;
                }
            }
            Ok(())
        }

        async fn clear_merge_retry(&self, task_id: &str) -> Result<(), DataError> {
            self.retries.lock().unwrap().remove(task_id);
            Ok(())
        }

        async fn promote_task_to_multi_file(
            &self,
            task_id: &str,
            merge_version: i32,
        ) -> Result<bool, DataError> {
            self.promoted
                .lock()
                .unwrap()
                .push((task_id.to_owned(), merge_version));
            self.retries.lock().unwrap().remove(task_id);
            self.task.lock().unwrap().take();
            Ok(true)
        }
    }

    struct ScriptedMergeApi {
        polls: Mutex<VecDeque<Result<TrustedJobStatus, DomainError>>>,
        enqueued: Mutex<Vec<String>>,
        polled: Mutex<Vec<String>>,
        enqueue_error: Mutex<Option<DomainError>>,
    }

    #[async_trait]
    impl ExternalVerifierApi for ScriptedMergeApi {
        fn trusted_scope(&self) -> Option<(&str, &str)> {
            Some(("lean4:l1", "lean436"))
        }
        async fn enqueue_trusted_lean(
            &self,
            payload: &VerifierLeanPayload,
        ) -> Result<String, DomainError> {
            if let Some(error) = self.enqueue_error.lock().unwrap().take() {
                return Err(error);
            }
            self.enqueued
                .lock()
                .unwrap()
                .push(payload.request.request_id.clone());
            Ok("enqueued".into())
        }
        async fn enqueue_trusted_request(
            &self,
            _request: &VerifierRequestEnvelope,
        ) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn poll_trusted_status(
            &self,
            request: &VerifierRequestEnvelope,
        ) -> Result<TrustedJobStatus, DomainError> {
            self.polled.lock().unwrap().push(request.request_id.clone());
            self.polls
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted poll")
        }
    }

    fn sample_merge_task(merge_version: i32) -> MergeTask {
        MergeTask {
            task_id: "L-ha-1".into(),
            merge_version,
            module_name: "Conjectures.Erdos.Ha".into(),
            frozen_statement: "True".into(),
            imports: vec![],
            allowed_imports: vec![],
            shared_prelude: String::new(),
            nodes: vec![MergeNode {
                id: "root".into(),
                root: true,
                statement: "True".into(),
                imports: vec![],
                deps: vec![],
                children: vec![],
                body: Some("by trivial".into()),
                helpers: String::new(),
                decomposed: false,
                seq: 1,
            }],
        }
    }

    #[tokio::test]
    async fn merge_retries_persist_across_replica_instances_and_reset_on_new_generation() {
        let repo = MemMergeRepo::default();
        *repo.task.lock().unwrap() = Some(sample_merge_task(1));
        let api = Arc::new(ScriptedMergeApi {
            polls: Mutex::new(VecDeque::from([
                Err(DomainError::NotFound("absent".into())),
                Ok(TrustedJobStatus::Exhausted),
                Ok(TrustedJobStatus::Completed {
                    outcome: "passed".into(),
                    trusted: true,
                    failure_class: None,
                    verified: true,
                    receipt_json: Value::Null,
                }),
            ])),
            enqueued: Mutex::new(vec![]),
            polled: Mutex::new(vec![]),
            enqueue_error: Mutex::new(None),
        });

        let replica_a = ExternalVerifierBridge::new(repo.clone(), api.clone());
        let replica_b = ExternalVerifierBridge::new(repo.clone(), api.clone());

        // Replica A observes 404 -> enqueues attempt 1 and persists 1s backoff at t=100.
        replica_a
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
            .await
            .unwrap();
        assert_eq!(api.enqueued.lock().unwrap().len(), 1);
        assert_eq!(api.polled.lock().unwrap().len(), 1);

        // Replica B polling at t=100.5 is suppressed by persisted retry_at=101.0.
        replica_b
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.5))
            .await
            .unwrap();
        assert_eq!(api.polled.lock().unwrap().len(), 1);

        // Replica B polling at t=101.0 sees Exhausted -> bumps persisted attempt to 2, retry_at=102.0.
        replica_b
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(101.0))
            .await
            .unwrap();
        assert_eq!(api.polled.lock().unwrap().len(), 2);
        assert_eq!(repo.retries.lock().unwrap()["L-ha-1"].attempt, 2);

        // Replica A at t=101.5 is suppressed; bumping merge_version changes generation and resets immediately.
        replica_a
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(101.5))
            .await
            .unwrap();
        assert_eq!(api.polled.lock().unwrap().len(), 2);

        *repo.task.lock().unwrap() = Some(sample_merge_task(2));
        replica_a
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(101.5))
            .await
            .unwrap();
        assert_eq!(api.polled.lock().unwrap().len(), 3);
        assert!(api.polled.lock().unwrap()[2].ends_with("-1"));
        assert_eq!(
            replica_a
                .import_metrics
                .count(ImportPath::SingleFile, ImportProfile::None),
            1
        );
        assert_eq!(
            replica_b
                .import_metrics
                .count(ImportPath::SingleFile, ImportProfile::None),
            0
        );
        assert_eq!(
            *repo.finished.lock().unwrap(),
            vec![("L-ha-1".into(), true)]
        );
        assert!(repo.retries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deterministic_oversized_same_host_enqueue_promotes_to_multi_file() {
        let repo = MemMergeRepo::default();
        *repo.task.lock().unwrap() = Some(sample_merge_task(1));
        let api = Arc::new(ScriptedMergeApi {
            polls: Mutex::new(VecDeque::from([Err(DomainError::NotFound(
                "absent".into(),
            ))])),
            enqueued: Mutex::new(vec![]),
            polled: Mutex::new(vec![]),
            enqueue_error: Mutex::new(Some(DomainError::BadRequest(
                "assembled same-host Lean plan is 2097153 bytes, exceeds 2097152 bytes".into(),
            ))),
        });
        let bridge = ExternalVerifierBridge::new(repo.clone(), api);

        bridge
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
            .await
            .unwrap();

        assert!(repo.finished.lock().unwrap().is_empty());
        assert_eq!(*repo.promoted.lock().unwrap(), vec![("L-ha-1".into(), 1)]);
        assert!(repo.retries.lock().unwrap().is_empty());
        assert!(repo.task.lock().unwrap().is_none());
    }
}
