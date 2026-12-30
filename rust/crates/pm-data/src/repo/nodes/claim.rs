//! Lease claiming, renewal, checkpointing, failure reporting, notes, presence,
//! and ascending-order row-lock helpers (`pm-data::repo::nodes::claim`).

mod handoff;
mod lease;
mod notes;
mod sql;
#[cfg(test)]
mod tests;

pub(super) use handoff::{record_or_replay_submission_receipt, report_failure, save_checkpoint};
pub(super) use lease::{get_lease_status, list_active_leases, list_open_nodes, renew_lease};
pub(super) use notes::{list_notes, lock_nodes_ascending, post_note, report_presence};
use sql::{
    apply_claim_budgets, select_next_claim_candidate_batch, update_claimed_next_node,
    COUNT_UNSATISFIED_DEPS, EXPIRE_ACTIVE_SESSION_FOR_NODE, FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE,
    HAS_ACTIVE_CHILD, LOCK_NODE_FOR_CLAIM, LOCK_TASK_FOR_CLAIM_SHARE,
};

use super::{
    capped_expiry, current_schedule_policy, decode_claimed_lease, decode_json_vec,
    member_quota::lease_now, schedule_permits_task, CAS_CLAIM_NODE, INSERT_CONTRIBUTION_SESSION,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::{postgres::PgRow, PgConnection, Row};
use std::time::Instant;

// Bound the lock query without truncating the ranked queue. Busy or stale
// batches fall through in order under the same member quota lock.
const CLAIM_CANDIDATE_BATCH_SIZE: usize = 128;

fn retry_after_seconds(retry_at: f64, now: f64) -> Option<u64> {
    (retry_at > now).then_some((retry_at - now).ceil() as u64)
}

pub(super) fn initial_claim_expiries(
    now: f64,
    capped_lease_expiry: f64,
    initial_activity_ttl_seconds: f64,
    planner_override: bool,
) -> (f64, Option<f64>) {
    if planner_override || initial_activity_ttl_seconds <= 0.0 {
        return (capped_lease_expiry, None);
    }
    let init_deadline = (now + initial_activity_ttl_seconds).min(capped_lease_expiry);
    (init_deadline, Some(init_deadline))
}

pub(super) const DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS: f64 = 1800.0;

pub(super) fn effective_checkpoint_lease_ttl(lease_ttl_seconds: Option<f64>) -> f64 {
    lease_ttl_seconds
        .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
        .unwrap_or(DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS)
}

pub(super) fn compute_renew_expiry(
    now: f64,
    lease_ttl_seconds: f64,
    old_expiry: Option<f64>,
    initial_deadline: Option<f64>,
    planner_override: bool,
    capped_expiry_value: f64,
    session_deadline: Option<f64>,
) -> f64 {
    let mut next_expiry = if planner_override {
        old_expiry.map_or(now + lease_ttl_seconds, |old| {
            old.max(now + lease_ttl_seconds)
        })
    } else {
        capped_expiry_value
    };
    if !planner_override {
        if let Some(init_dl) = initial_deadline {
            // Do not extend past the initial-activity window before first
            // substantive activity, and never shrink a pre-existing lease whose
            // expiry was already beyond `init_dl`.
            let cap = old_expiry.map_or(init_dl, |old| init_dl.max(old));
            next_expiry = next_expiry.min(cap);
        }
    }
    if let Some(deadline) = session_deadline {
        next_expiry = next_expiry.min(deadline);
    }
    next_expiry
}

pub(super) fn compute_checkpoint_keep_lease_expiry(
    now: f64,
    old_expiry: Option<f64>,
    initial_deadline_after: Option<f64>,
    capped_proposed_expiry: f64,
    session_deadline: Option<f64>,
) -> f64 {
    let mut next_expiry = old_expiry.unwrap_or(now).max(capped_proposed_expiry);
    if let Some(init_dl) = initial_deadline_after {
        // Blank checkpoints do not clear the initial-activity window and must
        // not bypass it, while never shrinking an already longer lease.
        let cap = old_expiry.map_or(init_dl, |old| init_dl.max(old));
        next_expiry = next_expiry.min(cap);
    }
    if let Some(deadline) = session_deadline {
        next_expiry = next_expiry.min(deadline);
    }
    next_expiry
}

pub(super) fn task_permits_claim(
    status: &str,
    dispatch_enabled: i32,
    planner_override: bool,
) -> bool {
    status == "ACTIVE" && (planner_override || dispatch_enabled != 0)
}

pub(super) async fn dependencies_ready(
    db: &mut sqlx::PgConnection,
    depends_on: &[String],
) -> Result<bool, DataError> {
    if depends_on.is_empty() {
        return Ok(true);
    }
    let unsatisfied: i64 = sqlx::query_scalar(COUNT_UNSATISFIED_DEPS)
        .bind(depends_on)
        .fetch_one(db)
        .await?;
    Ok(unsatisfied == 0)
}

pub(super) fn task_matches_claim_policy(
    task_status: &str,
    dispatch_enabled: i32,
    tags_raw: &str,
    required_tags: &[String],
) -> Result<bool, DataError> {
    if !task_permits_claim(task_status, dispatch_enabled, false) {
        return Ok(false);
    }
    if required_tags.is_empty() {
        return Ok(true);
    }
    let tags = decode_json_vec(tags_raw)?;
    Ok(required_tags
        .iter()
        .all(|required| tags.iter().any(|tag| tag == required)))
}

pub(super) async fn claim_node(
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
            .bind(req.now)
            .bind(&req.node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;
    } else if active_takeover {
        sqlx::query(FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE)
            .bind(req.now)
            .bind(&req.node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;
    }

    let lease = start_lease(&mut tx, req, &target, &policy, None).await?;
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

pub(super) struct LockedTarget {
    pub node: PgRow,
    pub checked_at: f64,
    task: PgRow,
}

// All targeted claims, including both preemption phases, acquire the same
// member and instance gates before locking the node and its task.
pub(super) async fn lock_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &ClaimNodeRequest,
) -> Result<LockedTarget, DataError> {
    if crate::repo::account::member_removed(tx, &req.member_key).await? {
        return Err(DataError::Conflict("member removed".into()));
    }

    if req.planner_override {
        // Direct planner overrides bypass the instance gate, never member capacity.
        if let Some(limit) = req.max_active_leases_per_member {
            super::member_quota::lock_member(tx, &req.member_key).await?;
            super::member_quota::check_locked_limit(tx, &req.member_key, limit, req.now).await?;
        }
    } else {
        super::member_quota::enforce_claim_gates(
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

pub(super) async fn check_dispatch(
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
        let receipts = super::super::list::<SkeletonHoleReceipt>(
            tx,
            sqlx::query(super::super::cluster::SKELETON_HOLES).bind([task_id.as_str()].as_slice()),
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
pub(super) async fn start_lease(
    tx: &mut PgConnection,
    req: &ClaimNodeRequest,
    target: &LockedTarget,
    policy: &SchedulePolicyRecord,
    preempted_member: Option<&str>,
) -> Result<ClaimedNodeLease, DataError> {
    let row = &target.node;
    let task_id: &str = row.try_get("task_id")?;
    let version: i32 = row.try_get("version")?;
    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    let next_expiry = if req.planner_override {
        req.now + req.lease_ttl_seconds
    } else {
        capped_expiry(policy, task_id, req.now + req.lease_ttl_seconds)
    };
    let (lease_expiry, init_deadline) = initial_claim_expiries(
        req.now,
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
        .bind(req.now)
        .bind(preempted_member)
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
        .bind(req.now)
        .execute(&mut *tx)
        .await?;

    Ok(lease)
}

pub(super) async fn claim_next_node(
    repo: &PgRepositories,
    req: &ClaimNextNodeRequest,
) -> Result<Option<ClaimedNodeLease>, DataError> {
    let started = Instant::now();
    let mut exclude_task_ids = req.exclude_task_ids.clone();
    let next_expiry = req.now + req.lease_ttl_seconds;
    let (lease_expiry, init_deadline) = initial_claim_expiries(
        req.now,
        next_expiry,
        req.initial_activity_ttl_seconds,
        false,
    );

    loop {
        let mut tx = repo.pool.begin_read_write().await?;
        if crate::repo::account::member_removed(&mut tx, &req.member_key).await? {
            return Err(DataError::Conflict("member removed".into()));
        }
        let policy = current_schedule_policy(&mut tx, req.now).await?;
        if policy.mode == "pause" {
            tx.commit().await?;
            return Ok(None);
        }
        let checked_at = super::member_quota::enforce_claim_gates(
            &mut tx,
            &req.member_key,
            &req.agent_id,
            req.max_active_leases_per_member,
            req.now,
        )
        .await?;
        let mut task_ids = req.task_ids.as_deref();
        if let ("focus", Some(focused)) = (policy.mode.as_str(), policy.task_id.as_ref()) {
            if task_ids.is_some_and(|ids| !ids.contains(focused))
                || exclude_task_ids.iter().any(|id| id == focused)
            {
                tx.commit().await?;
                return Ok(None);
            }
            task_ids = Some(std::slice::from_ref(focused));
        }

        let mut candidate = None;
        let mut earliest_retry: Option<f64> = None;
        for batch in req.candidates.chunks(CLAIM_CANDIDATE_BATCH_SIZE) {
            let Some(row) = select_next_claim_candidate_batch(
                &mut tx,
                batch,
                req,
                task_ids,
                &exclude_task_ids,
                checked_at,
                repo.lease_reclaim_cooldown_secs,
            )
            .await?
            else {
                continue;
            };
            if let Some(at) = row.try_get::<Option<f64>, _>("retry_at")? {
                earliest_retry = Some(earliest_retry.map_or(at, |previous| previous.min(at)));
                continue;
            }
            candidate = Some(row);
            break;
        }
        let Some(candidate) = candidate else {
            tx.commit().await?;
            if let Some(seconds) = earliest_retry.and_then(|at| retry_after_seconds(at, checked_at))
            {
                return Err(DataError::ReclaimCooldown(seconds));
            }
            return Ok(None);
        };

        let node_id: String = candidate.try_get("node_id")?;
        let task_id: String = candidate.try_get("task_id")?;
        let version: i32 = candidate.try_get("version")?;
        let lease_epoch: i32 = candidate.try_get("lease_epoch")?;

        // Lock `tasks` FOR SHARE strictly AFTER locking `nodes` (`nodes -> tasks`)
        // to fence against concurrent task pause, archive, or tag changes before
        // mutating `nodes`. If the task became ineligible, roll back to release
        // all locks cleanly and retry excluding `task_id`.
        let task_row = sqlx::query(LOCK_TASK_FOR_CLAIM_SHARE)
            .bind(&task_id)
            .fetch_optional(&mut *tx)
            .await?;
        let task_eligible = match task_row {
            Some(row) => {
                let status: String = row.try_get("status")?;
                let dispatch_enabled: i32 = row.try_get("dispatch_enabled")?;
                let tags_raw: String = row.try_get("tags")?;
                task_matches_claim_policy(&status, dispatch_enabled, &tags_raw, &req.required_tags)?
            }
            None => false,
        };
        if !task_eligible {
            tx.rollback().await?;
            if exclude_task_ids.iter().any(|id| id == &task_id) {
                return Ok(None);
            }
            exclude_task_ids.push(task_id);
            continue;
        }

        let row = update_claimed_next_node(
            &mut tx,
            &node_id,
            version,
            lease_epoch,
            req,
            lease_expiry,
            init_deadline,
        )
        .await?
        .ok_or_else(|| DataError::Conflict("concurrent modification on target node".into()))?;
        let checked_at = lease_now(&mut tx, req.now).await?;
        let row = apply_claim_budgets(
            &mut tx,
            row,
            checked_at,
            req.available_minutes,
            req.max_verify_attempts,
        )
        .await?;
        let lease = decode_claimed_lease(&row)?;
        // The preview treats expired leases as OPEN. End the previous contribution
        // epoch before inserting the newly claimed active session.
        sqlx::query(EXPIRE_ACTIVE_SESSION_FOR_NODE)
            .bind(req.now)
            .bind(&lease.node_id)
            .bind(lease.lease_epoch - 1)
            .execute(&mut *tx)
            .await?;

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
            .bind(req.now)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &repo.notify_channel,
            &format!("node_claimed:{}", lease.node_id),
        )
        .await?;
        tx.commit().await?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.claim.done")
                .outcome(CheckpointOutcome::Ok)
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .task_id(Some(lease.task_id.as_str()))
                .node_id(Some(lease.node_id.as_str()))
                .lease_epoch(Some(lease.lease_epoch))
                .member_id(Some(req.member_key.as_str()))
                .transition(Some("OPEN"), Some("LEASED"))
                .anomaly_if(
                    init_deadline.is_some_and(|dl| lease.lease_expires_at > dl + 1.0),
                    "init_deadline_uncapped",
                )
                .detail_kv("mode", json!("claim_next_node"))
                .detail_kv("schedule_mode", json!(policy.mode))
                .detail_kv("next_expiry", json!(lease_expiry))
                .detail_kv("init_deadline", json!(init_deadline));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        return Ok(Some(lease));
    }
}
