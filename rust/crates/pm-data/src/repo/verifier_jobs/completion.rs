//! A full completion, including the attempt receipt, slot trigger, worker
//! statistics, optional health event and notification, is one PG transaction.
use super::*;

impl PgRepositories {
    pub(in crate::repo) async fn commit_attempt(
        &self,
        req: &CompleteVerificationJobRequest,
        report: Option<&VerificationReport<'_>>,
    ) -> Result<CompletionDisposition, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let fingerprint = report.map(replay::report_hash).transpose()?;
        let locked = sqlx::query(LOCK_VERIFICATION_JOB_FOR_COMPLETION)
            .bind(&req.job_id)
            .bind(&req.worker_id)
            .bind(req.lease_epoch)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(locked) = locked else {
            // A racing writer may have committed while the original SELECT
            // waited. Use a fresh READ COMMITTED statement after that wait.
            if let Some(hash) = fingerprint {
                if replay::replayed(&mut tx, req, &hash).await? {
                    tx.commit().await?;
                    return Ok(CompletionDisposition::Replayed);
                }
            }
            return Err(stale_lease("verification job"));
        };
        let lease_scope = scope::VerificationLeaseScope::from_row(&locked)?;
        scope::lock_and_revalidate_verification_scope(
            &mut tx,
            &req.worker_id,
            &lease_scope,
            req.now,
        )
        .await?;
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
        let attempt = sqlx::query(FINISH_VERIFICATION_ATTEMPT)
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

        let cooldown = if let (Some(report), Some(hash)) = (report, fingerprint) {
            if attempt.rows_affected() != 1
                || report.outcome.worker_id != req.worker_id
                || worker_member_id.as_deref() != report.member_id
            {
                return Err(stale_lease("verification job"));
            }
            replay::store_report(&mut tx, req, &hash).await?;
            verifier_workers::apply_worker_outcome(&mut tx, report.outcome, Some(report.policy))
                .await?
        } else {
            None
        };

        // Do NOT decrement verifier_workers.active_jobs here: the PostgreSQL trigger
        // `release_verifier_slot` decrements it automatically when status leaves 'CLAIMED'.
        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("verification_completed:{}", req.job_id),
        )
        .await?;
        tx.commit().await?;
        Ok(CompletionDisposition::Applied(cooldown))
    }
}

const LOCK_VERIFICATION_JOB_FOR_COMPLETION: &str = concat!(
    "
SELECT started_at, required_replicas, replicas, replica_members, worker_member_id, attempts, max_attempts,
       worker_admission, baseline_id, required_profile, kind, trust_tier
FROM verification_jobs
WHERE job_id = $1
  AND status = 'CLAIMED'
  AND worker_id = $2
  AND lease_epoch = $3
  AND lease_expires_at > $4",
    lease_scope_guard!("$4"),
    "
FOR UPDATE"
);

const FINISH_VERIFICATION_JOB: &str = concat!(
    "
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
  AND lease_expires_at > $9",
    lease_scope_guard!("$9"),
    "
RETURNING started_at"
);

const FINISH_QUORUM_VERIFICATION_JOB: &str = concat!(
    "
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
  AND lease_expires_at > $12",
    lease_scope_guard!("$12"),
    "
RETURNING started_at"
);

const REQUEUE_QUORUM_VERIFICATION_JOB: &str = concat!(
    "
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
  AND lease_expires_at > $6",
    lease_scope_guard!("$6"),
    "
RETURNING started_at"
);

const EXPIRE_QUORUM_VERIFICATION_JOB: &str = concat!(
    "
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
  AND lease_expires_at > $7",
    lease_scope_guard!("$7"),
    "
RETURNING started_at"
);

// Capture the attempt start time while locking the claimed row. PostgreSQL 16
// RETURNING exposes the updated row, whose start time has already been cleared.
const REQUEUE_VERIFICATION_JOB: &str = concat!(
    "
WITH claimed AS (
    SELECT job_id, started_at
    FROM verification_jobs
    WHERE job_id = $3
      AND status = 'CLAIMED'
      AND worker_id = $4
      AND lease_epoch = $5
      AND lease_expires_at > $6",
    lease_scope_guard!("$6"),
    "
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
RETURNING claimed.started_at"
);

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
