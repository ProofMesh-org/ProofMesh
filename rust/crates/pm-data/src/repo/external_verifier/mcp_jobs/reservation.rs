use super::super::helpers::{
    decode_external_job, find_external_job_for_req_in_tx, SELECT_EXTERNAL_JOB_COLUMNS,
};
use crate::repo::nodes::member_quota::{lease_now, lock_claim_gates};
use crate::{DataError, PgRepositories};
use pm_domain::{
    CreateExternalVerificationJobRequest, ReplanPreflightRequest, ReserveExternalJobOutcome,
};
use sqlx::Row;

/// Both reservation and approval lock the target first. After waiting for
/// a concurrent task writer, use a fresh READ COMMITTED statement to
/// recompute the prune set and byte budget before admitting a new attempt.
pub(in crate::repo::external_verifier) async fn admit_replan(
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

pub(in crate::repo::external_verifier) async fn reserve_external_job(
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

    let replan = pm_domain::is_replan_verification_job(&req.operation);
    let checked_at = lease_now(&mut tx, req.now + started.elapsed().as_secs_f64()).await?;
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
    let verifier_channel = if req.verifier_channel.is_empty() {
        "default"
    } else {
        req.verifier_channel.as_str()
    };
    if !matches!(verifier_channel, "default" | "pmev") {
        return Err(DataError::InvalidInput(
            "verifier_channel must be \"default\" or \"pmev\"".into(),
        ));
    }
    if req.is_pmev_large_job() {
        let (max_member_large, max_global_dag) = repo.pmev_inflight_limits();
        // Serialize concurrent PMEV large-job admissions AFTER holding `nodes FOR UPDATE`
        // so READ COMMITTED counts are strictly race-free and AB-BA deadlock is impossible.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('pmev_grayscale_inflight_gate'))")
            .execute(&mut *tx)
            .await?;
        let member_inflight: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM external_verification_jobs
             WHERE pending = TRUE
               AND verifier_channel = 'pmev'
               AND member_id = $1
               AND COALESCE((payload_meta->>'is_large_job')::boolean, FALSE)",
        )
        .bind(&req.member_id)
        .fetch_one(&mut *tx)
        .await?;
        if member_inflight >= max_member_large {
            return Err(DataError::TooManyRequests(format!(
                "{}: member {} already has {} in-flight PMEV large job(s) (limit {})",
                pm_domain::PMEV_INFLIGHT_LIMIT_CODE,
                req.member_id,
                member_inflight,
                max_member_large
            )));
        }
        if req.is_pmev_multifile() {
            let global_dag_inflight: i64 = sqlx::query_scalar(
                "SELECT count(*)
                 FROM external_verification_jobs
                 WHERE pending = TRUE
                   AND verifier_channel = 'pmev'
                   AND COALESCE((payload_meta->>'is_multifile')::boolean, FALSE)",
            )
            .fetch_one(&mut *tx)
            .await?;
            if global_dag_inflight >= max_global_dag {
                return Err(DataError::TooManyRequests(format!(
                    "{}: cluster already has {} in-flight PMEV multi-file DAG job(s) (limit {})",
                    pm_domain::PMEV_INFLIGHT_LIMIT_CODE,
                    global_dag_inflight,
                    max_global_dag
                )));
            }
        }
    }
    let insert_sql = format!(
        "INSERT INTO external_verification_jobs (
            job_id, operation, node_id, task_id, node_version, lease_epoch,
            agent_id, member_id, authenticated_member, instance_session,
            submission_id, explicit_submission, request_digest, payload_json,
            verifier_channel, payload_zst, payload_meta,
            verifier_target, verifier_request_id, verifier_request_json,
            status, pending, result_json, created_at, updated_at, lease_extension_until
         ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10,
            $11, $12, $13, $14,
            $15, $16, $17,
            $18, $19, $20,
            'QUEUED', TRUE, NULL, $21, $21, $22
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
        .bind(verifier_channel)
        .bind(&req.payload_zst)
        .bind(&req.payload_meta)
        .bind(&req.verifier_target)
        .bind(&req.verifier_request_id)
        .bind(&req.verifier_request_json)
        .bind(checked_at)
        .bind((!replan).then_some(checked_at + req.lease_ttl_seconds.max(60.0)))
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
