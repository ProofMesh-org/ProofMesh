use super::super::{
    capped_expiry, current_schedule_policy, decode_claimed_lease, decode_json_vec,
    member_quota::{self, lease_now},
    schedule_permits_task, CAS_CLAIM_NODE, INSERT_CONTRIBUTION_SESSION,
};
use super::sql::{
    apply_claim_budgets, EXPIRE_ACTIVE_SESSION_FOR_NODE, FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE,
    HAS_ACTIVE_CHILD, LOCK_NODE_FOR_CLAIM, LOCK_TASK_FOR_CLAIM_SHARE,
};
use super::{
    dependencies_ready, initial_claim_expiries, retry_after_seconds, task_permits_claim,
    LockedTarget,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::{PgConnection, Row};
use std::time::Instant;

pub(in crate::repo::nodes) async fn claim_node(
    repo: &PgRepositories,
    req: &ClaimNodeRequest,
    eligible: &crate::SkeletonEligibility<'_>,
) -> Result<ClaimedNodeLease, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let target = lock_target(&mut tx, req).await?;
    let row = &target.node;
    let node_status: String = row.try_get("status")?;
    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let expired_lease =
        node_status == "LEASED" && lease_expires_at.is_some_and(|exp| exp <= target.checked_at);
    let active_takeover =
        req.force_takeover && req.planner_override && node_status == "LEASED" && !expired_lease;
    if node_status != "OPEN" && !expired_lease && !active_takeover {
        return Err(DataError::Conflict(format!(
            "node {} is not claimable (status={})",
            req.node_id, node_status
        )));
    }

    let policy = check_dispatch(repo, &mut tx, req, &target, eligible).await?;
    if expired_lease {
        sqlx::query(EXPIRE_ACTIVE_SESSION_FOR_NODE)
            .bind(target.checked_at)
            .bind(&req.node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;
    } else if active_takeover {
        sqlx::query(FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE)
            .bind(target.checked_at)
            .bind(&req.node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;
    }

    let lease = start_lease(
        &mut tx,
        req,
        &target,
        &policy,
        None,
        repo.points_startup_mode(),
        repo.points_writer_configured(),
    )
    .await?;
    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("node_claimed:{}", lease.node_id),
    )
    .await?;
    tx.commit().await?;
    let init_deadline = lease.initial_activity_deadline_at;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.claim.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(lease.task_id.as_str()))
            .node_id(Some(lease.node_id.as_str()))
            .lease_epoch(Some(lease.lease_epoch))
            .member_id(Some(req.member_key.as_str()))
            .transition(Some(node_status.as_str()), Some("LEASED"))
            .anomaly_if(
                init_deadline.is_some_and(|dl| lease.lease_expires_at > dl + 1.0),
                "init_deadline_uncapped",
            )
            .detail_kv("mode", json!("claim_node"))
            .detail_kv("expired_lease", json!(expired_lease))
            .detail_kv("next_expiry", json!(lease.lease_expires_at))
            .detail_kv("init_deadline", json!(init_deadline));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(lease)
}

// All targeted claims, including both preemption phases, acquire the same
// member and instance gates before locking the node and its task.
pub(in crate::repo::nodes) async fn lock_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &ClaimNodeRequest,
) -> Result<LockedTarget, DataError> {
    if crate::repo::account::member_removed(tx, &req.member_key).await? {
        return Err(DataError::Conflict("member removed".into()));
    }

    if req.planner_override {
        // Direct planner overrides bypass the instance gate, never member capacity.
        if let Some(limit) = req.max_active_leases_per_member {
            member_quota::lock_member(tx, &req.member_key).await?;
            member_quota::check_locked_limit(tx, &req.member_key, limit, req.now).await?;
        }
    } else {
        member_quota::enforce_claim_gates(
            tx,
            &req.member_key,
            &req.agent_id,
            req.max_active_leases_per_member,
            req.now,
        )
        .await?;
    }
    // Lock the target `nodes` row first, then `tasks` FOR SHARE in canonical
    // `prover_instances -> nodes -> tasks` order so concurrent pause/archive
    // writes serialize cleanly without AB-BA deadlock.
    let row = sqlx::query(LOCK_NODE_FOR_CLAIM)
        .bind(&req.node_id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = row.try_get("task_id")?;
    let task_row = sqlx::query(LOCK_TASK_FOR_CLAIM_SHARE)
        .bind(&task_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("task {task_id}")))?;
    Ok(LockedTarget {
        checked_at: lease_now(tx, req.now).await?,
        node: row,
        task: task_row,
    })
}

pub(in crate::repo::nodes) async fn check_dispatch(
    repo: &PgRepositories,
    tx: &mut PgConnection,
    req: &ClaimNodeRequest,
    target: &LockedTarget,
    eligible: &crate::SkeletonEligibility<'_>,
) -> Result<SchedulePolicyRecord, DataError> {
    let row = &target.node;
    let task_row = &target.task;
    let task_id: String = row.try_get("task_id")?;
    let policy = current_schedule_policy(tx, target.checked_at).await?;
    let task_status: String = task_row.try_get("status")?;
    let dispatch_enabled: i32 = task_row.try_get("dispatch_enabled")?;
    let node_status: &str = row.try_get("status")?;
    let dispatch_paused: i32 = row.try_get("dispatch_paused")?;
    let version: i32 = row.try_get("version")?;

    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let depends_raw: String = row.try_get("depends_on")?;
    let depends_on = decode_json_vec(&depends_raw)?;

    if !req.planner_override && !schedule_permits_task(&policy, &task_id) {
        return Err(DataError::Conflict(format!(
            "dispatch is restricted by schedule mode '{}'",
            policy.mode
        )));
    }
    if !task_permits_claim(&task_status, dispatch_enabled, req.planner_override) {
        return Err(DataError::Conflict(
            "task dispatch is disabled or paused".into(),
        ));
    }
    if !req.planner_override && dispatch_paused != 0 {
        return Err(DataError::Conflict("node dispatch is paused".into()));
    }

    if !req.permits_minimum(row.try_get("min_tier")?) {
        return Err(DataError::Conflict(
            "model does not meet node minimum tier".into(),
        ));
    }

    if !req.planner_override && req.allowed_tiers == ["C"] {
        let denied = || {
            DataError::Conflict(
                "C/U models require a non-hard version-1 hole from a higher-tier skeleton".into(),
            )
        };
        if version != 1 || row.try_get::<&str, _>("difficulty")? == "hard" {
            return Err(denied());
        }
        let receipts = crate::repo::list::<SkeletonHoleReceipt>(
            tx,
            sqlx::query(crate::repo::cluster::SKELETON_HOLES).bind([task_id.as_str()].as_slice()),
        )
        .await?;
        if !receipts.iter().any(eligible) {
            return Err(denied());
        }
    }

    let has_active_child: bool = sqlx::query_scalar(HAS_ACTIVE_CHILD)
        .bind(&req.node_id)
        .fetch_one(&mut *tx)
        .await?;
    if has_active_child {
        return Err(DataError::Conflict(
            "parent node with active children cannot be claimed".into(),
        ));
    }

    if !dependencies_ready(tx, &depends_on).await? {
        return Err(DataError::Conflict(
            "node dependencies are not yet verified or decomposed".into(),
        ));
    }

    // The node lock serializes this read with every release. Even before
    // the sweeper runs, an expired lease has already started its cooldown.
    if !req.planner_override
        && repo.lease_reclaim_cooldown_secs > 0
        && (row.try_get::<Option<&str>, _>("lease_member_key")? == Some(&req.member_key)
            || row.try_get::<Option<&str>, _>("lease_cooldown_member_key")?
                == Some(&req.member_key))
    {
        let released_at = if row.try_get::<Option<&str>, _>("lease_cooldown_member_key")?
            == Some(&req.member_key)
        {
            row.try_get("lease_cooldown_started_at")?
        } else if node_status == "LEASED"
            && lease_expires_at.is_some_and(|end| end <= target.checked_at)
        {
            lease_expires_at
        } else {
            row.try_get("lease_released_at")?
        };
        if let Some(seconds) = released_at.and_then(|at| {
            retry_after_seconds(
                at + f64::from(repo.lease_reclaim_cooldown_secs),
                target.checked_at,
            )
        }) {
            return Err(DataError::ReclaimCooldown(seconds));
        }
    }

    Ok(policy)
}

// The caller has checked the source state under the node lock. Only a
// preemption carries the displaced member's cooldown into the new epoch.
pub(in crate::repo::nodes) async fn start_lease(
    tx: &mut PgConnection,
    req: &ClaimNodeRequest,
    target: &LockedTarget,
    policy: &SchedulePolicyRecord,
    preempted_member: Option<&str>,
    settlement_mode: &'static str,
    writer_configured: bool,
) -> Result<ClaimedNodeLease, DataError> {
    let row = &target.node;
    let task_id: &str = row.try_get("task_id")?;
    let version: i32 = row.try_get("version")?;
    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    let requested_expiry = target.checked_at + req.lease_ttl_seconds;
    let next_expiry = if req.planner_override {
        requested_expiry
    } else {
        capped_expiry(policy, task_id, requested_expiry)
    };
    let (lease_expiry, init_deadline) = initial_claim_expiries(
        target.checked_at,
        next_expiry,
        req.initial_activity_ttl_seconds,
        req.planner_override,
    );

    let updated = sqlx::query(CAS_CLAIM_NODE)
        .bind(&req.agent_id)
        .bind(&req.model_id)
        .bind(&req.model_family)
        .bind(&req.harness)
        .bind(&req.harness_version)
        .bind(lease_expiry)
        .bind(init_deadline)
        .bind(&req.node_id)
        .bind(version)
        .bind(lease_epoch)
        .bind(&req.member_key)
        .bind(target.checked_at)
        .bind(preempted_member)
        .bind(settlement_mode)
        .bind(writer_configured)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(claimed_row) = updated else {
        return Err(DataError::Conflict(
            "concurrent modification on target node".into(),
        ));
    };
    let claimed_row = apply_claim_budgets(
        tx,
        claimed_row,
        target.checked_at,
        req.available_minutes,
        req.max_verify_attempts,
    )
    .await?;
    let lease = decode_claimed_lease(&claimed_row)?;

    sqlx::query(INSERT_CONTRIBUTION_SESSION)
        .bind(&lease.task_id)
        .bind(&lease.node_id)
        .bind(lease.version)
        .bind(lease.lease_epoch)
        .bind(&req.agent_id)
        .bind(&req.member_key)
        .bind(&req.model_id)
        .bind(&req.model_family)
        .bind(&req.harness)
        .bind(&req.harness_version)
        .bind(target.checked_at)
        .execute(&mut *tx)
        .await?;

    Ok(lease)
}
