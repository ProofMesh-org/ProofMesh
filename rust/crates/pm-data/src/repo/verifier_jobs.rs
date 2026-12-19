//! Phase 2 Verifier queue repositories using PostgreSQL `FOR UPDATE SKIP LOCKED`
//! and epoch-fenced writebacks.
//!
//! Respects canonical PostgreSQL triggers installed by `proofmesh/db.py`:
//! - Claims increment `verifier_workers.active_jobs` bounded by `max_concurrency`.
//! - Completions/failures/requeues NEVER decrement `active_jobs` manually because
//!   `release_verifier_slot`, `release_certificate_slot`, and `release_build_slot`
//!   decrement it automatically whenever `status` leaves `'CLAIMED'`.

use super::{verifier_workers::lock_claim_instance, *};
use crate::notify::emit_notify;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, types::Json, PgConnection, Row};

fn stale_lease(kind: &str) -> DataError {
    DataError::Conflict(format!("stale or mismatched {kind} lease"))
}

fn replica_voter_id(member_id: Option<&str>, worker_id: &str) -> String {
    member_id
        .filter(|member| !member.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("worker:{worker_id}"))
}

fn decode_claimed_verification_job(row: &PgRow) -> Result<ClaimedVerificationJob, DataError> {
    Ok(ClaimedVerificationJob {
        job_id: row.try_get("job_id")?,
        kind: row.try_get("kind")?,
        backend: row.try_get("backend")?,
        job_class: row.try_get("job_class")?,
        memory_tier: row.try_get("memory_tier")?,
        source: row.try_get("source")?,
        expected_signature: row.try_get("expected_signature")?,
        allow_sorry: row.try_get::<i32, _>("allow_sorry")? != 0,
        target_module: row.try_get("target_module")?,
        allowed_imports: row.try_get::<Json<Vec<String>>, _>("allowed_imports")?.0,
        required_imports: row.try_get::<Json<Vec<String>>, _>("required_imports")?.0,
        required_modules: row.try_get::<Json<Vec<String>>, _>("required_modules")?.0,
        overlay_modules: row.try_get::<Json<Vec<String>>, _>("overlay_modules")?.0,
        overlay_profile: row.try_get("overlay_profile")?,
        audit_target: row.try_get("audit_target")?,
        task_id: row.try_get("task_id")?,
        node_id: row.try_get("node_id")?,
        worker_id: row.try_get("worker_id")?,
        lease_epoch: row.try_get("lease_epoch")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        attempts: row.try_get("attempts")?,
        max_attempts: row.try_get("max_attempts")?,
        priority: row.try_get("priority")?,
        trust_tier: row.try_get("trust_tier")?,
    })
}

/// `claim_id` is the worker's idempotency key: a claim whose response was lost is retried
/// with the same key and must not take a second job. The replay needs no free slot, so it
/// runs before the capacity check.
async fn replay_claimed_job(
    db: &mut PgConnection,
    req: &ClaimVerificationJobRequest,
) -> Result<Option<ClaimedVerificationJob>, DataError> {
    let Some(claim_id) = req.claim_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let row = sqlx::query(SELECT_CLAIMED_JOB_BY_CLAIM_ID)
        .bind(&req.worker_id)
        .bind(claim_id)
        .bind(req.now)
        .bind(req.worker_admission.as_deref())
        .bind(req.caller_trusted)
        .fetch_optional(db)
        .await?;
    row.as_ref()
        .map(decode_claimed_verification_job)
        .transpose()
}

#[derive(Debug, Clone)]
struct ClaimGrant {
    tier: String,
    baseline_id: String,
}

/// Read and row-lock the effective admission grant inside the claim
/// transaction. The lock serializes concurrent admission updates/deletes so a
/// grant revoked or downgraded after the service-level read cannot authorize a
/// new lease.
async fn lock_active_claim_grant(
    db: &mut PgConnection,
    req: &ClaimVerificationJobRequest,
) -> Result<Option<ClaimGrant>, DataError> {
    let Some(token) = req
        .worker_admission
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT tier, baseline_id
         FROM verifier_admissions
         WHERE token_hash = $1
           AND worker_id = $2
           AND member_id = $3
           AND expires_at > $4
         FOR NO KEY UPDATE",
    )
    .bind(token)
    .bind(&req.worker_id)
    .bind(&req.worker_member_id)
    .bind(req.now)
    .fetch_optional(&mut *db)
    .await?;
    Ok(row.map(|(tier, baseline_id)| ClaimGrant { tier, baseline_id }))
}

#[derive(Debug)]
struct VerificationLeaseScope {
    worker_member_id: Option<String>,
    worker_admission: Option<String>,
    baseline_id: Option<String>,
    required_profile: String,
    kind: String,
    trust_tier: String,
}

/// Lock the worker and admission authorization rows in the same order as
/// revocation writers, then re-check the lease's trust/admission scope against
/// the committed state. The job row must already be locked by this transaction.
async fn lock_and_revalidate_verification_scope(
    db: &mut PgConnection,
    worker_id: &str,
    scope: &VerificationLeaseScope,
    now: f64,
) -> Result<(), DataError> {
    let trusted: Option<i32> = sqlx::query_scalar(
        "SELECT trusted FROM verifier_workers WHERE worker_id = $1 FOR NO KEY UPDATE",
    )
    .bind(worker_id)
    .fetch_optional(&mut *db)
    .await?;
    let Some(trusted) = trusted else {
        return Err(stale_lease("verification job"));
    };
    if scope.trust_tier == "AUTHORITATIVE" && trusted == 0 {
        return Err(stale_lease("verification job"));
    }
    let Some(token) = scope
        .worker_admission
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Ok(());
    };
    let valid: Option<i32> = sqlx::query_scalar(
        "SELECT 1
         FROM verifier_admissions a
         JOIN verifier_workers w ON w.worker_id = a.worker_id
         WHERE a.token_hash = $1
           AND a.worker_id = $2
           AND a.member_id = $3::text
           AND w.member_id = a.member_id
           AND a.expires_at > $4
           AND ($5::text IS NULL OR a.baseline_id = $5)
           AND (a.tier = 'heavy' OR ($6 <> 'heavy' AND $7 <> 'L2'))
         FOR NO KEY UPDATE OF a",
    )
    .bind(token)
    .bind(worker_id)
    .bind(scope.worker_member_id.as_deref())
    .bind(now)
    .bind(scope.baseline_id.as_deref())
    .bind(&scope.required_profile)
    .bind(&scope.kind)
    .fetch_optional(&mut *db)
    .await?;
    if valid.is_none() {
        return Err(stale_lease("verification job"));
    }
    Ok(())
}

async fn lock_claim_slot(
    db: &mut PgConnection,
    worker_id: &str,
    instance: Option<&str>,
    now: f64,
) -> Result<bool, DataError> {
    if !lock_claim_instance(db, worker_id, instance).await? {
        return Ok(false);
    }
    // A separate statement sees the leases committed by a concurrent claimant
    // while we waited for the worker row lock.
    capacity::has_slot(db, worker_id, now).await
}

#[async_trait]
pub trait VerifierQueueRepository: Send + Sync {
    async fn claim_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError>;

    /// Replay of an idempotent claim: the job this `claim_id` already leased,
    /// if it is still within the caller's current trust and admission scope.
    async fn find_claimed_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        let _ = req;
        Ok(None)
    }

    async fn heartbeat_verification_job(&self, req: &HeartbeatJobRequest)
        -> Result<f64, DataError>;

    async fn complete_verification_job(
        &self,
        req: &CompleteVerificationJobRequest,
    ) -> Result<(), DataError>;

    async fn claim_certificate_job(
        &self,
        req: &ClaimCertificateJobRequest,
    ) -> Result<Option<ClaimedCertificateJob>, DataError>;

    async fn heartbeat_certificate_job(
        &self,
        req: &HeartbeatCertificateJobRequest,
    ) -> Result<f64, DataError>;

    async fn complete_certificate_job(
        &self,
        req: &CompleteCertificateJobRequest,
    ) -> Result<(), DataError>;

    async fn claim_module_build_job(
        &self,
        req: &ClaimModuleBuildJobRequest,
    ) -> Result<Option<ClaimedModuleBuildJob>, DataError>;

    async fn heartbeat_module_build_job(&self, req: &HeartbeatJobRequest)
        -> Result<f64, DataError>;

    async fn complete_module_build_job(
        &self,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DataError>;

    async fn touch_worker_heartbeat(&self, worker_id: &str, now: f64) -> Result<(), DataError>;
}

#[async_trait]
impl VerifierQueueRepository for PgRepositories {
    async fn claim_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if !lock_claim_instance(&mut tx, &req.worker_id, req.instance_id.as_deref()).await? {
            return Ok(None);
        }
        // Re-read and lock the effective admission grant inside this claim
        // transaction. A grant revoked or downgraded after the service-level
        // read must not authorize a new lease or consume attempts.
        let grant = if req
            .worker_admission
            .as_deref()
            .is_some_and(|token| !token.is_empty())
        {
            let Some(grant) = lock_active_claim_grant(&mut tx, req).await? else {
                tx.commit().await?;
                return Ok(None);
            };
            Some(grant)
        } else {
            None
        };
        // Checked under the worker row lock and before the slot cap: a replay of an
        // idempotent claim needs no free slot.
        if let Some(job) = replay_claimed_job(&mut tx, req).await? {
            tx.commit().await?;
            return Ok(Some(job));
        }
        // A separate statement sees the leases committed by a concurrent claimant
        // while we waited for the worker row lock.
        if !capacity::has_slot(&mut tx, &req.worker_id, req.now).await? {
            return Ok(None);
        }
        let (effective_baseline, effective_tier) = match &grant {
            Some(grant) => (Some(grant.baseline_id.clone()), Some(grant.tier.clone())),
            None => (
                req.worker_baseline_id.clone(),
                req.worker_admission_tier.clone(),
            ),
        };
        let expires_at = req.now + req.lease_ttl_seconds;
        let row = sqlx::query(CLAIM_VERIFICATION_JOB)
            .bind(&req.backend)
            .bind(req.kinds.as_slice())
            .bind(req.job_classes.as_slice())
            .bind(req.memory_tiers.as_slice())
            .bind(req.now)
            .bind(&req.worker_member_id)
            .bind(&req.worker_id)
            .bind(&req.worker_admission)
            .bind(&req.claim_id)
            .bind(expires_at)
            .bind(req.only_own)
            .bind(req.drafts_only)
            .bind(req.caller_trusted)
            .bind(req.participant_shared_drafts)
            .bind(effective_baseline.as_deref())
            .bind(effective_tier.as_deref())
            .fetch_optional(&mut *tx)
            .await?;

        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };

        let created_at: f64 = row.try_get("created_at")?;
        let job = decode_claimed_verification_job(&row)?;

        let wait_seconds = (req.now - created_at).max(0.0);
        let retry = i32::from(job.attempts > 1);
        sqlx::query(INSERT_VERIFICATION_ATTEMPT)
            .bind(&job.job_id)
            .bind(job.lease_epoch)
            .bind(&req.worker_id)
            .bind(&req.worker_member_id)
            .bind(wait_seconds)
            .bind(retry)
            .bind(&req.environment_pin)
            .execute(&mut *tx)
            .await?;

        sqlx::query(INCREMENT_WORKER_ACTIVE_JOBS)
            .bind(&req.worker_id)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("verification_claimed:{}", job.job_id),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(job))
    }

    async fn find_claimed_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        let Some(claim_id) = req.claim_id.as_deref().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let row = sqlx::query(SELECT_CLAIMED_JOB_BY_CLAIM_ID)
            .bind(&req.worker_id)
            .bind(claim_id)
            .bind(req.now)
            .bind(req.worker_admission.as_deref())
            .bind(req.caller_trusted)
            .fetch_optional(self.pool.pool())
            .await?;
        row.as_ref()
            .map(decode_claimed_verification_job)
            .transpose()
    }

    async fn heartbeat_verification_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let locked = sqlx::query(LOCK_VERIFICATION_JOB_FOR_HEARTBEAT)
            .bind(&req.job_id)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(locked) = locked else {
            return Err(stale_lease("verification job"));
        };
        let scope = VerificationLeaseScope {
            worker_member_id: locked.try_get("worker_member_id")?,
            worker_admission: locked.try_get("worker_admission")?,
            baseline_id: locked.try_get("baseline_id")?,
            required_profile: locked.try_get("required_profile")?,
            kind: locked.try_get("kind")?,
            trust_tier: locked.try_get("trust_tier")?,
        };
        lock_and_revalidate_verification_scope(&mut tx, &req.worker_id, &scope, req.now).await?;
        let next_expiry = req.now + req.lease_ttl_seconds;
        let updated: Option<f64> = sqlx::query_scalar(HEARTBEAT_VERIFICATION_JOB)
            .bind(next_expiry)
            .bind(&req.job_id)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(expiry) = updated else {
            return Err(stale_lease("verification job"));
        };
        tx.commit().await?;
        Ok(expiry)
    }

    async fn complete_verification_job(
        &self,
        req: &CompleteVerificationJobRequest,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let locked = sqlx::query(LOCK_VERIFICATION_JOB_FOR_COMPLETION)
            .bind(&req.job_id)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(locked) = locked else {
            return Err(stale_lease("verification job"));
        };
        let scope = VerificationLeaseScope {
            worker_member_id: locked.try_get("worker_member_id")?,
            worker_admission: locked.try_get("worker_admission")?,
            baseline_id: locked.try_get("baseline_id")?,
            required_profile: locked.try_get("required_profile")?,
            kind: locked.try_get("kind")?,
            trust_tier: locked.try_get("trust_tier")?,
        };
        lock_and_revalidate_verification_scope(&mut tx, &req.worker_id, &scope, req.now).await?;
        let started_at: Option<f64> = locked.try_get("started_at")?;
        let required_replicas: i32 = locked.try_get("required_replicas")?;
        let attempts: i32 = locked.try_get("attempts")?;
        let max_attempts: i32 = locked.try_get("max_attempts")?;
        let worker_member_id: Option<String> = locked.try_get("worker_member_id")?;

        let updated: Option<Option<f64>> = match req.terminal_status {
            VerificationTerminalStatus::Requeue => {
                sqlx::query_scalar(REQUEUE_VERIFICATION_JOB)
                    .bind(&req.result_json)
                    .bind(&req.execution_class)
                    .bind(&req.job_id)
                    .bind(&req.worker_id)
                    .bind(req.lease_epoch)
                    .bind(req.now)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            VerificationTerminalStatus::Done | VerificationTerminalStatus::Failed
                if required_replicas > 1 =>
            {
                let mut replica_members: Vec<String> =
                    serde_json::from_str(&locked.try_get::<String, _>("replica_members")?)
                        .map_err(|err| {
                            DataError::Decode(format!("invalid replica_members: {err}"))
                        })?;
                let mut replicas: Vec<serde_json::Value> =
                    serde_json::from_str(&locked.try_get::<String, _>("replicas")?)
                        .map_err(|err| DataError::Decode(format!("invalid replicas: {err}")))?;
                let voter_id = replica_voter_id(worker_member_id.as_deref(), &req.worker_id);
                if req.counts_toward_job_outcome == Some(true)
                    && !replica_members.contains(&voter_id)
                {
                    let receipt = crate::quorum::receipt(req.result_json.as_deref())?;
                    replicas.push(receipt);
                    replica_members.push(voter_id);
                }
                let quorum_reached = replicas.len() >= required_replicas as usize;
                let matching_quorum = quorum_reached && crate::quorum::agree(&replicas);
                let quorum_conflict = quorum_reached && !matching_quorum;
                // Successful replica votes do not consume the retry budget. Keep
                // this aligned with the lease reclaimer, which subtracts accepted
                // replica members before deciding whether attempts are exhausted.
                let retries_used = attempts.saturating_sub(replica_members.len() as i32);
                let attempts_exhausted = retries_used >= max_attempts;
                let encoded_replicas = serde_json::to_string(&replicas)
                    .map_err(|err| DataError::Decode(format!("encode replicas: {err}")))?;
                let encoded_members = serde_json::to_string(&replica_members)
                    .map_err(|err| DataError::Decode(format!("encode replica_members: {err}")))?;

                if matching_quorum || quorum_conflict {
                    let status = if quorum_conflict {
                        "FAILED"
                    } else {
                        match req.terminal_status {
                            VerificationTerminalStatus::Done => "DONE",
                            VerificationTerminalStatus::Failed => "FAILED",
                            VerificationTerminalStatus::Requeue => unreachable!(),
                        }
                    };
                    let result_json = if quorum_conflict {
                        Some(
                            serde_json::json!({
                                "ok": false,
                                "quorum_conflict": true,
                                "required_replicas": required_replicas,
                                "replica_members": replica_members,
                            })
                            .to_string(),
                        )
                    } else {
                        req.result_json.clone()
                    };
                    let completion_digest = if quorum_conflict {
                        None
                    } else {
                        req.completion_digest.clone()
                    };
                    sqlx::query_scalar(FINISH_QUORUM_VERIFICATION_JOB)
                        .bind(status)
                        .bind(req.now)
                        .bind(result_json)
                        .bind(completion_digest)
                        .bind(&req.execution_class)
                        .bind(&encoded_replicas)
                        .bind(&encoded_members)
                        .bind(i32::from(quorum_conflict))
                        .bind(&req.job_id)
                        .bind(&req.worker_id)
                        .bind(req.lease_epoch)
                        .bind(req.now)
                        .fetch_optional(&mut *tx)
                        .await?
                } else if attempts_exhausted {
                    sqlx::query_scalar(EXPIRE_QUORUM_VERIFICATION_JOB)
                        .bind(req.now)
                        .bind(&encoded_replicas)
                        .bind(&encoded_members)
                        .bind(&req.job_id)
                        .bind(&req.worker_id)
                        .bind(req.lease_epoch)
                        .bind(req.now)
                        .fetch_optional(&mut *tx)
                        .await?
                } else {
                    sqlx::query_scalar(REQUEUE_QUORUM_VERIFICATION_JOB)
                        .bind(&encoded_replicas)
                        .bind(&encoded_members)
                        .bind(&req.job_id)
                        .bind(&req.worker_id)
                        .bind(req.lease_epoch)
                        .bind(req.now)
                        .fetch_optional(&mut *tx)
                        .await?
                }
            }
            VerificationTerminalStatus::Done | VerificationTerminalStatus::Failed => {
                let status = match req.terminal_status {
                    VerificationTerminalStatus::Done => "DONE",
                    VerificationTerminalStatus::Failed => "FAILED",
                    VerificationTerminalStatus::Requeue => unreachable!(),
                };
                sqlx::query_scalar(FINISH_VERIFICATION_JOB)
                    .bind(status)
                    .bind(req.now)
                    .bind(&req.result_json)
                    .bind(&req.completion_digest)
                    .bind(&req.execution_class)
                    .bind(&req.job_id)
                    .bind(&req.worker_id)
                    .bind(req.lease_epoch)
                    .bind(req.now)
                    .fetch_optional(&mut *tx)
                    .await?
            }
        };

        let Some(_) = updated else {
            return Err(stale_lease("verification job"));
        };

        let duration_seconds = started_at.map(|start| (req.now - start).max(0.0));
        let retryable = req.retryable.map(i32::from);
        let counts = req.counts_toward_job_outcome.map(i32::from);
        sqlx::query(FINISH_VERIFICATION_ATTEMPT)
            .bind(req.now)
            .bind(&req.completion_digest)
            .bind(&req.execution_class)
            .bind(retryable)
            .bind(counts)
            .bind(duration_seconds)
            .bind(&req.job_id)
            .bind(req.lease_epoch)
            .execute(&mut *tx)
            .await?;

        // Do NOT decrement verifier_workers.active_jobs here: the PostgreSQL trigger
        // `release_verifier_slot` decrements it automatically when status leaves 'CLAIMED'.
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("verification_completed:{}", req.job_id),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn claim_certificate_job(
        &self,
        req: &ClaimCertificateJobRequest,
    ) -> Result<Option<ClaimedCertificateJob>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if !lock_claim_slot(&mut tx, &req.worker_id, req.instance_id.as_deref(), req.now).await? {
            return Ok(None);
        }
        let expires_at = req.now + req.lease_ttl_seconds;
        let row = sqlx::query(CLAIM_CERTIFICATE_JOB)
            .bind(&req.baseline_id)
            .bind(&req.worker_id)
            .bind(&req.worker_admission)
            .bind(&req.image)
            .bind(expires_at)
            .bind(&req.worker_member_id)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;

        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };

        let job = ClaimedCertificateJob {
            task_id: row.try_get("task_id")?,
            merge_version: row.try_get("merge_version")?,
            source_sha256: row.try_get("source_sha256")?,
            source: row.try_get("source")?,
            module: row.try_get("module")?,
            statement: row.try_get("statement")?,
            allowed_imports: row.try_get::<Json<Vec<String>>, _>("allowed_imports")?.0,
            overlay_modules: row.try_get::<Json<Vec<String>>, _>("overlay_modules")?.0,
            required_imports: row.try_get::<Json<Vec<String>>, _>("required_imports")?.0,
            overlay_profile: row.try_get("overlay_profile")?,
            required_profile: row.try_get("required_profile")?,
            required_modules: row.try_get::<Json<Vec<String>>, _>("required_modules")?.0,
            baseline_id: row.try_get("baseline_id")?,
            baseline_json: row.try_get("baseline_json")?,
            worker_id: row.try_get("worker_id")?,
            lease_epoch: row.try_get("lease_epoch")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            attempts: row.try_get("attempts")?,
        };

        sqlx::query(INCREMENT_WORKER_ACTIVE_JOBS)
            .bind(&req.worker_id)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("certificate_claimed:{}", job.task_id),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(job))
    }

    async fn heartbeat_certificate_job(
        &self,
        req: &HeartbeatCertificateJobRequest,
    ) -> Result<f64, DataError> {
        let started = std::time::Instant::now();
        let mut tx = self.pool.begin_read_write().await?;
        let (_, source_sha256) =
            lock_certificate_source(&mut tx, &req.task_id, req.merge_version).await?;
        let now = req.now + started.elapsed().as_secs_f64();
        let updated: Option<f64> = sqlx::query_scalar(HEARTBEAT_CERTIFICATE_JOB)
            .bind(now + req.lease_ttl_seconds)
            .bind(&req.task_id)
            .bind(req.merge_version)
            .bind(source_sha256)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(now)
            .bind(&req.admission_token_hash)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(expiry) = updated else {
            return Err(stale_lease("certificate job"));
        };
        tx.commit().await?;
        Ok(expiry)
    }

    async fn complete_certificate_job(
        &self,
        req: &CompleteCertificateJobRequest,
    ) -> Result<(), DataError> {
        let started = std::time::Instant::now();
        let mut tx = self.pool.begin_read_write().await?;
        let (module, source_sha256) =
            lock_certificate_source(&mut tx, &req.task_id, req.merge_version).await?;

        let (status, diagnostic, artifact, artifact_sha256, dependencies) = match &req.outcome {
            CertificateJobOutcome::Ready(result) => {
                if result.source_sha256 != source_sha256 {
                    return Err(stale_lease("certificate job"));
                }
                if result
                    .dependencies
                    .iter()
                    .any(|dependency| dependency.module == module)
                {
                    return Err(DataError::Conflict(
                        "certificate dependency matches the task module".into(),
                    ));
                }
                let dependencies = serde_json::to_string(&result.dependencies)
                    .map_err(|error| DataError::Query(error.to_string()))?;
                (
                    "READY",
                    None,
                    Some(result.bytes.as_slice()),
                    Some(result.sha256.as_str()),
                    Some(dependencies),
                )
            }
            CertificateJobOutcome::Failed(diagnostic) => {
                ("FAILED", diagnostic.as_deref(), None, None, None)
            }
        };
        let result = sqlx::query(COMPLETE_CERTIFICATE_JOB)
            .bind(status)
            .bind(diagnostic)
            .bind(artifact)
            .bind(artifact_sha256)
            .bind(dependencies)
            .bind(&req.task_id)
            .bind(req.merge_version)
            .bind(source_sha256)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            // Charge time spent waiting on the task and certificate locks
            // against both expirations, while retaining the testable clock.
            .bind(req.now + started.elapsed().as_secs_f64())
            .bind(&req.admission_token_hash)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(stale_lease("certificate job"));
        }
        // `release_certificate_slot` trigger decrements active_jobs automatically.
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("certificate_completed:{}", req.task_id),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn claim_module_build_job(
        &self,
        req: &ClaimModuleBuildJobRequest,
    ) -> Result<Option<ClaimedModuleBuildJob>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if !lock_claim_slot(&mut tx, &req.worker_id, req.instance_id.as_deref(), req.now).await? {
            return Ok(None);
        }
        let expires_at = req.now + req.lease_ttl_seconds;
        let row = sqlx::query(CLAIM_MODULE_BUILD_JOB)
            .bind(&req.backend)
            .bind(&req.baseline_id)
            .bind(&req.worker_id)
            .bind(expires_at)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;

        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };

        let job = ClaimedModuleBuildJob {
            build_key: row.try_get("build_key")?,
            module: row.try_get("module")?,
            backend: row.try_get("backend")?,
            baseline_id: row.try_get("baseline_id")?,
            image: row.try_get("image")?,
            inventory_field: row.try_get("inventory_field")?,
            worker_id: row.try_get("worker_id")?,
            lease_epoch: row.try_get("lease_epoch")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            attempts: row.try_get("attempts")?,
        };

        sqlx::query(INCREMENT_WORKER_ACTIVE_JOBS)
            .bind(&req.worker_id)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("build_claimed:{}", job.build_key),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(job))
    }

    async fn heartbeat_module_build_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let next_expiry = req.now + req.lease_ttl_seconds;
        let updated: Option<f64> = sqlx::query_scalar(HEARTBEAT_MODULE_BUILD_JOB)
            .bind(next_expiry)
            .bind(&req.job_id)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(expiry) = updated else {
            return Err(stale_lease("module build"));
        };
        tx.commit().await?;
        Ok(expiry)
    }

    async fn complete_module_build_job(
        &self,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let result = sqlx::query(COMPLETE_MODULE_BUILD_JOB)
            .bind(req.ok)
            .bind(&req.diagnostic)
            .bind(req.now)
            .bind(&req.build_key)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(stale_lease("module build"));
        }
        // `release_build_slot` trigger decrements active_jobs automatically.
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("build_completed:{}", req.build_key),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn touch_worker_heartbeat(&self, worker_id: &str, now: f64) -> Result<(), DataError> {
        let result =
            sqlx::query("UPDATE verifier_workers SET last_heartbeat_at = $1 WHERE worker_id = $2")
                .bind(now)
                .bind(worker_id)
                .execute(self.pool.pool())
                .await?;
        if result.rows_affected() == 0 {
            return Err(DataError::NotFound(format!("worker {worker_id}")));
        }
        Ok(())
    }
}

const INCREMENT_WORKER_ACTIVE_JOBS: &str = "
UPDATE verifier_workers
SET active_jobs = LEAST(max_concurrency, active_jobs + 1)
WHERE worker_id = $1";

const SELECT_CLAIMED_JOB_BY_CLAIM_ID: &str = "
SELECT job.job_id, job.kind, job.backend, job.job_class, job.memory_tier, job.source,
       job.expected_signature, job.allow_sorry, job.target_module, job.task_id, job.node_id,
       job.allowed_imports::jsonb AS allowed_imports, job.required_imports::jsonb AS required_imports,
       job.required_modules::jsonb AS required_modules, job.overlay_modules::jsonb AS overlay_modules,
       job.overlay_profile, job.audit_target,
       job.worker_id, job.lease_epoch, job.lease_expires_at, job.attempts, job.max_attempts,
       job.priority, job.trust_tier, job.created_at
FROM verification_jobs job
WHERE job.worker_id = $1
  AND job.claim_id = $2
  AND job.status = 'CLAIMED'
  AND job.lease_expires_at > $3
  AND NULLIF(job.worker_admission, '') IS NOT DISTINCT FROM NULLIF($4::text, '')
  AND (
      NULLIF(job.worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1
          FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = job.worker_id
          WHERE a.token_hash = job.worker_admission
            AND a.worker_id = job.worker_id
            AND a.member_id = job.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $3
            AND (job.baseline_id IS NULL OR a.baseline_id = job.baseline_id)
            AND (a.tier = 'heavy'
                 OR (job.required_profile <> 'heavy' AND job.kind <> 'L2'))
      )
  )
  AND (
      job.trust_tier <> 'AUTHORITATIVE'
      OR ($5 AND EXISTS (
          SELECT 1 FROM verifier_workers w
          WHERE w.worker_id = job.worker_id
            AND w.trusted = 1
            AND w.member_id IS NOT DISTINCT FROM job.worker_member_id
      ))
  )
ORDER BY job.seq DESC
LIMIT 1";

const CLAIM_VERIFICATION_JOB: &str = "
WITH candidate AS (
    SELECT job_id
    FROM verification_jobs AS job
    WHERE status = 'QUEUED'
      AND backend = $1
      AND (cardinality($2::text[]) = 0 OR kind = ANY($2))
      AND (cardinality($3::text[]) = 0 OR job_class = ANY($3))
      AND (cardinality($4::text[]) = 0 OR memory_tier = ANY($4))
      AND (expires_at IS NULL OR expires_at > $5)
      AND (affinity_until IS NULL OR affinity_until <= $5 OR preferred_member_id = $6)
      AND (NOT $11 OR (trust_tier = 'DRAFT' AND preferred_member_id = $6))
      AND (NOT $12 OR trust_tier = 'DRAFT')
      AND (NOT $14 OR (
          job.trust_tier = 'DRAFT' AND job.backend = 'lean' AND job.kind IN ('L1', 'AXIOMS')
          AND job.required_profile = 'basic' AND job.required_imports::jsonb = '[]'::jsonb
          AND job.required_modules::jsonb = '[]'::jsonb
          AND job.blocked_on::jsonb = '[]'::jsonb AND job.overlay_modules::jsonb = '[]'::jsonb
          AND job.overlay_profile IS NULL AND job.sample_of_job_id IS NULL
          AND job.baseline_id IS NULL AND job.environment_pin IS NULL
          AND (job.preferred_member_id = $6 OR (
              job.submission_operation = 'verify_draft' AND job.preferred_member_id = job.submission_member_id
              AND EXISTS (
                  SELECT 1 FROM tasks t JOIN nodes n ON n.task_id = t.task_id
                  WHERE t.task_id = job.task_id AND n.node_id = job.node_id
                    AND t.status = 'ACTIVE' AND t.dispatch_enabled = 1
              )
          ))
      ))
      AND (required_replicas <= 1 OR NOT (replica_members::jsonb ? COALESCE(NULLIF($6, ''), 'worker:' || $7)))
      AND ($15::text IS NULL OR job.baseline_id IS NULL OR job.baseline_id = $15)
      AND ($16::text IS NULL OR $16 = 'heavy'
           OR (job.required_profile <> 'heavy' AND job.kind <> 'L2'))
      AND EXISTS (
          SELECT 1 FROM verifier_workers AS worker
          CROSS JOIN LATERAL (SELECT CASE
              WHEN job.kind = 'L2' THEN '$.L2'
              WHEN job.requires_mathlib <> 0 AND job.backend = 'lean' THEN '$.L1_MATHLIB'
              ELSE '$.L1' END AS path) probe
          WHERE worker.worker_id = $7
            AND (NOT $14 OR (
                worker.member_id = $6 AND worker.selfcheck_interval IS NOT NULL
                AND pm_json_bool_int(worker.capabilities, '$.participant_shared_drafts') = 1
                AND pm_json_bool_int(worker.capabilities, '$.only_own') = 0
                AND pm_json_bool_int(worker.selfcheck_state, '$.L1.ok') = 1
                AND pm_json_num(worker.selfcheck_state, '$.L1.due_at') > $5
                AND pm_json_bool_int(worker.selfcheck_state, '$.L1_MATHLIB.ok') = 1
                AND pm_json_num(worker.selfcheck_state, '$.L1_MATHLIB.due_at') > $5
            ))
            AND (job.trust_tier = 'DRAFT' OR ($13 AND worker.trusted = 1))
            AND (worker.selfcheck_interval IS NULL OR (
                pm_json_bool_int(worker.selfcheck_state, probe.path || '.ok') = 1
                AND pm_json_num(worker.selfcheck_state, probe.path || '.due_at') > $5
                AND (job.kind <> 'L2' OR job.requires_mathlib = 0 OR job.backend = 'mock'
                     OR EXISTS(SELECT 1 FROM pm_json_each(worker.selfcheck_state, '$.L2.environment.imports')
                               WHERE value = 'Mathlib'))
            ))
            AND (
                job.required_imports = '[]'
                OR (
                    job.kind <> 'L2'
                    AND job.backend = 'mock'
                    AND worker.backend = 'mock'
                    AND pm_json_type(worker.capabilities, '$.mock_static_imports') = 'true'
                )
                OR (
                    pm_json_type(job.required_imports) = 'array'
                    AND NOT EXISTS (
                        SELECT 1
                        FROM (SELECT pm_json_extract_jsonb(worker.capabilities, '$') AS caps) AS wc
                        CROSS JOIN pm_json_each(job.required_imports) AS needed
                        CROSS JOIN LATERAL (
                            SELECT CASE
                                WHEN strpos(needed.value, '@') > 0 THEN
                                    CASE WHEN job.kind = 'L2' THEN 'l2_module_builds' ELSE 'module_builds' END
                                ELSE
                                    CASE WHEN job.kind = 'L2' THEN 'l2_modules' ELSE 'modules' END
                            END AS field
                        ) AS target
                        WHERE (
                            needed.type = 'text'
                            AND needed.value IS NOT NULL
                            AND jsonb_typeof(wc.caps -> target.field) = 'array'
                            AND (wc.caps -> target.field) ? needed.value
                        ) IS NOT TRUE
                    )
                )
            )
      )
    ORDER BY CASE WHEN $14 AND preferred_member_id = $6 THEN 0 ELSE 1 END, priority DESC, created_at ASC, seq ASC
    FOR UPDATE SKIP LOCKED
    LIMIT 1
)
UPDATE verification_jobs j
SET status = 'CLAIMED',
    worker_id = $7,
    worker_member_id = $6,
    worker_admission = $8,
    claim_id = $9,
    started_at = $5,
    lease_expires_at = $10,
    attempts = j.attempts + 1,
    lease_epoch = j.lease_epoch + 1,
    first_claimed_at = COALESCE(j.first_claimed_at, $5)
FROM candidate
WHERE j.job_id = candidate.job_id
RETURNING j.job_id, j.kind, j.backend, j.job_class, j.memory_tier, j.source,
          j.expected_signature, j.allow_sorry, j.target_module, j.task_id, j.node_id,
          j.allowed_imports::jsonb AS allowed_imports, j.required_imports::jsonb AS required_imports,
          j.required_modules::jsonb AS required_modules, j.overlay_modules::jsonb AS overlay_modules,
          j.overlay_profile, j.audit_target,
          j.worker_id, j.lease_epoch, j.lease_expires_at, j.attempts, j.max_attempts,
          j.priority, j.trust_tier, j.created_at";

const INSERT_VERIFICATION_ATTEMPT: &str = "
INSERT INTO verification_attempts(
    job_id, epoch, worker_id, member_id, wait_seconds, retry, environment_pin
) VALUES ($1, $2, $3, $4, $5, $6, $7)";

const LOCK_VERIFICATION_JOB_FOR_COMPLETION: &str = "
SELECT started_at, required_replicas, replicas, replica_members, worker_member_id, attempts, max_attempts,
       worker_admission, baseline_id, required_profile, kind, trust_tier
FROM verification_jobs
WHERE job_id = $1
  AND status = 'CLAIMED'
  AND worker_id = $2
  AND lease_epoch = $3
  AND lease_expires_at > $4
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $4
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
FOR UPDATE";

const LOCK_VERIFICATION_JOB_FOR_HEARTBEAT: &str = "
SELECT worker_member_id, worker_admission, baseline_id, required_profile, kind, trust_tier
FROM verification_jobs
WHERE job_id = $1
  AND status = 'CLAIMED'
  AND worker_id = $2
  AND lease_epoch = $3
  AND lease_expires_at > $4
FOR UPDATE";

const HEARTBEAT_VERIFICATION_JOB: &str = "
UPDATE verification_jobs
SET lease_expires_at = $1
WHERE job_id = $2
  AND status = 'CLAIMED'
  AND worker_id = $3
  AND lease_epoch = $4
  AND lease_expires_at > $5
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $5
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
RETURNING lease_expires_at";

const FINISH_VERIFICATION_JOB: &str = "
UPDATE verification_jobs
SET status = $1,
    source = '',
    completed_at = $2,
    result_json = $3,
    completion_digest = $4,
    execution_class = $5
WHERE job_id = $6
  AND status = 'CLAIMED'
  AND worker_id = $7
  AND lease_epoch = $8
  AND lease_expires_at > $9
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $9
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
RETURNING started_at";

const FINISH_QUORUM_VERIFICATION_JOB: &str = "
UPDATE verification_jobs
SET status = $1,
    source = '',
    completed_at = $2,
    result_json = $3,
    completion_digest = $4,
    execution_class = $5,
    replicas = $6,
    replica_members = $7,
    quorum_conflict = $8
WHERE job_id = $9
  AND status = 'CLAIMED'
  AND worker_id = $10
  AND lease_epoch = $11
  AND lease_expires_at > $12
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $12
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
RETURNING started_at";

const REQUEUE_QUORUM_VERIFICATION_JOB: &str = "
UPDATE verification_jobs
SET status = 'QUEUED',
    worker_id = NULL,
    worker_member_id = NULL,
    worker_admission = NULL,
    claim_id = NULL,
    started_at = NULL,
    lease_expires_at = NULL,
    affinity_until = NULL,
    replicas = $1,
    replica_members = $2
WHERE job_id = $3
  AND status = 'CLAIMED'
  AND worker_id = $4
  AND lease_epoch = $5
  AND lease_expires_at > $6
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $6
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
RETURNING started_at";

const EXPIRE_QUORUM_VERIFICATION_JOB: &str = "
UPDATE verification_jobs
SET status = 'EXPIRED',
    source = '',
    completed_at = $1,
    worker_id = NULL,
    worker_member_id = NULL,
    worker_admission = NULL,
    claim_id = NULL,
    started_at = NULL,
    lease_expires_at = NULL,
    affinity_until = NULL,
    replicas = $2,
    replica_members = $3
WHERE job_id = $4
  AND status = 'CLAIMED'
  AND worker_id = $5
  AND lease_epoch = $6
  AND lease_expires_at > $7
  AND (
      NULLIF(worker_admission, '') IS NULL
      OR EXISTS (
          SELECT 1 FROM verifier_admissions a
          JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
          WHERE a.token_hash = verification_jobs.worker_admission
            AND a.worker_id = verification_jobs.worker_id
            AND a.member_id = verification_jobs.worker_member_id
            AND w.member_id = a.member_id
            AND a.expires_at > $7
            AND (verification_jobs.baseline_id IS NULL
                 OR a.baseline_id = verification_jobs.baseline_id)
            AND (a.tier = 'heavy'
                 OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
      )
  )
  AND (
      trust_tier <> 'AUTHORITATIVE'
      OR EXISTS (
          SELECT 1 FROM verifier_workers w2
          WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
      )
  )
RETURNING started_at";

// Capture the attempt start time while locking the claimed row. PostgreSQL 16
// RETURNING exposes the updated row, whose start time has already been cleared.
const REQUEUE_VERIFICATION_JOB: &str = "
WITH claimed AS (
    SELECT job_id, started_at
    FROM verification_jobs
    WHERE job_id = $3
      AND status = 'CLAIMED'
      AND worker_id = $4
      AND lease_epoch = $5
      AND lease_expires_at > $6
      AND (
          NULLIF(verification_jobs.worker_admission, '') IS NULL
          OR EXISTS (
              SELECT 1 FROM verifier_admissions a
              JOIN verifier_workers w ON w.worker_id = verification_jobs.worker_id
              WHERE a.token_hash = verification_jobs.worker_admission
                AND a.worker_id = verification_jobs.worker_id
                AND a.member_id = verification_jobs.worker_member_id
                AND w.member_id = a.member_id
                AND a.expires_at > $6
                AND (verification_jobs.baseline_id IS NULL
                     OR a.baseline_id = verification_jobs.baseline_id)
                AND (a.tier = 'heavy'
                     OR (verification_jobs.required_profile <> 'heavy' AND verification_jobs.kind <> 'L2'))
          )
      )
      AND (
          verification_jobs.trust_tier <> 'AUTHORITATIVE'
          OR EXISTS (
              SELECT 1 FROM verifier_workers w2
              WHERE w2.worker_id = verification_jobs.worker_id AND w2.trusted = 1
          )
      )
    FOR UPDATE
)
UPDATE verification_jobs j
SET status = 'QUEUED',
    worker_id = NULL,
    worker_member_id = NULL,
    worker_admission = NULL,
    claim_id = NULL,
    started_at = NULL,
    lease_expires_at = NULL,
    affinity_until = NULL,
    result_json = COALESCE($1, j.result_json),
    execution_class = COALESCE($2, j.execution_class)
FROM claimed
WHERE j.job_id = claimed.job_id
RETURNING claimed.started_at";

const FINISH_VERIFICATION_ATTEMPT: &str = "
UPDATE verification_attempts
SET finished_at = $1,
    completion_digest = $2,
    execution_class = $3,
    retryable = $4,
    counts_toward_job_outcome = $5,
    duration_seconds = $6
WHERE job_id = $7
  AND epoch = $8
  AND finished_at IS NULL";

// Keep the admitted lease and the matching task version stable through claim.
// Hash the exact UTF-8 bytes the Worker will receive.
const CLAIM_CERTIFICATE_JOB: &str = "
WITH candidate AS (
    SELECT c.task_id, t.merged_source AS source, t.module_name AS module,
           t.frozen_statement AS statement, t.allowed_imports::jsonb AS allowed_imports
    FROM certificate_jobs c
    JOIN tasks t ON t.task_id = c.task_id AND t.merge_version = c.merge_version
    JOIN verifier_admissions a
      ON a.token_hash = $3 AND a.worker_id = $2 AND a.baseline_id = c.baseline_id
      AND a.member_id = $6 AND a.tier = 'heavy' AND a.expires_at > $7
    WHERE c.status = 'QUEUED'
      AND EXISTS (
          SELECT 1 FROM verifier_workers w WHERE w.worker_id = $2
            AND (w.selfcheck_interval IS NULL OR (
                pm_json_bool_int(w.selfcheck_state, '$.CERTIFICATE.ok') = 1
                AND pm_json_num(w.selfcheck_state, '$.CERTIFICATE.due_at') > $7
            ))
            AND (
                c.required_imports = '[]'
                OR (
                    w.backend = 'mock'
                    AND pm_json_type(w.capabilities, '$.mock_static_imports') = 'true'
                )
                OR (
                    pm_json_type(c.required_imports) = 'array'
                    AND NOT EXISTS (
                        SELECT 1
                        FROM (SELECT pm_json_extract_jsonb(w.capabilities, '$') AS caps) AS wc
                        CROSS JOIN pm_json_each(c.required_imports) AS needed
                        CROSS JOIN LATERAL (
                            SELECT CASE
                                WHEN jsonb_typeof(wc.caps -> 'certificate_modules') = 'array' THEN
                                    CASE WHEN strpos(needed.value, '@') > 0 THEN 'certificate_module_builds' ELSE 'certificate_modules' END
                                ELSE
                                    CASE WHEN strpos(needed.value, '@') > 0 THEN 'module_builds' ELSE 'modules' END
                            END AS field
                        ) AS target
                        WHERE (
                            needed.type = 'text'
                            AND needed.value IS NOT NULL
                            AND jsonb_typeof(wc.caps -> target.field) = 'array'
                            AND (wc.caps -> target.field) ? needed.value
                        ) IS NOT TRUE
                    )
                )
            )
      )
      AND c.baseline_id = $1
      AND t.merged_source IS NOT NULL
      AND encode(sha256(convert_to(t.merged_source, 'UTF8')), 'hex') = c.source_sha256
    ORDER BY c.created_at ASC, c.task_id ASC
    FOR UPDATE OF c SKIP LOCKED FOR SHARE OF t, a SKIP LOCKED
    LIMIT 1
)
UPDATE certificate_jobs c
SET status = 'CLAIMED',
    worker_id = $2,
    worker_admission = $3,
    image = COALESCE($4, c.image),
    lease_epoch = c.lease_epoch + 1,
    attempts = c.attempts + 1,
    lease_expires_at = $5
FROM candidate
WHERE c.task_id = candidate.task_id
RETURNING c.task_id, c.merge_version, c.source_sha256, c.baseline_id, c.baseline_json,
          c.worker_id, c.lease_epoch, c.lease_expires_at, c.attempts,
          candidate.source, candidate.module, candidate.statement, candidate.allowed_imports,
          c.overlay_modules::jsonb AS overlay_modules,
          c.required_imports::jsonb AS required_imports, c.overlay_profile, c.required_profile,
          c.required_modules::jsonb AS required_modules";

const HEARTBEAT_CERTIFICATE_JOB: &str = "
UPDATE certificate_jobs c
SET lease_expires_at = $1
WHERE c.task_id = $2
  AND c.status = 'CLAIMED'
  AND c.merge_version = $3
  AND c.source_sha256 = $4
  AND c.worker_id = $5
  AND c.lease_epoch = $6
  AND c.lease_expires_at > $7
  AND c.worker_admission = $8
  AND EXISTS (
      SELECT 1 FROM verifier_admissions a
      WHERE a.token_hash = $8 AND a.worker_id = c.worker_id
        AND a.baseline_id = c.baseline_id AND a.tier = 'heavy'
        AND a.expires_at > $7
  )
RETURNING lease_expires_at";

async fn lock_certificate_source(
    db: &mut PgConnection,
    task_id: &str,
    merge_version: i32,
) -> Result<(String, String), DataError> {
    // Acquire locks in the same order as replans and new merges. Callers check
    // both expirations after the potentially blocking lock acquisitions.
    let source = sqlx::query_as(LOCK_CERTIFICATE_SOURCE)
        .bind(task_id)
        .bind(merge_version)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| stale_lease("certificate job"))?;
    sqlx::query_scalar::<_, i32>(LOCK_CERTIFICATE_JOB)
        .bind(task_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| stale_lease("certificate job"))?;
    Ok(source)
}

const LOCK_CERTIFICATE_SOURCE: &str = "
SELECT module_name, encode(sha256(convert_to(merged_source, 'UTF8')), 'hex')
FROM tasks
WHERE task_id = $1 AND merge_version = $2 AND merged_source IS NOT NULL
FOR NO KEY UPDATE";

const LOCK_CERTIFICATE_JOB: &str = "
SELECT 1 FROM certificate_jobs WHERE task_id = $1 FOR NO KEY UPDATE";

const COMPLETE_CERTIFICATE_JOB: &str = "
UPDATE certificate_jobs c
SET status = $1,
    diagnostic = $2,
    artifact = $3,
    artifact_sha256 = $4,
    dependency_json = $5
WHERE c.task_id = $6
  AND c.status = 'CLAIMED'
  AND c.merge_version = $7
  AND c.source_sha256 = $8
  AND c.worker_id = $9
  AND c.lease_epoch = $10
  AND c.lease_expires_at > $11
  AND c.worker_admission = $12
  AND EXISTS (
      SELECT 1 FROM verifier_admissions a
      WHERE a.token_hash = $12 AND a.worker_id = c.worker_id
        AND a.baseline_id = c.baseline_id AND a.tier = 'heavy'
        AND a.expires_at > $11
  )";

const CLAIM_MODULE_BUILD_JOB: &str = "
WITH candidate AS (
    SELECT build_key
    FROM module_build_jobs
    WHERE status = 'QUEUED'
      AND EXISTS (
          SELECT 1 FROM verifier_workers w WHERE w.worker_id = $3
            AND (w.selfcheck_interval IS NULL OR (
                pm_json_bool_int(w.selfcheck_state, '$.L1.ok') = 1
                AND pm_json_num(w.selfcheck_state, '$.L1.due_at') > $5
            ))
      )
      AND backend = $1
      AND ($2::text IS NULL OR baseline_id = $2)
      AND (assigned_worker IS NULL OR assigned_worker = $3)
    ORDER BY created_at ASC, seq ASC
    FOR UPDATE SKIP LOCKED
    LIMIT 1
)
UPDATE module_build_jobs b
SET status = 'CLAIMED',
    worker_id = $3,
    lease_epoch = b.lease_epoch + 1,
    attempts = b.attempts + 1,
    lease_expires_at = $4,
    updated_at = $5
FROM candidate
WHERE b.build_key = candidate.build_key
RETURNING b.build_key, b.module, b.backend, b.baseline_id, b.image, b.inventory_field,
          b.worker_id, b.lease_epoch, b.lease_expires_at, b.attempts";

const HEARTBEAT_MODULE_BUILD_JOB: &str = "
UPDATE module_build_jobs
SET lease_expires_at = $1
WHERE build_key = $2
  AND status = 'CLAIMED'
  AND worker_id = $3
  AND lease_epoch = $4
  AND lease_expires_at > $5
RETURNING lease_expires_at";

const COMPLETE_MODULE_BUILD_JOB: &str = "
UPDATE module_build_jobs
SET status = CASE WHEN $1 THEN 'DONE' WHEN attempts < 3 THEN 'QUEUED' ELSE 'FAILED' END,
    worker_id = NULL,
    lease_expires_at = NULL,
    diagnostic = $2,
    updated_at = $3
WHERE build_key = $4
  AND status = 'CLAIMED'
  AND worker_id = $5
  AND lease_epoch = $6
  AND lease_expires_at > $3";
