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
            version: 1,
            lease_epoch: 1,
            verification_run: Some(1),
        }],
    }
}

#[tokio::test]
async fn closure_restart_replays_only_three_ids_and_recovers_on_new_snapshot() {
    let payload = VerifierLeanPayload {
        request: VerifierRequestEnvelope {
            schema_version: 1,
            request_id: "full".into(),
            project_id: "task".into(),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: "root".into(),
            work_version: 1,
            delivery_id: "full".into(),
            capability: "lean4:closure-v1".into(),
            environment_id: "lean436".into(),
            content_sha256: "a".repeat(64),
        },
        source: "{}".into(),
        signatures: vec![],
        allowed_imports: Default::default(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let api = ScriptedMergeApi {
        polls: Mutex::new(VecDeque::from([
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Completed {
                outcome: "passed".into(),
                trusted: false,
                verified: false,
                failure_class: None,
                receipt_json: Value::Null,
            }),
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Exhausted),
            Err(DomainError::NotFound("fresh generation".into())),
            Ok(TrustedJobStatus::Pending {
                state: "queued".into(),
            }),
        ])),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    };
    for _ in 0..2 {
        assert!(matches!(
            poll_closure(&api, payload.clone(), "old").await.unwrap(),
            ClosureStatus::Exhausted
        ));
    }
    assert_eq!(
        *api.polled.lock().unwrap(),
        ["old-1", "old-2", "old-3", "old-1", "old-2", "old-3"]
    );
    assert!(api.enqueued.lock().unwrap().is_empty());
    assert!(matches!(
        poll_closure(&api, payload.clone(), "new").await.unwrap(),
        ClosureStatus::Enqueued
    ));
    assert!(matches!(
        poll_closure(&api, payload, "new").await.unwrap(),
        ClosureStatus::Pending
    ));
    assert_eq!(*api.enqueued.lock().unwrap(), ["new-1"]);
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
    let early = replica_b
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.5))
        .await
        .unwrap();
    assert_eq!(early, MergeSweep::Idle);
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

#[path = "fallback_tests.rs"]
mod fallback_tests;
