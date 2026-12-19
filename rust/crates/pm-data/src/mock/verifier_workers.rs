//! In-memory mock combining `VerifierWorkerRepository`, `VerifierQueueRepository`,
//! and `LeaseReclaimer` for zero-DB unit tests in `pm-service::verifier`.

use crate::{
    mock::{MockQueueRepo, MockQueueState, MockWorkerProfile, MockWorkerSlot},
    DataError, HeartbeatResult, HeartbeatTransition, LeaseReclaimer, MetricsRepository,
    SelfcheckSnapshot, VerificationJobContext, VerifierQueueRepository, VerifierWorkerRepository,
};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct StagedInventory {
    batch_id: String,
    total: u16,
    instance: Option<String>,
    backend: String,
    trusted: bool,
    first_expiry: f64,
    pages: Vec<Vec<u8>>,
    size: usize,
}

fn stage_mock_inventory(
    inventory: &mut BTreeMap<(String, bool), StagedInventory>,
    key: &(String, bool),
    caps: &mut serde_json::Map<String, serde_json::Value>,
    batch: InventoryBatch,
    req: &UpsertWorkerHeartbeat,
    instance: Option<&str>,
) -> Result<Option<String>, DataError> {
    let page = crate::inventory::encode_inventory(caps)?;
    let prior = if batch.index == 0 {
        None
    } else {
        Some(
            inventory
                .get(key)
                .filter(|upload| {
                    upload.batch_id == batch.id
                        && upload.total == batch.total
                        && upload.backend == req.backend
                        && upload.trusted == req.trusted
                        && upload.instance.as_deref() == instance
                        && upload.pages.len() == usize::from(batch.index)
                })
                .ok_or_else(|| {
                    DataError::Conflict("incomplete or superseded verifier inventory batch".into())
                })?,
        )
    };
    let size = prior.map_or(0, |upload| upload.size) + page.len();
    if size > MAX_STAGED_INVENTORY_BYTES {
        return Err(DataError::Conflict(
            "verifier inventory batch exceeds storage limit".into(),
        ));
    }
    if batch.index + 1 < batch.total {
        if batch.index == 0 {
            inventory.insert(
                key.clone(),
                StagedInventory {
                    batch_id: batch.id.clone(),
                    total: batch.total,
                    instance: instance.map(str::to_owned),
                    backend: req.backend.clone(),
                    trusted: req.trusted,
                    first_expiry: req.now + 300.0,
                    pages: vec![],
                    size: 0,
                },
            );
        }
        let upload = inventory.get_mut(key).expect("validated upload");
        upload.pages.push(page);
        upload.size = size;
        return Ok(Some(batch.id));
    }
    let pages = prior
        .into_iter()
        .flat_map(|upload| upload.pages.iter().map(Vec::as_slice))
        .chain(std::iter::once(page.as_slice()));
    crate::inventory::merge_inventory(caps, pages)?;
    Ok(None)
}

#[derive(Debug, Default)]
pub struct MockVerifierWorkerState {
    pub owners: BTreeMap<String, Option<String>>,
    pub workers: BTreeMap<String, WorkerControlRecord>,
    pub member_cooldowns: BTreeMap<String, (Option<f64>, Option<String>)>,
    selfchecks: BTreeMap<String, SelfcheckSnapshot>,
    inventory: BTreeMap<(String, bool), StagedInventory>,
    instances: BTreeMap<String, BTreeMap<String, i32>>,
    pub admissions: BTreeMap<String, WorkerAdmissionGrant>,
    pub health_events: Vec<WorkerHealthEventRecord>,
    pub next_event_id: i64,
    pub metrics: DbMetricsSnapshot,
    pub fault: Option<DataError>,
}

/// Composed Phase 2 in-memory repository for `VerifierService` unit tests.
#[derive(Clone, Default)]
pub struct MockVerifierRepo {
    pub queue: MockQueueRepo,
    worker_state: Arc<Mutex<MockVerifierWorkerState>>,
}

impl MockVerifierRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed_queue(&self, f: impl FnOnce(&mut MockQueueState)) {
        self.queue.seed(f);
    }

    pub fn seed_workers(&self, f: impl FnOnce(&mut MockVerifierWorkerState)) {
        let mut guard = self.worker_state.lock().expect("mock worker lock poisoned");
        f(&mut guard);
    }

    pub fn fail_next_worker_op(&self, err: DataError) {
        self.seed_workers(|s| s.fault = Some(err));
    }

    pub fn fail_next_queue_op(&self, err: DataError) {
        self.queue.fail_next(err);
    }

    fn with_workers<T>(
        &self,
        f: impl FnOnce(&mut MockVerifierWorkerState) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut guard = self
            .worker_state
            .lock()
            .map_err(|_| DataError::Unavailable("mock worker lock poisoned".into()))?;
        if let Some(err) = guard.fault.take() {
            return Err(err);
        }
        f(&mut guard)
    }

    fn sync_worker_profile(&self, worker_id: &str) {
        let profile = self
            .worker_state
            .lock()
            .expect("mock worker lock poisoned")
            .workers
            .get(worker_id)
            .map(|w| MockWorkerProfile {
                backend: w.backend.clone(),
                capabilities_json: w.capabilities_json.clone(),
            });
        if let Some(profile) = profile {
            self.queue.seed(|q| {
                q.worker_profiles.insert(worker_id.to_owned(), profile);
            });
        }
    }

    fn sync_worker_active_jobs(&self, record: &mut WorkerControlRecord) {
        let mut slot_active = None;
        self.queue.seed(|q| {
            slot_active = q.workers.get(&record.worker_id).map(|w| w.active_jobs);
        });
        if let Some(active) = slot_active {
            record.active_jobs = active;
        }
    }

    fn hydrate_member_cooldown(state: &MockVerifierWorkerState, record: &mut WorkerControlRecord) {
        record.member_cooldown_until = record
            .member_id
            .as_ref()
            .and_then(|m| state.member_cooldowns.get(m))
            .and_then(|(until, _)| *until);
    }
}

#[async_trait]
impl VerifierWorkerRepository for MockVerifierRepo {
    async fn check_claim_instance(
        &self,
        worker_id: &str,
        instance: Option<&str>,
    ) -> Result<bool, DataError> {
        self.with_workers(|state| {
            let Some(worker) = state.workers.get(worker_id) else {
                return Ok(false);
            };
            if worker.selfcheck_interval.is_none() {
                return Ok(instance.is_none());
            }
            let caps: serde_json::Value =
                serde_json::from_str(&worker.capabilities_json).unwrap_or_default();
            if caps["selfcheck_instance"].as_str() == instance {
                return Ok(true);
            }
            if instance.is_none()
                || state
                    .instances
                    .get(worker_id)
                    .is_some_and(|instances| instance.is_some_and(|id| instances.contains_key(id)))
            {
                return Err(DataError::SelfcheckRetired);
            }
            Ok(false)
        })
    }

    async fn transition_worker_heartbeat(
        &self,
        req: &UpsertWorkerHeartbeat,
        instance: Option<&str>,
        transition: &(dyn Fn(SelfcheckSnapshot) -> Result<HeartbeatTransition, DataError>
              + Send
              + Sync),
    ) -> Result<HeartbeatResult, DataError> {
        let (mut record, response, published) = self.with_workers(|state| {
            let incumbent = state.workers.get(&req.worker_id).cloned();
            if state
                .owners
                .get(&req.worker_id)
                .is_some_and(|owner| *owner != req.member_id)
                || incumbent
                    .as_ref()
                    .is_some_and(|w| w.member_id != req.member_id)
            {
                return Err(DataError::Conflict(
                    "worker_id registered to another member".into(),
                ));
            }
            let mut record = incumbent.clone().unwrap_or_else(|| WorkerControlRecord {
                worker_id: req.worker_id.clone(),
                member_id: req.member_id.clone(),
                backend: req.backend.clone(),
                worker_version: "unknown".into(),
                capabilities_json: "{}".into(),
                ..Default::default()
            });
            let saved = state.selfchecks.entry(req.worker_id.clone()).or_default();
            let instances = state.instances.entry(req.worker_id.clone()).or_default();
            let mut snapshot = SelfcheckSnapshot {
                interval: record.selfcheck_interval,
                state: record.selfcheck_state_json.clone(),
                challenge: saved.challenge.clone(),
                confirmed: saved.confirmed.clone(),
                current_instance: saved.current_instance.clone(),
                incumbent,
                handoff_challenge: saved.handoff_challenge.clone(),
                known_instance: instance.is_some_and(|id| instances.contains_key(id)),
                published_capabilities_json: None,
            };
            if snapshot.is_retired(instance) {
                let change = transition(snapshot)?;
                Self::hydrate_member_cooldown(state, &mut record);
                return Ok((record, change.response, false));
            }
            let key = (req.worker_id.clone(), instance.is_some());
            state
                .inventory
                .retain(|_, upload| upload.first_expiry > req.now);
            let (mut caps, batch) = crate::inventory::parse_page(&req.capabilities_json)?;
            let requested_digest = caps
                .remove(crate::inventory::INVENTORY_DIGEST_KEY)
                .and_then(|v| v.as_str().map(str::to_owned));
            let paged = batch.is_some() || requested_digest.is_some();
            if let Some(expected_digest) = requested_digest.as_deref() {
                let stored = state
                    .workers
                    .get(&req.worker_id)
                    .map(|w| w.capabilities_json.as_str());
                if !crate::inventory::reuse_inventory(&mut caps, stored, expected_digest) {
                    record.worker_id = req.worker_id.clone();
                    Self::hydrate_member_cooldown(state, &mut record);
                    let mut reply = serde_json::Map::new();
                    reply.insert(
                        crate::inventory::INVENTORY_SYNC_REQUIRED_KEY.into(),
                        serde_json::Value::Bool(true),
                    );
                    return Ok((record, reply, false));
                }
            }
            if let Some(batch) = batch {
                if let Some(id) = stage_mock_inventory(
                    &mut state.inventory,
                    &key,
                    &mut caps,
                    batch,
                    req,
                    instance,
                )? {
                    state
                        .owners
                        .insert(req.worker_id.clone(), req.member_id.clone());
                    state
                        .workers
                        .entry(req.worker_id.clone())
                        .or_insert_with(|| record.clone());
                    Self::hydrate_member_cooldown(state, &mut record);
                    let mut ack = serde_json::Map::new();
                    ack.insert("inventory_batch".into(), serde_json::Value::String(id));
                    return Ok((record, ack, false));
                }
            }
            crate::inventory::stamp_inventory(&mut caps, &req.backend, req.now);
            let inventory_digest = crate::inventory::stamp_digest(&mut caps)?;
            let capabilities_json = serde_json::Value::Object(caps).to_string();
            snapshot.published_capabilities_json = paged.then(|| capabilities_json.clone());
            let mut change = transition(snapshot)?;
            if change.retired {
                Self::hydrate_member_cooldown(state, &mut record);
                return Ok((record, change.response, false));
            }
            state.inventory.remove(&key);
            state
                .owners
                .insert(req.worker_id.clone(), req.member_id.clone());
            let entry = state.workers.entry(req.worker_id.clone()).or_insert(record);
            if let Some(challenge) = change.handoff_challenge {
                saved.handoff_challenge = Some(challenge.to_string());
                let mut out = entry.clone();
                Self::hydrate_member_cooldown(state, &mut out);
                return Ok((out, change.response, false));
            }
            let registering = change.register_instance.is_some();
            if let Some((instance, generation)) = change.register_instance {
                instances.insert(instance.clone(), generation);
                saved.current_instance = Some((instance, generation));
                saved.handoff_challenge = None;
            }
            if let Some(update) = change.update {
                entry.selfcheck_interval = Some(update.interval);
                entry.selfcheck_state_json = Some(update.state.to_string());
                saved.challenge = update.challenge.map(|value| value.to_string());
                saved.confirmed = update.confirmed;
                for event in update.events {
                    state.next_event_id += 1;
                    state.health_events.push(WorkerHealthEventRecord {
                        id: state.next_event_id,
                        worker_id: event.worker_id,
                        at: event.at,
                        event: event.event,
                        payload_json: event.payload_json,
                    });
                }
            }
            entry.trusted = req.trusted;
            entry.backend = req.backend.clone();
            entry.worker_version = req.worker_version.clone();
            entry.max_concurrency = req.max_concurrency;
            entry.memory_tier = req.memory_tier.clone();
            entry.available_memory_bytes = req.available_memory_bytes;
            entry.capabilities_json = capabilities_json;
            if req.hardware.is_some()
                && req.hardware_at.is_some()
                && (registering || req.hardware_at > entry.hardware_at)
            {
                entry.hardware = req.hardware.clone();
                entry.hardware_at = req.hardware_at;
            }
            entry.last_heartbeat_at = req.now;

            if let Some(digest) = inventory_digest {
                change.response.insert(
                    crate::inventory::INVENTORY_DIGEST_KEY.into(),
                    serde_json::Value::String(digest),
                );
            }
            let mut out = entry.clone();
            Self::hydrate_member_cooldown(state, &mut out);
            Ok((out, change.response, true))
        })?;
        if !published {
            return Ok((record, response));
        }

        self.queue.seed(|q| {
            let claimed = |status: &str, worker_id: Option<&str>| {
                status == "CLAIMED" && worker_id == Some(req.worker_id.as_str())
            };
            let active_jobs = q
                .verification_jobs
                .iter()
                .filter(|job| claimed(&job.status, job.worker_id.as_deref()))
                .count()
                + q.certificate_jobs
                    .iter()
                    .filter(|job| claimed(&job.status, job.worker_id.as_deref()))
                    .count()
                + q.module_build_jobs
                    .iter()
                    .filter(|job| claimed(&job.status, job.worker_id.as_deref()))
                    .count();
            q.workers.insert(
                req.worker_id.clone(),
                MockWorkerSlot {
                    max_concurrency: req.max_concurrency,
                    active_jobs: active_jobs as i32,
                    last_heartbeat_at: req.now,
                },
            );
            q.worker_profiles.insert(
                req.worker_id.clone(),
                MockWorkerProfile {
                    backend: record.backend.clone(),
                    capabilities_json: record.capabilities_json.clone(),
                },
            );
        });
        self.sync_worker_active_jobs(&mut record);
        Ok((record, response))
    }

    async fn get_worker(
        &self,
        worker_id: &str,
        _now: f64,
    ) -> Result<Option<WorkerControlRecord>, DataError> {
        let mut found = self.with_workers(|state| {
            Ok(state.workers.get(worker_id).cloned().map(|mut w| {
                Self::hydrate_member_cooldown(state, &mut w);
                w
            }))
        })?;
        if let Some(ref mut record) = found {
            self.sync_worker_active_jobs(record);
        }
        Ok(found)
    }

    async fn list_workers(
        &self,
        backend: Option<&str>,
        _now: f64,
    ) -> Result<Vec<WorkerControlRecord>, DataError> {
        let mut workers = self.with_workers(|state| {
            let mut out: Vec<_> = state
                .workers
                .values()
                .filter(|w| match backend {
                    Some(b) => w.backend == b,
                    None => true,
                })
                .cloned()
                .collect();
            for w in &mut out {
                Self::hydrate_member_cooldown(state, w);
            }
            Ok(out)
        })?;
        for w in &mut workers {
            self.sync_worker_active_jobs(w);
        }
        Ok(workers)
    }

    async fn get_active_admission(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<WorkerAdmissionGrant>, DataError> {
        self.with_workers(|state| {
            Ok(state
                .admissions
                .get(token_hash)
                .filter(|grant| grant.expires_at > now)
                .cloned())
        })
    }

    async fn get_verification_job_context(
        &self,
        job_id: &str,
    ) -> Result<Option<VerificationJobContext>, DataError> {
        let mut found = None;
        self.queue.seed(|q| {
            if let Some(job) = q.verification_jobs.iter().find(|j| j.job_id == job_id) {
                found = Some(VerificationJobContext {
                    kind: job.kind.clone(),
                    backend: job.backend.clone(),
                    memory_tier: job.memory_tier.clone(),
                    attempts: job.attempts,
                    max_attempts: job.max_attempts,
                    replica_count: job.replica_members.len() as i32,
                });
            }
        });
        Ok(found)
    }

    async fn record_worker_outcome_atomic(
        &self,
        update: &RecordWorkerOutcome,
        policy: &HealthPolicyConfig,
    ) -> Result<WorkerControlRecord, DataError> {
        let mut updated = update.clone();
        if update.execution_class == Some(ExecutionClass::EnvFault) {
            let decision = self.with_workers(|state| {
                let Some(worker) = state.workers.get(&update.worker_id) else {
                    return Ok(None);
                };
                let next_streak = worker.env_streak + 1;
                if next_streak < policy.env_streak {
                    return Ok(None);
                }
                let shift = worker.cooldown_level.clamp(0, 16) as u32;
                let multiplier = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
                let duration = policy
                    .cooldown_min_seconds
                    .saturating_mul(multiplier)
                    .clamp(policy.cooldown_min_seconds, policy.cooldown_max_seconds);
                let until = update.now + duration as f64;
                let next_level = worker.cooldown_level.saturating_add(1);
                let reason = "ENV_FAULT_STREAK".to_string();
                let payload = serde_json::json!({
                    "worker_id": worker.worker_id,
                    "at": update.now,
                    "event": "WORKER_AUTO_COOLDOWN",
                    "reason": reason,
                    "cooldown_until": until,
                    "previous_cooldown_until": worker.cooldown_until,
                    "cooldown_level": next_level,
                    "env_streak": next_streak,
                });
                Ok(Some((
                    until,
                    reason,
                    next_level,
                    NewHealthEvent {
                        worker_id: worker.worker_id.clone(),
                        at: update.now,
                        event: "WORKER_AUTO_COOLDOWN".into(),
                        payload_json: payload.to_string(),
                    },
                )))
            })?;
            if let Some((until, reason, level, event)) = decision {
                updated.auto_cooldown_until = Some(until);
                updated.auto_cooldown_reason = Some(reason);
                updated.auto_cooldown_level = Some(level);
                updated.health_event = Some(event);
            }
        }
        self.record_worker_outcome(&updated).await
    }

    async fn record_worker_outcome(
        &self,
        update: &RecordWorkerOutcome,
    ) -> Result<WorkerControlRecord, DataError> {
        let mut record = self.with_workers(|state| {
            let Some(worker) = state.workers.get_mut(&update.worker_id) else {
                return Err(DataError::NotFound(format!("worker {}", update.worker_id)));
            };
            if update.ok {
                worker.jobs_completed += 1;
            }
            match update.execution_class {
                Some(ExecutionClass::LeanDiag) => worker.jobs_failed += 1,
                Some(ExecutionClass::EnvFault) => worker.jobs_failed_env += 1,
                Some(ExecutionClass::ResourceLimit) => worker.jobs_failed_resource += 1,
                Some(ExecutionClass::Transport) => worker.jobs_failed_transport += 1,
                None => {}
            }
            worker.total_compile_ms += update.duration_ms.max(0);
            worker.last_heartbeat_at = update.now;
            if update.execution_class == Some(ExecutionClass::EnvFault) {
                worker.env_streak += 1;
            } else {
                worker.env_streak = 0;
            }

            let normal = update.ok || update.execution_class == Some(ExecutionClass::LeanDiag);
            if normal {
                let effective_cd = worker
                    .cooldown_until
                    .unwrap_or(0.0)
                    .max(worker.manual_cooldown_until.unwrap_or(0.0));
                if effective_cd <= update.now {
                    worker.expired_leases = 0;
                    worker.cooldown_until = None;
                    worker.cooldown_reason = None;
                    worker.cooldown_note = None;
                    worker.cooldown_level = 0;
                }
            }

            if let Some(until) = update.auto_cooldown_until {
                worker.cooldown_until = Some(worker.cooldown_until.unwrap_or(0.0).max(until));
                worker.cooldown_reason = Some(
                    update
                        .auto_cooldown_reason
                        .clone()
                        .unwrap_or_else(|| "ENV_FAULT_STREAK".into()),
                );
                worker.cooldown_level = update.auto_cooldown_level.unwrap_or(1);
                worker.env_streak = 0;
            }

            let out = worker.clone();
            if let Some(ref event) = update.health_event {
                state.next_event_id += 1;
                state.health_events.push(WorkerHealthEventRecord {
                    id: state.next_event_id,
                    worker_id: event.worker_id.clone(),
                    at: event.at,
                    event: event.event.clone(),
                    payload_json: event.payload_json.clone(),
                });
            }
            let mut hydrated = out;
            Self::hydrate_member_cooldown(state, &mut hydrated);
            Ok(hydrated)
        })?;
        self.sync_worker_active_jobs(&mut record);
        Ok(record)
    }

    async fn apply_cooldown(
        &self,
        cmd: &ApplyCooldownCommand,
    ) -> Result<WorkerHealthEventRecord, DataError> {
        self.with_workers(|state| {
            match cmd.scope {
                CooldownScope::Worker => {
                    let Some(worker) = state.workers.get_mut(&cmd.worker_id) else {
                        return Err(DataError::NotFound(format!("worker {}", cmd.worker_id)));
                    };
                    worker.cooldown_until = cmd.until;
                    worker.manual_cooldown_until = cmd.until;
                    worker.cooldown_reason = cmd.until.map(|_| "MANUAL".into());
                    worker.cooldown_note = cmd.until.map(|_| cmd.reason.clone());
                    worker.env_streak = 0;
                    worker.cooldown_level = 0;
                    worker.expired_leases = 0;
                }
                CooldownScope::Member => {
                    let Some(member_id) = cmd.member_id.clone() else {
                        return Err(DataError::Query(
                            "member cooldown requires a member-scoped worker".into(),
                        ));
                    };
                    state
                        .member_cooldowns
                        .insert(member_id, (cmd.until, cmd.until.map(|_| "MANUAL".into())));
                }
            }
            state.next_event_id += 1;
            let event = WorkerHealthEventRecord {
                id: state.next_event_id,
                worker_id: cmd.event.worker_id.clone(),
                at: cmd.event.at,
                event: cmd.event.event.clone(),
                payload_json: cmd.event.payload_json.clone(),
            };
            state.health_events.push(event.clone());
            Ok(event)
        })
    }

    async fn list_health_events(
        &self,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DataError> {
        self.with_workers(|state| {
            let take = limit.max(0) as usize;
            let mut events: Vec<_> = match after_id {
                None => state
                    .health_events
                    .iter()
                    .rev()
                    .take(take)
                    .cloned()
                    .collect(),
                Some(cursor) => state
                    .health_events
                    .iter()
                    .filter(|e| e.id > cursor)
                    .take(take)
                    .cloned()
                    .collect(),
            };
            if after_id.is_some() {
                events.sort_by_key(|e| e.id);
            }
            Ok(events)
        })
    }
}

#[async_trait]
impl VerifierQueueRepository for MockVerifierRepo {
    async fn claim_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        if !self
            .check_claim_instance(&req.worker_id, req.instance_id.as_deref())
            .await?
        {
            return Ok(None);
        }
        self.sync_worker_profile(&req.worker_id);
        self.queue.claim_verification_job(req).await
    }

    async fn find_claimed_verification_job(
        &self,
        worker_id: &str,
        claim_id: &str,
        now: f64,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        self.queue
            .find_claimed_verification_job(worker_id, claim_id, now)
            .await
    }

    async fn heartbeat_verification_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        self.queue.heartbeat_verification_job(req).await
    }

    async fn complete_verification_job(
        &self,
        req: &CompleteVerificationJobRequest,
    ) -> Result<(), DataError> {
        self.queue.complete_verification_job(req).await
    }

    async fn claim_certificate_job(
        &self,
        req: &ClaimCertificateJobRequest,
    ) -> Result<Option<ClaimedCertificateJob>, DataError> {
        if !self
            .check_claim_instance(&req.worker_id, req.instance_id.as_deref())
            .await?
        {
            return Ok(None);
        }
        self.sync_worker_profile(&req.worker_id);
        self.queue.claim_certificate_job(req).await
    }

    async fn heartbeat_certificate_job(
        &self,
        req: &HeartbeatCertificateJobRequest,
    ) -> Result<f64, DataError> {
        self.queue.heartbeat_certificate_job(req).await
    }

    async fn complete_certificate_job(
        &self,
        req: &CompleteCertificateJobRequest,
    ) -> Result<(), DataError> {
        self.queue.complete_certificate_job(req).await
    }

    async fn claim_module_build_job(
        &self,
        req: &ClaimModuleBuildJobRequest,
    ) -> Result<Option<ClaimedModuleBuildJob>, DataError> {
        if !self
            .check_claim_instance(&req.worker_id, req.instance_id.as_deref())
            .await?
        {
            return Ok(None);
        }
        self.queue.claim_module_build_job(req).await
    }

    async fn heartbeat_module_build_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        self.queue.heartbeat_module_build_job(req).await
    }

    async fn complete_module_build_job(
        &self,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DataError> {
        self.queue.complete_module_build_job(req).await
    }

    async fn touch_worker_heartbeat(&self, worker_id: &str, now: f64) -> Result<(), DataError> {
        self.queue.touch_worker_heartbeat(worker_id, now).await
    }
}

#[async_trait]
impl LeaseReclaimer for MockVerifierRepo {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        self.queue.reclaim_if_leader(now).await
    }
}

#[async_trait]
impl MetricsRepository for MockVerifierRepo {
    async fn metrics_snapshot(&self) -> Result<DbMetricsSnapshot, DataError> {
        self.with_workers(|state| Ok(state.metrics.clone()))
    }
}
