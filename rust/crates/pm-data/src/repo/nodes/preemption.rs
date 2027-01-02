//! Two-phase preemption of long-held proof-node leases.

use super::claim;
use crate::{notify::emit_notify, DataError, PgRepositories, SkeletonEligibility};
use pm_domain::{ClaimNodeRequest, PreemptionRecord, RequestPreemption};
use sqlx::{postgres::PgRow, Row};

fn validate_prover_claim(req: &ClaimNodeRequest) -> Result<(), DataError> {
    // Never inherit planner privileges or the legacy empty-tier exemption.
    if req.planner_override || req.force_takeover || req.allowed_tiers.is_empty() {
        return Err(DataError::Forbidden(
            "preemption requires a tiered Prover claim".into(),
        ));
    }
    Ok(())
}

fn decode_request(row: &PgRow, notice_id: Option<i64>) -> Result<PreemptionRecord, DataError> {
    Ok(PreemptionRecord {
        request_id: row.try_get("request_id")?,
        task_id: None,
        node_id: row.try_get("node_id")?,
        lease_epoch: row.try_get("lease_epoch")?,
        original_member_key: row.try_get("original_member_key")?,
        original_agent_id: row.try_get("original_agent_id")?,
        requester_member_key: row.try_get("requester_member_key")?,
        requester_agent_id: row.try_get("requester_agent_id")?,
        requested_at: row.try_get("requested_at")?,
        grace_until: row.try_get("grace_until")?,
        claim_until: row.try_get("claim_until")?,
        status: row.try_get("status")?,
        notice_id,
        new_lease_epoch: row.try_get("new_lease_epoch")?,
    })
}

pub(super) async fn request_preemption(
    repo: &PgRepositories,
    request: &RequestPreemption,
    eligible: &SkeletonEligibility<'_>,
) -> Result<PreemptionRecord, DataError> {
    let req = &request.claim;
    validate_prover_claim(req)?;
    if !(request.hold_threshold_seconds.is_finite()
        && request.hold_threshold_seconds > 0.0
        && request.grace_seconds.is_finite()
        && request.grace_seconds > 0.0
        && request.claim_window_seconds.is_finite()
        && request.claim_window_seconds > 0.0)
    {
        return Err(DataError::InvalidInput(
            "preemption windows must be positive finite numbers".into(),
        ));
    }
    let mut tx = repo.pool.begin_read_write().await?;
    let target = claim::lock_target(&mut tx, req).await?;
    let node = &target.node;
    let status: &str = node.try_get("status")?;
    let expires_at: Option<f64> = node.try_get("lease_expires_at")?;
    if status != "LEASED" || !expires_at.is_some_and(|end| end > target.checked_at) {
        return Err(DataError::Conflict(format!(
            "preemption requires an active LEASED node (status={status})"
        )));
    }
    claim::check_dispatch(repo, &mut tx, req, &target, eligible).await?;
    let original_agent_id: String = node
        .try_get::<Option<String>, _>("claimed_by")?
        .ok_or_else(|| DataError::Conflict("LEASED node has no current holder".into()))?;
    let original_member_key: &str = node
        .try_get::<Option<&str>, _>("lease_member_key")?
        .ok_or_else(|| DataError::Conflict("LEASED node has no member identity".into()))?;
    if original_agent_id == req.agent_id || original_member_key == req.member_key {
        return Err(DataError::Conflict(
            "a member or agent cannot preempt its own lease".into(),
        ));
    }
    let started_at: Option<f64> = node.try_get("lease_started_at")?;
    let Some(started_at) = started_at else {
        return Err(DataError::Conflict(
            "continuous lease start is unavailable for this lease".into(),
        ));
    };
    if target.checked_at - started_at < request.hold_threshold_seconds {
        return Err(DataError::Conflict(format!(
            "continuous lease hold threshold not reached; retry after {:.0} seconds",
            (started_at + request.hold_threshold_seconds - target.checked_at)
                .max(0.0)
                .ceil()
        )));
    }

    // The confirmation window includes its upper bound. A different
    // epoch cannot keep the new holder blocked until that deadline.
    sqlx::query(
        "UPDATE lease_preemption_requests
         SET status = CASE WHEN claim_until < $2 THEN 'EXPIRED' ELSE 'INVALIDATED' END,
             executed_at = $2
         WHERE node_id = $1 AND status = 'PENDING'
           AND (claim_until < $2 OR lease_epoch <> $3 OR original_agent_id <> $4
                OR original_member_key <> $5)",
    )
    .bind(&req.node_id)
    .bind(target.checked_at)
    .bind(node.try_get::<i32, _>("lease_epoch")?)
    .bind(&original_agent_id)
    .bind(original_member_key)
    .execute(&mut *tx)
    .await?;
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM lease_preemption_requests
             WHERE node_id = $1 AND status = 'PENDING'
         )",
    )
    .bind(&req.node_id)
    .fetch_one(&mut *tx)
    .await?
    {
        return Err(DataError::Conflict(
            "another preemption request is already active for this node".into(),
        ));
    }

    let grace_until = target.checked_at + request.grace_seconds;
    let claim_until = grace_until + request.claim_window_seconds;
    let request = sqlx::query(
        "INSERT INTO lease_preemption_requests(
             node_id, lease_epoch, original_member_key, original_agent_id,
             requester_member_key, requester_agent_id, requested_at,
             grace_until, claim_until
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
         RETURNING request_id, node_id, lease_epoch, original_member_key,
                   original_agent_id, requester_member_key, requester_agent_id,
                   requested_at, grace_until, claim_until, status, new_lease_epoch",
    )
    .bind(&req.node_id)
    .bind(node.try_get::<i32, _>("lease_epoch")?)
    .bind(original_member_key)
    .bind(&original_agent_id)
    .bind(&req.member_key)
    .bind(&req.agent_id)
    .bind(target.checked_at)
    .bind(grace_until)
    .bind(claim_until)
    .fetch_one(&mut *tx)
    .await?;
    let request_id: i64 = request.try_get("request_id")?;
    let task_id: String = node.try_get("task_id")?;
    let body = format!(
        "Lease preemption requested for node {}. Grace period ends at {:.3}. Submit a proof or release the lease before then. Formal preemption window ends at {:.3}.",
        req.node_id, grace_until, claim_until
    );
    let notice_id: i64 = sqlx::query_scalar(
        "INSERT INTO global_notices(
             publisher, request_key, audience, body, level, public, action,
             task_id, created_at, starts_at, expires_at, deadline, recipient
         ) VALUES ('system:lease-preemption', $1, 'agent', $2, 'critical', 0,
                   'inform', $3, $4, $4, $5, $6, $7)
         RETURNING id",
    )
    .bind(format!("request-{request_id}"))
    .bind(body)
    .bind(&task_id)
    .bind(target.checked_at)
    .bind(claim_until)
    .bind(grace_until)
    .bind(&original_agent_id)
    .fetch_one(&mut *tx)
    .await?;

    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("lease_preemption_requested:{}", req.node_id),
    )
    .await?;
    tx.commit().await?;
    let mut result = decode_request(&request, Some(notice_id))?;
    result.task_id = Some(task_id);
    Ok(result)
}

pub(super) async fn execute_preemption(
    repo: &PgRepositories,
    req: &ClaimNodeRequest,
    eligible: &SkeletonEligibility<'_>,
) -> Result<PreemptionRecord, DataError> {
    validate_prover_claim(req)?;
    let mut tx = repo.pool.begin_read_write().await?;
    let target = claim::lock_target(&mut tx, req).await?;
    let node = &target.node;
    // Lock the caller's pending request before deciding its terminal state.
    let request = sqlx::query(
        "SELECT request_id, node_id, lease_epoch, original_member_key,
                original_agent_id, requester_member_key, requester_agent_id,
                requested_at, grace_until, claim_until, status, new_lease_epoch
         FROM lease_preemption_requests
         WHERE node_id = $1 AND requester_member_key = $2
           AND requester_agent_id = $3 AND status = 'PENDING'
         FOR UPDATE",
    )
    .bind(&req.node_id)
    .bind(&req.member_key)
    .bind(&req.agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(request) = request else {
        return Err(DataError::Conflict(
            "no active preemption request exists for this node or it has expired".into(),
        ));
    };
    let grace_until: f64 = request.try_get("grace_until")?;
    let claim_until: f64 = request.try_get("claim_until")?;
    if target.checked_at > claim_until {
        sqlx::query(
            "UPDATE lease_preemption_requests SET status='EXPIRED', executed_at=$2
             WHERE request_id=$1",
        )
        .bind(request.try_get::<i64, _>("request_id")?)
        .bind(target.checked_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(DataError::Conflict(
            "preemption confirmation window has expired".into(),
        ));
    }

    let node_status: String = node.try_get("status")?;
    let node_epoch: i32 = node.try_get("lease_epoch")?;
    let node_holder: Option<String> = node.try_get("claimed_by")?;
    let node_member: Option<String> = node.try_get("lease_member_key")?;
    let node_expiry: Option<f64> = node.try_get("lease_expires_at")?;
    let original_epoch: i32 = request.try_get("lease_epoch")?;
    let original_holder: String = request.try_get("original_agent_id")?;
    let original_member: String = request.try_get("original_member_key")?;
    if node_status != "LEASED"
        || node_epoch != original_epoch
        || node_holder.as_deref() != Some(original_holder.as_str())
        || node_member.as_deref() != Some(original_member.as_str())
        || !node_expiry.is_some_and(|end| end > target.checked_at)
    {
        sqlx::query(
            "UPDATE lease_preemption_requests SET status='INVALIDATED', executed_at=$2
             WHERE request_id=$1",
        )
        .bind(request.try_get::<i64, _>("request_id")?)
        .bind(target.checked_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(DataError::Conflict(format!(
            "preemption request invalid: original lease changed or ended (status={node_status})"
        )));
    }
    if target.checked_at < grace_until {
        return Err(DataError::Conflict(format!(
            "preemption grace period is active; retry after {:.0} seconds",
            (grace_until - target.checked_at).ceil()
        )));
    }
    let policy = claim::check_dispatch(repo, &mut tx, req, &target, eligible).await?;
    sqlx::query(
        "UPDATE contribution_sessions
         SET outcome='PREEMPTED', ended_at=$1,
             active_seconds=GREATEST(0.0, last_activity_at - started_at)
         WHERE node_id=$2 AND lease_epoch=$3 AND outcome='ACTIVE'",
    )
    .bind(target.checked_at)
    .bind(&req.node_id)
    .bind(original_epoch)
    .execute(&mut *tx)
    .await?;

    let lease = claim::start_lease(
        &mut tx,
        req,
        &target,
        &policy,
        Some(&original_member),
        repo.points_startup_mode(),
        repo.points_writer_configured(),
    )
    .await?;
    let new_epoch = lease.lease_epoch;
    sqlx::query(
        "INSERT INTO node_contributor_changes(
             node_id,task_id,actor,old_contributor,new_contributor,reason,at
         ) VALUES ($1,$2,$3,$4,$5,'lease_preempted',$6)",
    )
    .bind(&req.node_id)
    .bind(&lease.task_id)
    .bind(&req.member_key)
    .bind(&original_holder)
    .bind(&req.member_key)
    .bind(target.checked_at)
    .execute(&mut *tx)
    .await?;
    let request_id: i64 = request.try_get("request_id")?;
    sqlx::query(
        "UPDATE lease_preemption_requests
         SET status='EXECUTED', executed_at=$2, new_lease_epoch=$3
         WHERE request_id=$1",
    )
    .bind(request_id)
    .bind(target.checked_at)
    .bind(new_epoch)
    .execute(&mut *tx)
    .await?;
    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("node_preempted:{}", req.node_id),
    )
    .await?;
    tx.commit().await?;
    let mut result = decode_request(&request, None)?;
    result.task_id = Some(lease.task_id);
    result.status = "EXECUTED".into();
    result.new_lease_epoch = Some(new_epoch);
    Ok(result)
}
