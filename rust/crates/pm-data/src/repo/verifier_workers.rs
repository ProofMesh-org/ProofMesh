//! Phase 2 Verifier worker registry, admission grants, outcome counters, and cooldowns.

use super::*;
use crate::notify::emit_notify;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Row};

#[derive(Debug, Default)]
pub struct SelfcheckSnapshot {
    pub interval: Option<f64>,
    pub state: Option<String>,
    pub challenge: Option<String>,
    pub confirmed: Option<String>,
    pub current_instance: Option<(String, i32)>,
    pub known_instance: bool,
    pub incumbent: Option<WorkerControlRecord>,
    pub handoff_challenge: Option<String>,
    /// Completed paged report used to derive the probe plan before publication.
    pub published_capabilities_json: Option<String>,
}

impl SelfcheckSnapshot {
    pub fn is_retired(&self, instance: Option<&str>) -> bool {
        let current = self.current_instance.as_ref().map(|(id, _)| id.as_str());
        current != instance
            && (self.known_instance || (instance.is_none() && self.interval.is_some()))
    }
}

#[derive(Debug, Default)]
pub struct SelfcheckUpdate {
    pub interval: f64,
    pub state: serde_json::Value,
    pub challenge: Option<serde_json::Value>,
    pub confirmed: Option<String>,
    pub measurements: serde_json::Map<String, serde_json::Value>,
    pub events: Vec<NewHealthEvent>,
}

#[derive(Debug, Default)]
pub struct HeartbeatTransition {
    pub retired: bool,
    pub handoff_challenge: Option<serde_json::Value>,
    pub register_instance: Option<(String, i32)>,
    pub update: Option<SelfcheckUpdate>,
    pub response: serde_json::Map<String, serde_json::Value>,
}

pub type HeartbeatResult = (
    WorkerControlRecord,
    serde_json::Map<String, serde_json::Value>,
);

/// The completion contract belongs to the job, even if its worker has
/// published a different backend since the claim.
#[derive(Debug, PartialEq, Eq)]
pub struct VerificationJobContext {
    pub kind: String,
    pub backend: String,
    pub memory_tier: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub replica_count: i32,
}

#[async_trait]
pub trait VerifierWorkerRepository: Send + Sync {
    async fn upsert_worker_heartbeat(
        &self,
        req: &UpsertWorkerHeartbeat,
    ) -> Result<WorkerControlRecord, DataError> {
        let (worker, _) = self
            .transition_worker_heartbeat(req, None, &|_| Ok(HeartbeatTransition::default()))
            .await?;
        Ok(worker)
    }

    async fn transition_worker_heartbeat(
        &self,
        req: &UpsertWorkerHeartbeat,
        instance: Option<&str>,
        transition: &(dyn Fn(SelfcheckSnapshot) -> Result<HeartbeatTransition, DataError>
              + Send
              + Sync),
    ) -> Result<HeartbeatResult, DataError>;

    async fn check_claim_instance(
        &self,
        worker_id: &str,
        instance: Option<&str>,
    ) -> Result<bool, DataError>;

    async fn get_worker(
        &self,
        worker_id: &str,
        now: f64,
    ) -> Result<Option<WorkerControlRecord>, DataError>;

    async fn list_workers(
        &self,
        backend: Option<&str>,
        now: f64,
    ) -> Result<Vec<WorkerControlRecord>, DataError>;

    async fn get_active_admission(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<WorkerAdmissionGrant>, DataError>;

    async fn get_verification_job_context(
        &self,
        job_id: &str,
    ) -> Result<Option<VerificationJobContext>, DataError>;

    async fn get_verification_job_attempts(
        &self,
        job_id: &str,
    ) -> Result<Option<(i32, i32)>, DataError> {
        Ok(self
            .get_verification_job_context(job_id)
            .await?
            .map(|job| (job.attempts, job.max_attempts)))
    }

    async fn record_worker_outcome(
        &self,
        update: &RecordWorkerOutcome,
    ) -> Result<WorkerControlRecord, DataError>;

    async fn record_worker_outcome_atomic(
        &self,
        update: &RecordWorkerOutcome,
        policy: &HealthPolicyConfig,
    ) -> Result<WorkerControlRecord, DataError> {
        let _ = policy;
        self.record_worker_outcome(update).await
    }

    async fn apply_cooldown(
        &self,
        cmd: &ApplyCooldownCommand,
    ) -> Result<WorkerHealthEventRecord, DataError>;

    async fn list_health_events(
        &self,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DataError>;
}

impl PgRepositories {
    async fn record_worker_outcome_inner(
        &self,
        update: &RecordWorkerOutcome,
        policy: Option<&HealthPolicyConfig>,
    ) -> Result<WorkerControlRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let locked = sqlx::query(
            "SELECT env_streak, cooldown_level, cooldown_until
             FROM verifier_workers
             WHERE worker_id = $1
             FOR UPDATE",
        )
        .bind(&update.worker_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("worker {}", update.worker_id)))?;

        let lean_diag = i32::from(update.execution_class == Some(ExecutionClass::LeanDiag));
        let env_fault = i32::from(update.execution_class == Some(ExecutionClass::EnvFault));
        let resource = i32::from(update.execution_class == Some(ExecutionClass::ResourceLimit));
        let transport = i32::from(update.execution_class == Some(ExecutionClass::Transport));
        let normal = update.ok || update.execution_class == Some(ExecutionClass::LeanDiag);

        sqlx::query(UPDATE_WORKER_OUTCOME)
            .bind(i32::from(update.ok))
            .bind(lean_diag)
            .bind(env_fault)
            .bind(resource)
            .bind(transport)
            .bind(update.duration_ms.max(0))
            .bind(update.now)
            .bind(env_fault)
            .bind(&update.worker_id)
            .execute(&mut *tx)
            .await?;

        if normal {
            // A completion from an earlier claim cannot lift an active cooldown.
            sqlx::query(RESET_EXPIRED_COOLDOWN_ON_HEALTHY_COMPLETION)
                .bind(update.now)
                .bind(&update.worker_id)
                .execute(&mut *tx)
                .await?;
        }

        let computed_auto = if env_fault != 0 {
            if let Some(policy) = policy {
                let current_streak: i32 = locked.try_get("env_streak")?;
                let next_streak = current_streak + 1;
                if next_streak >= policy.env_streak {
                    let current_level: i32 = locked.try_get("cooldown_level")?;
                    let prev_until: Option<f64> = locked.try_get("cooldown_until")?;
                    let shift = current_level.clamp(0, 16) as u32;
                    let multiplier = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
                    let duration = policy
                        .cooldown_min_seconds
                        .saturating_mul(multiplier)
                        .clamp(policy.cooldown_min_seconds, policy.cooldown_max_seconds);
                    let until = update.now + duration as f64;
                    let next_level = current_level.saturating_add(1);
                    let reason = "ENV_FAULT_STREAK".to_string();
                    let payload = serde_json::json!({
                        "worker_id": update.worker_id,
                        "at": update.now,
                        "event": "WORKER_AUTO_COOLDOWN",
                        "reason": reason,
                        "cooldown_until": until,
                        "previous_cooldown_until": prev_until,
                        "cooldown_level": next_level,
                        "env_streak": next_streak,
                    });
                    Some((
                        until,
                        reason,
                        next_level,
                        NewHealthEvent {
                            worker_id: update.worker_id.clone(),
                            at: update.now,
                            event: "WORKER_AUTO_COOLDOWN".into(),
                            payload_json: payload.to_string(),
                        },
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let (cd_until, cd_reason, cd_level, cd_event) = if let Some((u, r, l, ev)) = computed_auto {
            (Some(u), Some(r), Some(l), Some(ev))
        } else {
            (
                update.auto_cooldown_until,
                update.auto_cooldown_reason.clone(),
                update.auto_cooldown_level,
                update.health_event.clone(),
            )
        };

        if let Some(until) = cd_until {
            let reason = cd_reason.as_deref().unwrap_or("ENV_FAULT_STREAK");
            let level = cd_level.unwrap_or(1);
            sqlx::query(APPLY_AUTO_COOLDOWN)
                .bind(until)
                .bind(reason)
                .bind(level)
                .bind(&update.worker_id)
                .execute(&mut *tx)
                .await?;
        }

        if let Some(ref event) = cd_event {
            insert_health_event(&mut tx, event).await?;
        }

        let record = fetch_worker_control(&mut tx, &update.worker_id)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("worker {}", update.worker_id)))?;
        tx.commit().await?;
        Ok(record)
    }
}

fn decode_worker_control(row: &PgRow) -> Result<WorkerControlRecord, DataError> {
    Ok(WorkerControlRecord {
        worker_id: row.try_get("worker_id")?,
        member_id: row.try_get("member_id")?,
        trusted: row.try_get::<i32, _>("trusted")? != 0,
        backend: row.try_get("backend")?,
        worker_version: row.try_get("worker_version")?,
        max_concurrency: row.try_get("max_concurrency")?,
        active_jobs: row.try_get("active_jobs")?,
        capabilities_json: row.try_get("capabilities")?,
        last_heartbeat_at: row.try_get("last_heartbeat_at")?,
        memory_tier: row.try_get("memory_tier")?,
        available_memory_bytes: row.try_get("available_memory_bytes")?,
        hardware: row.try_get("hardware")?,
        hardware_at: row.try_get("hardware_at")?,
        jobs_completed: row.try_get("jobs_completed")?,
        jobs_failed: row.try_get("jobs_failed")?,
        jobs_failed_env: row.try_get("jobs_failed_env")?,
        jobs_failed_resource: row.try_get("jobs_failed_resource")?,
        jobs_failed_transport: row.try_get("jobs_failed_transport")?,
        total_compile_ms: row.try_get("total_compile_ms")?,
        expired_leases: row.try_get("expired_leases")?,
        cooldown_until: row.try_get("cooldown_until")?,
        manual_cooldown_until: row.try_get("manual_cooldown_until")?,
        member_cooldown_until: row.try_get("member_cooldown_until")?,
        cooldown_reason: row.try_get("cooldown_reason")?,
        cooldown_note: row.try_get("cooldown_note")?,
        cooldown_level: row.try_get("cooldown_level")?,
        env_streak: row.try_get("env_streak")?,
        selfcheck_interval: row.try_get("selfcheck_interval")?,
        selfcheck_state_json: row.try_get("selfcheck_state")?,
    })
}

async fn fetch_worker_control(
    db: &mut PgConnection,
    worker_id: &str,
) -> Result<Option<WorkerControlRecord>, DataError> {
    let row = sqlx::query(SELECT_WORKER_BY_ID)
        .bind(worker_id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(decode_worker_control).transpose()
}

async fn insert_health_event(
    db: &mut PgConnection,
    event: &NewHealthEvent,
) -> Result<WorkerHealthEventRecord, DataError> {
    let id: i64 = sqlx::query_scalar(INSERT_HEALTH_EVENT)
        .bind(&event.worker_id)
        .bind(event.at)
        .bind(&event.event)
        .bind(&event.payload_json)
        .fetch_one(db)
        .await?;
    Ok(WorkerHealthEventRecord {
        id,
        worker_id: event.worker_id.clone(),
        at: event.at,
        event: event.event.clone(),
        payload_json: event.payload_json.clone(),
    })
}

#[async_trait]
impl VerifierWorkerRepository for PgRepositories {
    async fn check_claim_instance(
        &self,
        worker_id: &str,
        instance: Option<&str>,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let allowed = lock_claim_instance(&mut tx, worker_id, instance).await?;
        tx.commit().await?;
        Ok(allowed)
    }

    async fn transition_worker_heartbeat(
        &self,
        req: &UpsertWorkerHeartbeat,
        instance: Option<&str>,
        transition: &(dyn Fn(SelfcheckSnapshot) -> Result<HeartbeatTransition, DataError>
              + Send
              + Sync),
    ) -> Result<HeartbeatResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        sqlx::query(BIND_WORKER_OWNER)
            .bind(&req.worker_id)
            .bind(&req.member_id)
            .bind(req.now)
            .execute(&mut *tx)
            .await?;

        let owns_worker: Option<i32> = sqlx::query_scalar(CHECK_WORKER_OWNER)
            .bind(&req.worker_id)
            .bind(&req.member_id)
            .fetch_optional(&mut *tx)
            .await?;
        if owns_worker.is_none() {
            return Err(DataError::Conflict(
                "worker_id registered to another member".into(),
            ));
        }

        let mut snapshot = read_selfcheck(&mut tx, &req.worker_id, instance).await?;
        if snapshot.is_retired(instance) {
            let change = transition(snapshot)?;
            let record = fetch_worker_control(&mut tx, &req.worker_id)
                .await?
                .unwrap_or_default();
            tx.commit().await?;
            return Ok((record, change.response));
        }
        let (mut caps, batch) = crate::inventory::parse_page(&req.capabilities_json)?;
        let requested_digest = caps
            .remove(crate::inventory::INVENTORY_DIGEST_KEY)
            .and_then(|v| v.as_str().map(str::to_owned));
        let width = i32::from(pm_domain::MAX_INVENTORY_PARTS);
        let lane = if instance.is_some() { width } else { 0 };
        if batch.as_ref().is_none_or(|page| page.index == 0) && requested_digest.is_none() {
            clear_inventory(&mut tx, &req.worker_id, lane, width).await?;
        }
        if let Some(expected_digest) = requested_digest.as_deref() {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT capabilities FROM verifier_workers WHERE worker_id = $1 FOR UPDATE",
            )
            .bind(&req.worker_id)
            .fetch_optional(&mut *tx)
            .await?;
            let reused =
                crate::inventory::reuse_inventory(&mut caps, stored.as_deref(), expected_digest);
            if !reused {
                let record = fetch_worker_control(&mut tx, &req.worker_id)
                    .await?
                    .unwrap_or_else(|| WorkerControlRecord {
                        worker_id: req.worker_id.clone(),
                        ..Default::default()
                    });
                let mut response = serde_json::Map::new();
                response.insert(
                    crate::inventory::INVENTORY_SYNC_REQUIRED_KEY.into(),
                    serde_json::Value::Bool(true),
                );
                tx.commit().await?;
                return Ok((record, response));
            }
            clear_inventory(&mut tx, &req.worker_id, lane, width).await?;
        }
        if let Some(page) = &batch {
            if !stage_inventory(&mut tx, req, instance, lane, page, &mut caps).await? {
                let record = fetch_worker_control(&mut tx, &req.worker_id)
                    .await?
                    .ok_or_else(|| DataError::NotFound(req.worker_id.clone()))?;
                let mut response = serde_json::Map::new();
                response.insert(
                    "inventory_batch".into(),
                    serde_json::Value::String(page.id.clone()),
                );
                tx.commit().await?;
                return Ok((record, response));
            }
            clear_inventory(&mut tx, &req.worker_id, lane, width).await?;
        }
        crate::inventory::stamp_inventory(&mut caps, &req.backend, req.now);
        let inventory_digest = crate::inventory::stamp_digest(&mut caps)?;
        let capabilities_json = serde_json::Value::Object(caps).to_string();
        let hydrate = batch.is_some() || requested_digest.is_some();
        snapshot.published_capabilities_json = hydrate.then(|| capabilities_json.clone());
        let mut change = transition(snapshot)?;
        if let Some(challenge) = change.handoff_challenge {
            let record = fetch_worker_control(&mut tx, &req.worker_id)
                .await?
                .filter(|record| record.member_id == req.member_id)
                .ok_or_else(|| {
                    DataError::Conflict("worker_id registered to another member".into())
                })?;
            sqlx::query(
                "INSERT INTO verifier_legacy_handoffs(worker_id, challenge) VALUES ($1, $2)
                 ON CONFLICT(worker_id) DO UPDATE SET challenge = excluded.challenge",
            )
            .bind(&req.worker_id)
            .bind(challenge.to_string())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok((record, change.response));
        }

        let updated = sqlx::query(UPSERT_WORKER)
            .bind(&req.worker_id)
            .bind(&req.member_id)
            .bind(&req.backend)
            .bind(req.max_concurrency)
            // The client-reported load is display-only; server-side claim and
            // release triggers maintain `active_jobs` from real leases.
            .bind(0)
            .bind(&capabilities_json)
            .bind(req.now)
            .bind(&req.worker_version)
            .bind(i32::from(req.trusted))
            .bind(&req.memory_tier)
            .bind(req.available_memory_bytes)
            .bind(&req.hardware)
            .bind(req.hardware_at)
            .bind(change.register_instance.is_some())
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() == 0 {
            return Err(DataError::Conflict(
                "worker_id registered to another member".into(),
            ));
        }

        if let Some((instance, generation)) = change.register_instance {
            sqlx::query(
                "INSERT INTO verifier_worker_instances(worker_id, instance_id, generation) VALUES ($1, $2, $3)",
            )
            .bind(&req.worker_id)
            .bind(instance)
            .bind(generation)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM verifier_legacy_handoffs WHERE worker_id = $1")
                .bind(&req.worker_id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(update) = change.update {
            write_selfcheck(&mut tx, &req.worker_id, update).await?;
        }
        let record = fetch_worker_control(&mut tx, &req.worker_id)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("worker {}", req.worker_id)))?;
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("worker_heartbeat:{}", req.worker_id),
        )
        .await?;
        if let Some(digest) = inventory_digest {
            change.response.insert(
                crate::inventory::INVENTORY_DIGEST_KEY.into(),
                serde_json::Value::String(digest),
            );
        }
        tx.commit().await?;
        Ok((record, change.response))
    }

    async fn get_worker(
        &self,
        worker_id: &str,
        _now: f64,
    ) -> Result<Option<WorkerControlRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let record = fetch_worker_control(&mut tx, worker_id).await?;
        tx.commit().await?;
        Ok(record)
    }

    async fn list_workers(
        &self,
        backend: Option<&str>,
        _now: f64,
    ) -> Result<Vec<WorkerControlRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(SELECT_ALL_WORKERS)
            .bind(backend)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter().map(decode_worker_control).collect()
    }

    async fn get_active_admission(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<WorkerAdmissionGrant>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(SELECT_ACTIVE_ADMISSION)
            .bind(token_hash)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(WorkerAdmissionGrant {
                token_hash: r.try_get("token_hash")?,
                member_id: r.try_get("member_id")?,
                worker_id: r.try_get("worker_id")?,
                tier: r.try_get("tier")?,
                baseline_id: r.try_get("baseline_id")?,
                expires_at: r.try_get("expires_at")?,
            })
        })
        .transpose()
    }

    async fn get_verification_job_context(
        &self,
        job_id: &str,
    ) -> Result<Option<VerificationJobContext>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(
            "SELECT kind, backend, memory_tier, attempts, max_attempts,
                    pm_json_array_length(replica_members) AS replica_count
             FROM verification_jobs WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(VerificationJobContext {
                kind: r.try_get("kind")?,
                backend: r.try_get("backend")?,
                memory_tier: r.try_get("memory_tier")?,
                attempts: r.try_get("attempts")?,
                max_attempts: r.try_get("max_attempts")?,
                replica_count: r.try_get("replica_count")?,
            })
        })
        .transpose()
    }

    async fn record_worker_outcome(
        &self,
        update: &RecordWorkerOutcome,
    ) -> Result<WorkerControlRecord, DataError> {
        self.record_worker_outcome_inner(update, None).await
    }

    async fn record_worker_outcome_atomic(
        &self,
        update: &RecordWorkerOutcome,
        policy: &HealthPolicyConfig,
    ) -> Result<WorkerControlRecord, DataError> {
        self.record_worker_outcome_inner(update, Some(policy)).await
    }

    async fn apply_cooldown(
        &self,
        cmd: &ApplyCooldownCommand,
    ) -> Result<WorkerHealthEventRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        match cmd.scope {
            CooldownScope::Worker => {
                let manual_reason = cmd.until.map(|_| "MANUAL");
                let note = cmd.until.map(|_| cmd.reason.as_str());
                let res = sqlx::query(SET_MANUAL_WORKER_COOLDOWN)
                    .bind(cmd.until)
                    .bind(manual_reason)
                    .bind(note)
                    .bind(cmd.now)
                    .bind(&cmd.worker_id)
                    .execute(&mut *tx)
                    .await?;
                if res.rows_affected() == 0 {
                    return Err(DataError::NotFound(format!("worker {}", cmd.worker_id)));
                }
            }
            CooldownScope::Member => {
                let Some(member_id) = cmd.member_id.as_deref() else {
                    return Err(DataError::Query(
                        "member cooldown requires a member-scoped worker".into(),
                    ));
                };
                let manual_reason = cmd.until.map(|_| "MANUAL");
                sqlx::query(UPSERT_MEMBER_COOLDOWN)
                    .bind(member_id)
                    .bind(cmd.until)
                    .bind(manual_reason)
                    .bind(cmd.now)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        let recorded = insert_health_event(&mut tx, &cmd.event).await?;
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("worker_cooldown:{}", cmd.worker_id),
        )
        .await?;
        tx.commit().await?;
        Ok(recorded)
    }

    async fn list_health_events(
        &self,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = match after_id {
            None => {
                sqlx::query(SELECT_HEALTH_EVENTS_LATEST)
                    .bind(limit)
                    .fetch_all(&mut *tx)
                    .await?
            }
            Some(cursor) => {
                sqlx::query(SELECT_HEALTH_EVENTS_AFTER)
                    .bind(cursor)
                    .bind(limit)
                    .fetch_all(&mut *tx)
                    .await?
            }
        };
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                Ok(WorkerHealthEventRecord {
                    id: r.try_get("id")?,
                    worker_id: r.try_get("worker_id")?,
                    at: r.try_get("at")?,
                    event: r.try_get("event")?,
                    payload_json: r.try_get("payload")?,
                })
            })
            .collect()
    }
}

async fn clear_inventory(
    db: &mut PgConnection,
    worker: &str,
    lane: i32,
    width: i32,
) -> Result<(), DataError> {
    sqlx::query(
        "DELETE FROM verifier_inventory_parts WHERE worker_id = $1 AND part >= $2 AND part < $3",
    )
    .bind(worker)
    .bind(lane)
    .bind(lane + width)
    .execute(db)
    .await?;
    Ok(())
}

/// The owner lock serializes writers. Bind modern uploads to their exact instance
/// in the private storage key while preserving the public batch id in the ACK.
async fn stage_inventory(
    db: &mut PgConnection,
    req: &UpsertWorkerHeartbeat,
    instance: Option<&str>,
    lane: i32,
    batch: &pm_domain::InventoryBatch,
    caps: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<bool, DataError> {
    let key = instance.map_or_else(|| batch.id.clone(), |id| format!("{id}:{}", batch.id));
    let bytes = crate::inventory::encode_inventory(caps)?;
    let part = lane + i32::from(batch.index);
    let total = i32::from(batch.total);
    let trust = i32::from(req.trusted);
    let (count, size): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(octet_length(inventory)),0) FROM verifier_inventory_parts
         WHERE worker_id=$1 AND batch_id=$2 AND total=$3 AND backend=$4 AND trusted=$5
         AND part >= $6 AND part < $7 AND expires_at > $8",
    )
    .bind(&req.worker_id)
    .bind(&key)
    .bind(total)
    .bind(&req.backend)
    .bind(trust)
    .bind(lane)
    .bind(part)
    .bind(req.now)
    .fetch_one(&mut *db)
    .await?;
    if count != i64::from(batch.index) {
        return Err(DataError::Conflict(
            "incomplete or superseded verifier inventory batch".into(),
        ));
    }
    if size + bytes.len() as i64 > pm_domain::MAX_STAGED_INVENTORY_BYTES as i64 {
        return Err(DataError::Conflict(
            "verifier inventory batch exceeds storage limit".into(),
        ));
    }
    if batch.index + 1 < batch.total {
        if batch.index == 0 {
            sqlx::query("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES ($1,$2,$3,0) ON CONFLICT DO NOTHING")
                .bind(&req.worker_id).bind(&req.member_id).bind(&req.backend).execute(&mut *db).await?;
        }
        let inserted = sqlx::query("INSERT INTO verifier_inventory_parts(worker_id,batch_id,part,total,backend,trusted,inventory,expires_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
            .bind(&req.worker_id).bind(key).bind(part).bind(total).bind(&req.backend).bind(trust).bind(bytes).bind(req.now+300.0).execute(db).await?;
        if inserted.rows_affected() != 1 {
            return Err(DataError::Conflict(
                "duplicate verifier inventory page".into(),
            ));
        }
        return Ok(false);
    }
    let pages: Vec<Vec<u8>> = sqlx::query_scalar("SELECT inventory FROM verifier_inventory_parts WHERE worker_id=$1 AND batch_id=$2 AND part >= $3 AND part < $4 ORDER BY part")
        .bind(&req.worker_id).bind(key).bind(lane).bind(part).fetch_all(db).await?;
    if pages.len() != usize::from(batch.index) {
        return Err(DataError::Conflict(
            "incomplete verifier inventory batch".into(),
        ));
    }
    crate::inventory::merge_inventory(
        caps,
        pages
            .iter()
            .map(Vec::as_slice)
            .chain(std::iter::once(bytes.as_slice())),
    )?;
    Ok(true)
}

// Heartbeat updates the worker row before writing its generation. Lock that
// row first, then read the generation in a fresh READ COMMITTED snapshot.
pub(super) async fn lock_claim_instance(
    db: &mut PgConnection,
    worker_id: &str,
    instance: Option<&str>,
) -> Result<bool, DataError> {
    let Some(row) = sqlx::query(
        "SELECT selfcheck_interval, pm_json_text(capabilities, '$.selfcheck_instance') AS legacy_instance
         FROM verifier_workers WHERE worker_id = $1 FOR UPDATE",
    )
    .bind(worker_id)
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(false);
    };
    if row
        .try_get::<Option<f64>, _>("selfcheck_interval")?
        .is_none()
    {
        return Ok(instance.is_none());
    }

    let row_generation = sqlx::query(
        "SELECT (SELECT instance_id FROM verifier_worker_instances
                 WHERE worker_id = $1 ORDER BY generation DESC LIMIT 1) AS active,
                EXISTS(SELECT 1 FROM verifier_worker_instances
                       WHERE worker_id = $1 AND instance_id = $2) AS known",
    )
    .bind(worker_id)
    .bind(instance)
    .fetch_one(db)
    .await?;
    let active: Option<String> = row_generation.try_get("active")?;
    let active = active.or(row.try_get("legacy_instance")?);
    if active.as_deref() == instance {
        return Ok(true);
    }
    if instance.is_none() || row_generation.try_get::<bool, _>("known")? {
        return Err(DataError::SelfcheckRetired);
    }
    Ok(false)
}

async fn read_selfcheck(
    db: &mut PgConnection,
    worker_id: &str,
    instance: Option<&str>,
) -> Result<SelfcheckSnapshot, DataError> {
    // Preserve the incumbent process identity when importing a registration from an older Host.
    sqlx::query(
        "INSERT INTO verifier_worker_instances(worker_id, instance_id, generation)
         SELECT worker_id, pm_json_text(capabilities, '$.selfcheck_instance'), 1
         FROM verifier_workers w
         WHERE worker_id = $1 AND selfcheck_interval IS NOT NULL
           AND pm_json_text(capabilities, '$.selfcheck_instance') IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM verifier_worker_instances i WHERE i.worker_id = w.worker_id)
         ON CONFLICT DO NOTHING",
    )
    .bind(worker_id)
    .execute(&mut *db)
    .await?;
    let row = sqlx::query(
        "SELECT w.selfcheck_interval, w.selfcheck_state, w.selfcheck_challenge, w.selfcheck_id,
                w.backend, w.worker_version, w.last_heartbeat_at,
                CASE WHEN incumbent.instance_id IS NULL AND $2::text IS NOT NULL
                     THEN w.capabilities END AS incumbent_capabilities,
                handoff.challenge AS handoff_challenge,
                incumbent.instance_id, incumbent.generation,
                EXISTS(SELECT 1 FROM verifier_worker_instances
                       WHERE worker_id = $1 AND instance_id = $2) AS known_instance
         FROM (SELECT $1::text AS worker_id) requested
         LEFT JOIN verifier_workers w USING (worker_id)
         LEFT JOIN verifier_legacy_handoffs handoff USING (worker_id)
         LEFT JOIN LATERAL (
             SELECT instance_id, generation FROM verifier_worker_instances
             WHERE worker_id = requested.worker_id ORDER BY generation DESC LIMIT 1
         ) incumbent ON TRUE",
    )
    .bind(worker_id)
    .bind(instance)
    .fetch_one(db)
    .await?;
    let instance_id: Option<String> = row.try_get("instance_id")?;
    let generation: Option<i32> = row.try_get("generation")?;
    let capabilities: Option<String> = row.try_get("incumbent_capabilities")?;
    let incumbent = if let Some(capabilities_json) = capabilities {
        Some(WorkerControlRecord {
            backend: row.try_get("backend")?,
            worker_version: row.try_get("worker_version")?,
            last_heartbeat_at: row.try_get("last_heartbeat_at")?,
            capabilities_json,
            ..Default::default()
        })
    } else {
        None
    };
    Ok(SelfcheckSnapshot {
        interval: row.try_get("selfcheck_interval")?,
        state: row.try_get("selfcheck_state")?,
        challenge: row.try_get("selfcheck_challenge")?,
        confirmed: row.try_get("selfcheck_id")?,
        current_instance: instance_id.zip(generation),
        known_instance: row.try_get("known_instance")?,
        incumbent,
        handoff_challenge: row.try_get("handoff_challenge")?,
        published_capabilities_json: None,
    })
}

async fn write_selfcheck(
    db: &mut PgConnection,
    worker_id: &str,
    update: SelfcheckUpdate,
) -> Result<(), DataError> {
    let l1 = &update.state["L1"];
    sqlx::query(
        "UPDATE verifier_workers SET selfcheck_interval = $2, selfcheck_state = $3,
             selfcheck_challenge = $4, selfcheck_id = $5, selfcheck_at = $6,
             selfcheck_due_at = $7, selfcheck_ok = $8, selfcheck_result = $9
         WHERE worker_id = $1",
    )
    .bind(worker_id)
    .bind(update.interval)
    .bind(update.state.to_string())
    .bind(update.challenge.map(|value| value.to_string()))
    .bind(update.confirmed)
    .bind(l1["at"].as_f64())
    .bind(l1["due_at"].as_f64())
    .bind(l1["ok"].as_bool().map(i32::from))
    .bind(
        (!update.measurements.is_empty())
            .then(|| serde_json::Value::Object(update.measurements).to_string()),
    )
    .execute(&mut *db)
    .await?;
    for event in update.events {
        insert_health_event(db, &event).await?;
    }
    Ok(())
}

const BIND_WORKER_OWNER: &str = "
INSERT INTO verifier_worker_owners(worker_id, member_id, first_seen_at)
VALUES ($1, $2, $3)
ON CONFLICT(worker_id) DO NOTHING";

const CHECK_WORKER_OWNER: &str = "
SELECT 1
FROM verifier_worker_owners
WHERE worker_id = $1 AND member_id IS NOT DISTINCT FROM $2
  AND NOT EXISTS (SELECT 1 FROM verifier_workers w WHERE w.worker_id = $1 AND w.member_id IS DISTINCT FROM $2)
FOR UPDATE";

const UPSERT_WORKER: &str = "
INSERT INTO verifier_workers(
    worker_id, member_id, backend, max_concurrency, active_jobs,
    capabilities, last_heartbeat_at, worker_version, trusted,
    memory_tier, available_memory_bytes, hardware, hardware_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
ON CONFLICT(worker_id) DO UPDATE SET
    trusted = EXCLUDED.trusted,
    backend = EXCLUDED.backend,
    max_concurrency = LEAST(EXCLUDED.max_concurrency, 1024),
    -- Upgrade reconciliation: older releases trusted the heartbeat payload for
    -- active_jobs, so a stale row can block claims forever with no real lease
    -- left to decrement it. Rebuild from the three queues' CLAIMED rows; the
    -- release triggers keep this count exact afterwards.
    active_jobs =
        (SELECT count(*)::int FROM verification_jobs j
         WHERE j.worker_id = EXCLUDED.worker_id AND j.status = 'CLAIMED')
      + (SELECT count(*)::int FROM module_build_jobs b
         WHERE b.worker_id = EXCLUDED.worker_id AND b.status = 'CLAIMED')
      + (SELECT count(*)::int FROM certificate_jobs c
         WHERE c.worker_id = EXCLUDED.worker_id AND c.status = 'CLAIMED'),
    capabilities = EXCLUDED.capabilities,
    worker_version = EXCLUDED.worker_version,
    memory_tier = EXCLUDED.memory_tier,
    available_memory_bytes = EXCLUDED.available_memory_bytes,
    -- A newly accepted instance may have a different clock. Otherwise preserve
    -- the newest complete pair, even when the heartbeat itself is newer.
    hardware = CASE WHEN EXCLUDED.hardware IS NOT NULL AND EXCLUDED.hardware_at IS NOT NULL
        AND ($14 OR verifier_workers.hardware_at IS NULL OR EXCLUDED.hardware_at > verifier_workers.hardware_at)
        THEN EXCLUDED.hardware ELSE verifier_workers.hardware END,
    hardware_at = CASE WHEN EXCLUDED.hardware IS NOT NULL AND EXCLUDED.hardware_at IS NOT NULL
        AND ($14 OR verifier_workers.hardware_at IS NULL OR EXCLUDED.hardware_at > verifier_workers.hardware_at)
        THEN EXCLUDED.hardware_at ELSE verifier_workers.hardware_at END,
    last_heartbeat_at = EXCLUDED.last_heartbeat_at
WHERE verifier_workers.member_id IS NOT DISTINCT FROM EXCLUDED.member_id";

const SELECT_WORKER_BY_ID: &str = "
SELECT
    w.worker_id, w.member_id, w.trusted, w.backend, w.worker_version,
    w.max_concurrency, w.active_jobs, w.capabilities, w.last_heartbeat_at,
    w.memory_tier, w.available_memory_bytes, w.hardware, w.hardware_at,
    w.jobs_completed, w.jobs_failed,
    w.jobs_failed_env, w.jobs_failed_resource, w.jobs_failed_transport,
    w.total_compile_ms, w.expired_leases, w.cooldown_until, w.manual_cooldown_until,
    (
        SELECT mc.until
        FROM verifier_member_cooldowns mc
        WHERE mc.member_id = w.member_id
          AND (
              mc.reason IS DISTINCT FROM 'WORKER_ID_CHURN'
              OR NOT EXISTS (
                  SELECT 1
                  FROM verifier_worker_owners o
                  JOIN verifier_workers rw USING(worker_id)
                  WHERE o.worker_id = w.worker_id
                    AND (
                        o.first_seen_at < mc.churn_since
                        OR (rw.jobs_completed > 0 AND rw.jobs_failed_env = 0)
                    )
              )
          )
    ) AS member_cooldown_until,
    w.cooldown_reason, w.cooldown_note, w.cooldown_level, w.env_streak,
    w.selfcheck_interval, w.selfcheck_state
FROM verifier_workers w
WHERE w.worker_id = $1";

const SELECT_ALL_WORKERS: &str = "
SELECT
    w.worker_id, w.member_id, w.trusted, w.backend, w.worker_version,
    w.max_concurrency, w.active_jobs, w.capabilities, w.last_heartbeat_at,
    w.memory_tier, w.available_memory_bytes, w.hardware, w.hardware_at,
    w.jobs_completed, w.jobs_failed,
    w.jobs_failed_env, w.jobs_failed_resource, w.jobs_failed_transport,
    w.total_compile_ms, w.expired_leases, w.cooldown_until, w.manual_cooldown_until,
    (
        SELECT mc.until
        FROM verifier_member_cooldowns mc
        WHERE mc.member_id = w.member_id
          AND (
              mc.reason IS DISTINCT FROM 'WORKER_ID_CHURN'
              OR NOT EXISTS (
                  SELECT 1
                  FROM verifier_worker_owners o
                  JOIN verifier_workers rw USING(worker_id)
                  WHERE o.worker_id = w.worker_id
                    AND (
                        o.first_seen_at < mc.churn_since
                        OR (rw.jobs_completed > 0 AND rw.jobs_failed_env = 0)
                    )
              )
          )
    ) AS member_cooldown_until,
    w.cooldown_reason, w.cooldown_note, w.cooldown_level, w.env_streak,
    w.selfcheck_interval, w.selfcheck_state
FROM verifier_workers w
WHERE ($1::text IS NULL OR w.backend = $1)
ORDER BY w.worker_id ASC";

const SELECT_ACTIVE_ADMISSION: &str = "
SELECT token_hash, member_id, worker_id, tier, baseline_id, expires_at
FROM verifier_admissions
WHERE token_hash = $1 AND expires_at > $2";

const UPDATE_WORKER_OUTCOME: &str = "
UPDATE verifier_workers
SET jobs_completed = jobs_completed + $1,
    jobs_failed = jobs_failed + $2,
    jobs_failed_env = jobs_failed_env + $3,
    jobs_failed_resource = jobs_failed_resource + $4,
    jobs_failed_transport = jobs_failed_transport + $5,
    total_compile_ms = total_compile_ms + $6,
    last_heartbeat_at = $7,
    env_streak = CASE WHEN $8 <> 0 THEN env_streak + 1 ELSE 0 END
WHERE worker_id = $9";

const RESET_EXPIRED_COOLDOWN_ON_HEALTHY_COMPLETION: &str = "
UPDATE verifier_workers
SET expired_leases = 0,
    cooldown_until = NULL,
    cooldown_reason = NULL,
    cooldown_note = NULL,
    cooldown_level = 0,
    health_reset_at = CASE WHEN cooldown_until IS NOT NULL THEN $1 ELSE health_reset_at END
WHERE worker_id = $2
  AND GREATEST(COALESCE(cooldown_until, 0), COALESCE(manual_cooldown_until, 0)) <= $1";

const APPLY_AUTO_COOLDOWN: &str = "
UPDATE verifier_workers
SET cooldown_until = GREATEST(COALESCE(cooldown_until, 0), $1),
    cooldown_reason = $2,
    cooldown_level = $3,
    env_streak = 0
WHERE worker_id = $4";

const SET_MANUAL_WORKER_COOLDOWN: &str = "
UPDATE verifier_workers
SET cooldown_until = $1,
    manual_cooldown_until = $1,
    cooldown_reason = $2,
    cooldown_note = $3,
    env_streak = 0,
    cooldown_level = 0,
    health_reset_at = $4,
    expired_leases = 0
WHERE worker_id = $5";

const UPSERT_MEMBER_COOLDOWN: &str = "
INSERT INTO verifier_member_cooldowns(member_id, until, reason, reset_at)
VALUES ($1, $2, $3, $4)
ON CONFLICT(member_id) DO UPDATE SET
    until = EXCLUDED.until,
    reason = EXCLUDED.reason,
    reset_at = EXCLUDED.reset_at";

const INSERT_HEALTH_EVENT: &str = "
INSERT INTO verifier_health_events(worker_id, at, event, payload)
VALUES ($1, $2, $3, $4)
RETURNING id";

const SELECT_HEALTH_EVENTS_LATEST: &str = "
SELECT id, worker_id, at, event, payload
FROM verifier_health_events
ORDER BY id DESC
LIMIT $1";

const SELECT_HEALTH_EVENTS_AFTER: &str = "
SELECT id, worker_id, at, event, payload
FROM verifier_health_events
WHERE id > $1
ORDER BY id ASC
LIMIT $2";
