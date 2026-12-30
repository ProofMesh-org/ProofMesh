//! PostgreSQL operations for legacy Lean `external_verification_jobs`
//! reservations, polling, completion, and atomic proof/decomposition settlement.

use super::helpers::{
    decode_external_job, find_external_job_by_key_in_tx, find_external_job_for_req_in_tx,
    SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::repo::nodes::{member_quota::lock_claim_gates, NodeWriteRepository};
use crate::{DataError, PgRepositories};
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CreateExternalVerificationJobRequest,
    ExternalVerificationJobRecord, ReplanPreflightRequest, ReserveExternalJobOutcome,
};
use sqlx::Row;

pub(super) async fn find_external_job_by_key(
    repo: &PgRepositories,
    operation: &str,
    member_id: &str,
    agent_id: &str,
    node_id: &str,
    lease_epoch: i32,
    submission_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let job = find_external_job_by_key_in_tx(
        &mut tx,
        operation,
        member_id,
        agent_id,
        node_id,
        lease_epoch,
        submission_id,
    )
    .await?;
    tx.commit().await?;
    Ok(job)
}

/// Both reservation and approval lock the target first. After waiting for
/// a concurrent task writer, use a fresh READ COMMITTED statement to
/// recompute the prune set and byte budget before admitting a new attempt.
pub(super) async fn admit_replan(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    input: &ReplanPreflightRequest,
) -> Result<Vec<String>, DataError> {
    sqlx::query("SELECT task_id FROM tasks WHERE task_id=$1 FOR SHARE")
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
    crate::repo::planner::replanning::dag::preflight_replan_structure(tx, input).await
}

pub(super) async fn reserve_external_job(
    repo: &PgRepositories,
    req: &CreateExternalVerificationJobRequest,
) -> Result<ReserveExternalJobOutcome, DataError> {
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;

    // Fast-path replay lookup before taking a write lock on `nodes`.
    if let Some(record) = find_external_job_for_req_in_tx(&mut tx, req).await? {
        tx.commit().await?;
        return Ok(ReserveExternalJobOutcome {
            record,
            inserted: false,
        });
    }

    // Converting an expiring lease to a durable slot must serialize with
    // claims that might otherwise count it as expired while we wait.
    let formal = req.operation == "submit_proof";
    if formal {
        lock_claim_gates(&mut tx, &req.member_id, &req.agent_id, true).await?;
    }
    // Serialize lease checks and attempt budgets. Only a confirmed enqueue
    // counts as activity, even when the verifier response is ambiguous.
    let node = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at, lease_member_key,
                session_deadline_at, max_verify_attempts, verify_attempts_used
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(node) = node else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    // Lock-free MVCC replay re-check AFTER holding `nodes FOR UPDATE`: all
    // inserts for `node_id` serialize on this node lock, so any conflicting
    // row is already visible here without waiting on `external_verification_jobs`.
    // Keep this lookup lock-free and preserve nodes -> jobs lock order.
    if let Some(record) = find_external_job_for_req_in_tx(&mut tx, req).await? {
        tx.commit().await?;
        return Ok(ReserveExternalJobOutcome {
            record,
            inserted: false,
        });
    }
    let status: String = node.try_get("status")?;
    let version: i32 = node.try_get("version")?;
    let current_epoch: i32 = node.try_get("lease_epoch")?;
    let claimed_by: Option<String> = node.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = node.try_get("lease_expires_at")?;
    let session_deadline_at: Option<f64> = node.try_get("session_deadline_at")?;
    let max_verify_attempts: Option<i32> = node.try_get("max_verify_attempts")?;
    let verify_attempts_used: i32 = node.try_get("verify_attempts_used")?;

    // Dispatch already charged replay lookup and assembly. Add only this
    // reservation's elapsed time, including all gate and node waits.
    let checked_at = req.now + started.elapsed().as_secs_f64();
    let replan = pm_domain::is_replan_verification_job(&req.operation);
    if replan {
        if version != req.node_version
            || node.try_get::<&str, _>("task_id")? != req.task_id
            || status == "PRUNED"
            || (req.operation == "propose_replan" && status == "VERIFIED")
            || req.lease_epoch != 0
            || req.verifier_target != "trusted"
        {
            return Err(DataError::Conflict(
                "invalid or stale replan reservation".into(),
            ));
        }
        // Recompute the prune set and budget from the actual persisted
        // intent. An earlier read-only preflight cannot reserve headroom.
        #[derive(serde::Deserialize)]
        struct Intent {
            input: ReplanPreflightRequest,
            affected_work: Option<String>,
            operation_id: Option<String>,
        }
        let intent: Intent = serde_json::from_str(&req.payload_json)
            .map_err(|_| DataError::InvalidInput("invalid replan intent".into()))?;
        if intent.input.target_node_id != req.node_id || intent.input.operation != req.operation {
            return Err(DataError::Conflict("replan intent mismatch".into()));
        }
        let pruned = admit_replan(&mut tx, &req.task_id, &intent.input).await?;
        use crate::repo::planner::replanning::{dag, verified};
        let affected = verified::affected_work(&mut tx, &req.node_id, &pruned)
            .await
            .map_err(dag::domain_to_data)?;
        if affected != intent.affected_work {
            return Err(DataError::Conflict(
                "affected verified proofs changed before reservation".into(),
            ));
        }
        if req.operation == "replan_node" {
            verified::bind_execution(
                &mut tx,
                req,
                &intent.input,
                intent.operation_id.as_deref(),
                &status,
                affected.as_deref(),
            )
            .await?;
        }
    } else if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > checked_at)
        || (formal
            && (req.verifier_target != "trusted"
                || node
                    .try_get::<Option<&str>, _>("lease_member_key")?
                    .is_some_and(|key| key != req.member_id)
                || node.try_get::<&str, _>("task_id")? != req.task_id))
        || current_epoch != req.lease_epoch
        || version != req.node_version
    {
        return Err(DataError::Conflict(format!(
            "stale or inactive lease for {}",
            req.operation
        )));
    }
    if !replan && session_deadline_at.is_some_and(|deadline| deadline <= checked_at) {
        return Err(DataError::Conflict(
            "lease session deadline has passed".into(),
        ));
    }
    let insert_sql = format!(
        "INSERT INTO external_verification_jobs (
            job_id, operation, node_id, task_id, node_version, lease_epoch,
            agent_id, member_id, authenticated_member, instance_session,
            submission_id, explicit_submission, request_digest, payload_json,
            verifier_target, verifier_request_id, verifier_request_json,
            status, pending, result_json, created_at, updated_at, lease_extension_until
         ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10,
            $11, $12, $13, $14,
            $15, $16, $17,
            'QUEUED', TRUE, NULL, $18, $18, $19
         )
         ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
         DO NOTHING
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let inserted = sqlx::query(&insert_sql)
        .bind(&req.job_id)
        .bind(&req.operation)
        .bind(&req.node_id)
        .bind(&req.task_id)
        .bind(req.node_version)
        .bind(req.lease_epoch)
        .bind(&req.agent_id)
        .bind(&req.member_id)
        .bind(&req.authenticated_member)
        .bind(&req.instance_session)
        .bind(&req.submission_id)
        .bind(req.explicit_submission)
        .bind(&req.request_digest)
        .bind(&req.payload_json)
        .bind(&req.verifier_target)
        .bind(&req.verifier_request_id)
        .bind(&req.verifier_request_json)
        .bind(req.now)
        .bind((!replan).then_some(req.now + req.lease_ttl_seconds.max(60.0)))
        .fetch_optional(&mut *tx)
        .await?;

    let outcome = if let Some(row) = inserted {
        if formal {
            sqlx::query(
                "UPDATE nodes SET status = 'VERIFYING', verifying_job_id = $2 WHERE node_id = $1",
            )
            .bind(&req.node_id)
            .bind(&req.job_id)
            .execute(&mut *tx)
            .await?;
        }
        if req.operation == "verify_draft" {
            if max_verify_attempts.is_some_and(|max| verify_attempts_used >= max) {
                return Err(DataError::Conflict(
                    "max_verify_attempts budget exhausted for this lease".into(),
                ));
            }
            sqlx::query("UPDATE nodes SET verify_attempts_used = verify_attempts_used + 1 WHERE node_id = $1")
                .bind(&req.node_id)
                .execute(&mut *tx)
                .await?;
        }
        ReserveExternalJobOutcome {
            record: decode_external_job(&row)?,
            inserted: true,
        }
    } else {
        let record = find_external_job_for_req_in_tx(&mut tx, req)
            .await?
            .ok_or_else(|| {
                DataError::Conflict("concurrent external verification job disappeared".into())
            })?;
        ReserveExternalJobOutcome {
            record,
            inserted: false,
        }
    };
    tx.commit().await?;
    Ok(outcome)
}

// Lock nodes before jobs, just like abort and settlement. The caller must roll
// this back if its request CAS loses. Never revive a lease that expired during
// the RPC or while waiting for the node lock, or credit a replacement holder.
async fn begin_request_update<'a>(
    repo: &'a PgRepositories,
    job_id: &str,
    request_id: &str,
    now: f64,
) -> Result<sqlx::Transaction<'a, sqlx::Postgres>, DataError> {
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    // Preparing an inline plan retains the placeholder. Its fallback may
    // transition directly to an acknowledged request via plan replacement.
    if request_id.starts_with("pending-") {
        return Ok(tx);
    }
    // Discover the gate keys via MVCC. Locking the job here would invert
    // the node -> job order used by abort, replacement and settlement.
    let target: Option<(String, String, String)> = sqlx::query_as(
        "SELECT node_id, member_id, agent_id FROM external_verification_jobs
         WHERE job_id = $1 AND pending AND lease_extension_until IS NOT NULL
           AND verifier_request_id LIKE 'pending-%'",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((node_id, member, agent)) = target else {
        return Ok(tx);
    };
    lock_claim_gates(&mut tx, &member, &agent, true).await?;
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
        .bind(&node_id)
        .fetch_optional(&mut *tx)
        .await?;

    // Re-read the job after waiting. Use the original submission clock, even
    // when a later status probe recovers an acknowledgement lost in transit.
    sqlx::query(
        "WITH credited AS (
            UPDATE nodes n
            SET initial_activity_deadline_at = NULL,
                lease_expires_at = LEAST(n.session_deadline_at,
                    GREATEST(n.lease_expires_at, j.lease_extension_until))
            FROM external_verification_jobs j
            WHERE j.job_id = $1 AND j.pending AND j.lease_extension_until IS NOT NULL
              AND j.verifier_request_id LIKE 'pending-%'
              AND j.node_id = $3 AND j.member_id = $4 AND j.agent_id = $5
              AND (n.lease_member_key IS NULL OR n.lease_member_key = j.member_id)
              AND n.node_id = j.node_id AND n.version = j.node_version
              AND n.lease_epoch = j.lease_epoch AND n.claimed_by = j.agent_id
              AND (n.status = 'LEASED' OR n.verifying_job_id = j.job_id)
              AND n.lease_expires_at > $2
              AND (n.session_deadline_at IS NULL OR n.session_deadline_at > $2)
            RETURNING n.node_id, n.lease_epoch, j.created_at
         )
         UPDATE contribution_sessions s
         SET last_activity_at = GREATEST(s.last_activity_at, c.created_at),
             active_seconds = GREATEST(0.0, GREATEST(s.last_activity_at, c.created_at) - s.started_at)
         FROM credited c
         WHERE s.node_id = c.node_id AND s.lease_epoch = c.lease_epoch AND s.outcome = 'ACTIVE'",
    )
    .bind(job_id)
    .bind(now + started.elapsed().as_secs_f64())
    .bind(node_id)
    .bind(member)
    .bind(agent)
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

pub(super) async fn replace_decomposition_plan(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    request_id: &str,
    request_json: &str,
    payload_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "UPDATE external_verification_jobs
         SET verifier_request_id = $3, verifier_request_json = $4,
             payload_json = $5, updated_at = $6
         WHERE job_id = $1 AND verifier_request_json = $2 AND pending
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let mut tx = begin_request_update(repo, &job.job_id, request_id, now).await?;
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(&job.verifier_request_json)
        .bind(request_id)
        .bind(request_json)
        .bind(payload_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    let job = decode_external_job(&row)?;
    tx.commit().await?;
    Ok(Some(job))
}

pub(super) async fn attach_external_job_request(
    repo: &PgRepositories,
    job_id: &str,
    verifier_request_id: &str,
    verifier_request_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "UPDATE external_verification_jobs
         SET verifier_request_id = $2, unconfirmed_since = NULL, unconfirmed_probes = 0,
             verifier_request_json = $3,
             updated_at = $4
         WHERE job_id = $1 AND pending = TRUE
           AND verifier_request_id LIKE 'pending-%' AND verifier_request_json = $3
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let mut tx = begin_request_update(repo, job_id, verifier_request_id, now).await?;
    let row = sqlx::query(&sql)
        .bind(job_id)
        .bind(verifier_request_id)
        .bind(verifier_request_json)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    let job = decode_external_job(&row)?;
    tx.commit().await?;
    Ok(Some(job))
}

pub(super) async fn get_external_job(
    repo: &PgRepositories,
    job_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn list_pending_external_jobs(
    repo: &PgRepositories,
    limit: i64,
    columns: &'static str,
) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let sql = format!(
        "SELECT {columns}
         FROM external_verification_jobs
         WHERE pending = TRUE
         ORDER BY updated_at ASC
         LIMIT $1"
    );
    let rows = sqlx::query(&sql)
        .bind(limit.clamp(1, 256))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter().map(decode_external_job).collect()
}

pub(super) async fn touch_external_job(
    repo: &PgRepositories,
    job_id: &str,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "UPDATE external_verification_jobs
         SET updated_at = $2, unconfirmed_since = NULL, unconfirmed_probes = 0
         WHERE job_id = $1 AND pending = TRUE",
    )
    .bind(job_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn claim_replan_resend(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    now: f64,
    cutoff: f64,
) -> Result<bool, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let claim = sqlx::query(
        "UPDATE external_verification_jobs SET replan_resend_at = $2, updated_at = $2
         WHERE job_id = $1 AND pending AND verifier_request_id LIKE 'pending-%'
           AND operation IN ('propose_replan', 'replan_node')
           AND verifier_request_json = $3
           AND COALESCE(replan_resend_at, created_at) < $4",
    )
    .bind(&job.job_id)
    .bind(now)
    .bind(&job.verifier_request_json)
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(claim.rows_affected() == 1)
}

pub(super) async fn commit_mock_decomposition(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
) -> Result<CommitDecompositionOutcome, DataError> {
    NodeWriteRepository::commit_decomposition(repo, commit_req).await
}
