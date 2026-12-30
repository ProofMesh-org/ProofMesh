use super::super::{
    current_schedule_policy, decode_claimed_lease,
    member_quota::{self, lease_now},
    INSERT_CONTRIBUTION_SESSION,
};
use super::sql::{
    apply_claim_budgets, select_next_claim_candidate_batch, update_claimed_next_node,
    EXPIRE_ACTIVE_SESSION_FOR_NODE, LOCK_TASK_FOR_CLAIM_SHARE,
};
use super::{initial_claim_expiries, retry_after_seconds, task_matches_claim_policy};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

// Bound the lock query without truncating the ranked queue. Busy or stale
// batches fall through in order under the same member quota lock.
const CLAIM_CANDIDATE_BATCH_SIZE: usize = 128;

pub(in crate::repo::nodes) async fn claim_next_node(
    repo: &PgRepositories,
    req: &ClaimNextNodeRequest,
) -> Result<Option<ClaimedNodeLease>, DataError> {
    let started = Instant::now();
    let mut exclude_task_ids = req.exclude_task_ids.clone();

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
        let checked_at = member_quota::enforce_claim_gates(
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

        // The task lock can block after candidate selection. Start the lease
        // and its contribution session from a single fresh primary timestamp.
        let checked_at = lease_now(&mut tx, req.now).await?;
        let (lease_expiry, init_deadline) = initial_claim_expiries(
            checked_at,
            checked_at + req.lease_ttl_seconds,
            req.initial_activity_ttl_seconds,
            false,
        );
        let row = update_claimed_next_node(
            &mut tx,
            &node_id,
            version,
            lease_epoch,
            req,
            checked_at,
            (lease_expiry, init_deadline),
            repo.points_startup_mode(),
            repo.points_writer_configured(),
        )
        .await?
        .ok_or_else(|| DataError::Conflict("concurrent modification on target node".into()))?;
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
            .bind(checked_at)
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
            .bind(checked_at)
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
