//! Lease claiming, renewal, checkpointing, failure reporting, notes, presence,
//! and ascending-order row-lock helpers (`pm-data::repo::nodes::claim`).

use super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, decode_claimed_lease,
    decode_json_vec, insert_receipt, schedule_permits_task, ReceiptKey, CAS_CLAIM_NODE,
    INSERT_CONTRIBUTION_SESSION, PAUSED_TAG, TOUCH_SESSION_ACTIVITY,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::collections::BTreeSet;
use std::time::Instant;

// Direct and SKIP LOCKED claims compete for the same final slot.
async fn enforce_member_limit(
    db: &mut sqlx::PgConnection,
    member: &str,
    limit: Option<i64>,
    now: f64,
) -> Result<(), DataError> {
    if let Some(limit) = limit {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema() || ':lease:' || $1))")
            .bind(member)
            .execute(&mut *db)
            .await?;
        let prefix = format!("{}:", member);
        let active_count: i64 = sqlx::query_scalar(COUNT_MEMBER_ACTIVE_LEASES)
            .bind(member)
            .bind(&prefix)
            .bind(now)
            .fetch_one(&mut *db)
            .await?;
        if active_count >= limit {
            return Err(DataError::Conflict(
                "LEASE_LIMIT_REACHED: active lease limit reached for member".into(),
            ));
        }
    }
    Ok(())
}

pub(super) async fn claim_node(
    repo: &PgRepositories,
    req: &ClaimNodeRequest,
) -> Result<ClaimedNodeLease, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    if crate::oauth::member_removed(&mut tx, &req.member_key).await? {
        return Err(DataError::Conflict("member removed".into()));
    }
    let policy = current_schedule_policy(&mut tx, req.now).await?;

    if !req.planner_override {
        enforce_member_limit(
            &mut tx,
            &req.member_key,
            req.max_active_leases_per_member,
            req.now,
        )
        .await?;
    }
    // Lock ONLY the target node row (no global schema advisory lock).
    let row = sqlx::query(LOCK_NODE_WITH_TASK)
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = row.try_get("task_id")?;
    let task_status: String = row.try_get("task_status")?;
    let dispatch_enabled: i32 = row.try_get("dispatch_enabled")?;
    let task_tags_raw: String = row.try_get("task_tags")?;
    let task_tags = decode_json_vec(&task_tags_raw)?;
    let node_status: String = row.try_get("status")?;
    let dispatch_paused: i32 = row.try_get("dispatch_paused")?;
    let version: i32 = row.try_get("version")?;
    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let depends_raw: String = row.try_get("depends_on")?;
    let depends_on = decode_json_vec(&depends_raw)?;

    if !req.planner_override && !schedule_permits_task(&policy, &task_id) {
        return Err(DataError::Conflict(format!(
            "dispatch is restricted by schedule mode '{}'",
            policy.mode
        )));
    }
    if task_status != "ACTIVE"
        || (!req.planner_override
            && (dispatch_enabled == 0 || task_tags.iter().any(|t| t == PAUSED_TAG)))
    {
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

    let expired_lease =
        node_status == "LEASED" && lease_expires_at.is_some_and(|exp| exp <= req.now);
    let active_takeover =
        req.force_takeover && req.planner_override && node_status == "LEASED" && !expired_lease;
    if node_status != "OPEN" && !expired_lease && !active_takeover {
        return Err(DataError::Conflict(format!(
            "node {} is not claimable (status={})",
            req.node_id, node_status
        )));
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

    if !depends_on.is_empty() {
        let unverified_deps: i64 = sqlx::query_scalar(COUNT_UNSATISFIED_DEPS)
            .bind(&depends_on)
            .fetch_one(&mut *tx)
            .await?;
        if unverified_deps > 0 {
            return Err(DataError::Conflict(
                "node dependencies are not yet verified or decomposed".into(),
            ));
        }
    }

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

    let next_expiry = if req.planner_override {
        req.now + req.lease_ttl_seconds
    } else {
        capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds)
    };
    let init_deadline = if req.planner_override {
        next_expiry
    } else {
        (req.now + req.initial_activity_ttl_seconds).min(next_expiry)
    };

    // A takeover stays `LEASED`, so `clear_participant_budget` never fires: reset the
    // previous participant's budget round here instead of inheriting it silently.
    let updated = sqlx::query(CAS_CLAIM_NODE)
        .bind(&req.agent_id)
        .bind(&req.model_id)
        .bind(&req.model_family)
        .bind(&req.harness)
        .bind(&req.harness_version)
        .bind(next_expiry)
        .bind(init_deadline)
        .bind(&req.node_id)
        .bind(version)
        .bind(lease_epoch)
        .bind(expired_lease || active_takeover)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(claimed_row) = updated else {
        return Err(DataError::Conflict(
            "concurrent modification on target node".into(),
        ));
    };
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
            .transition(Some(node_status.as_str()), Some("LEASED"))
            .anomaly_if(
                lease.lease_expires_at > init_deadline + 1.0,
                "init_deadline_uncapped",
            )
            .detail_kv("mode", json!("claim_node"))
            .detail_kv("expired_lease", json!(expired_lease))
            .detail_kv("next_expiry", json!(next_expiry))
            .detail_kv("init_deadline", json!(init_deadline));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(lease)
}

pub(super) async fn claim_next_node(
    repo: &PgRepositories,
    req: &ClaimNextNodeRequest,
) -> Result<Option<ClaimedNodeLease>, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    if crate::oauth::member_removed(&mut tx, &req.member_key).await? {
        return Err(DataError::Conflict("member removed".into()));
    }
    let policy = current_schedule_policy(&mut tx, req.now).await?;
    if policy.mode == "pause" {
        tx.commit().await?;
        return Ok(None);
    }
    enforce_member_limit(
        &mut tx,
        &req.member_key,
        req.max_active_leases_per_member,
        req.now,
    )
    .await?;
    let mut task_ids = req.task_ids.as_deref();
    if let ("focus", Some(focused)) = (policy.mode.as_str(), policy.task_id.as_ref()) {
        if task_ids.is_some_and(|ids| !ids.contains(focused)) {
            tx.commit().await?;
            return Ok(None);
        }
        task_ids = Some(std::slice::from_ref(focused));
    }

    let next_expiry = req.now + req.lease_ttl_seconds;
    let init_deadline = (req.now + req.initial_activity_ttl_seconds).min(next_expiry);

    let row = sqlx::query(CLAIM_NEXT_NODE_SKIP_LOCKED)
        .bind(task_ids)
        .bind(PAUSED_TAG)
        .bind(req.allowed_tiers.as_slice())
        .bind(&req.agent_id)
        .bind(&req.model_id)
        .bind(&req.model_family)
        .bind(&req.harness)
        .bind(&req.harness_version)
        .bind(next_expiry)
        .bind(init_deadline)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    let lease = decode_claimed_lease(&row)?;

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
                lease.lease_expires_at > init_deadline + 1.0,
                "init_deadline_uncapped",
            )
            .detail_kv("mode", json!("claim_next_node"))
            .detail_kv("schedule_mode", json!(policy.mode))
            .detail_kv("next_expiry", json!(next_expiry))
            .detail_kv("init_deadline", json!(init_deadline));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(Some(lease))
}

pub(super) async fn renew_lease(
    repo: &PgRepositories,
    req: &RenewLeaseRequest,
) -> Result<LeaseStatusRecord, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let policy = current_schedule_policy(&mut tx, req.now).await?;

    let existing = sqlx::query(
        "SELECT task_id, lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(existing) = existing else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };
    let task_id: String = existing.try_get("task_id")?;
    let old_expiry: Option<f64> = existing.try_get("lease_expires_at")?;
    let initial_deadline: Option<f64> = existing.try_get("initial_activity_deadline_at")?;
    let mut next_expiry = if req.planner_override {
        req.now + req.lease_ttl_seconds
    } else {
        capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds)
    };
    if !req.planner_override {
        if let Some(init_dl) = initial_deadline {
            next_expiry = next_expiry.min(init_dl);
        }
    }

    let updated = sqlx::query(CAS_RENEW_LEASE)
        .bind(next_expiry)
        .bind(&req.node_id)
        .bind(&req.agent_id)
        .bind(req.now)
        .bind(req.lease_epoch)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = updated else {
        return Err(DataError::Conflict("stale or expired node lease".into()));
    };

    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    let version: i32 = row.try_get("version")?;
    let final_expiry: f64 = row.try_get("lease_expires_at")?;
    let init_after: Option<f64> = row.try_get("initial_activity_deadline_at")?;

    sqlx::query(TOUCH_SESSION_ACTIVITY)
        .bind(req.now)
        .bind(&req.node_id)
        .bind(lease_epoch)
        .execute(&mut *tx)
        .await?;

    let attempt = sqlx::query(SELECT_LATEST_SUBMISSION_ATTEMPT)
        .bind(&req.node_id)
        .bind(&req.agent_id)
        .fetch_optional(&mut *tx)
        .await?;
    let (latest_state, latest_error) = match attempt {
        Some(a) => (Some(a.try_get("state")?), Some(a.try_get("error")?)),
        None => (None, None),
    };

    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let shrunk = old_expiry.is_some_and(|old| final_expiry < old - 0.01);
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.renew.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(task_id.as_str()))
            .node_id(Some(req.node_id.as_str()))
            .lease_epoch(Some(lease_epoch))
            .anomaly_if(shrunk, "lease_shrunk_on_renew")
            .detail_kv("old_expiry", json!(old_expiry))
            .detail_kv("final_expiry", json!(final_expiry))
            .detail_kv("initial_deadline", json!(initial_deadline));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(LeaseStatusRecord {
        node_id: req.node_id.clone(),
        task_id,
        status: "LEASED".into(),
        version,
        lease_epoch,
        claimed_by: Some(req.agent_id.clone()),
        lease_expires_at: Some(final_expiry),
        remaining_seconds: (final_expiry - req.now).max(0.0),
        initial_activity_deadline_at: init_after,
        latest_submission_state: latest_state,
        latest_submission_error: latest_error,
    })
}

pub(super) async fn get_lease_status(
    repo: &PgRepositories,
    node_id: &str,
    agent_id: Option<&str>,
    now: f64,
) -> Result<Option<LeaseStatusRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by,
                lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = $1",
    )
    .bind(node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    let status: String = row.try_get("status")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let effective_leased = status == "LEASED" && lease_expires_at.is_some_and(|e| e > now);
    let remaining = if effective_leased {
        (lease_expires_at.unwrap_or(now) - now).max(0.0)
    } else {
        0.0
    };

    let lookup_agent = agent_id.or(claimed_by.as_deref());
    let (latest_state, latest_error) = if let Some(agent) = lookup_agent {
        match sqlx::query(SELECT_LATEST_SUBMISSION_ATTEMPT)
            .bind(node_id)
            .bind(agent)
            .fetch_optional(&mut *tx)
            .await?
        {
            Some(a) => (Some(a.try_get("state")?), Some(a.try_get("error")?)),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    tx.commit().await?;
    Ok(Some(LeaseStatusRecord {
        node_id: node_id.to_string(),
        task_id: row.try_get("task_id")?,
        status: if status == "LEASED" && !effective_leased {
            "OPEN".into()
        } else {
            status
        },
        version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        claimed_by: if effective_leased { claimed_by } else { None },
        lease_expires_at: if effective_leased {
            lease_expires_at
        } else {
            None
        },
        remaining_seconds: remaining,
        initial_activity_deadline_at: if effective_leased {
            row.try_get("initial_activity_deadline_at")?
        } else {
            None
        },
        latest_submission_state: latest_state,
        latest_submission_error: latest_error,
    }))
}

pub(super) async fn list_open_nodes(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
) -> Result<Vec<OpenNodeItem>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(SELECT_OPEN_NODES_BY_TASK)
        .bind(task_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            let deps_raw: String = r.try_get("depends_on")?;
            Ok(OpenNodeItem {
                node_id: r.try_get("node_id")?,
                task_id: r.try_get("task_id")?,
                version: r.try_get("version")?,
                statement: r.try_get("statement")?,
                difficulty: r.try_get("difficulty")?,
                min_tier: r.try_get("min_tier")?,
                preferred_tier: r.try_get("preferred_tier")?,
                depends_on: decode_json_vec(&deps_raw)?,
                planner_guidance: r.try_get("planner_guidance")?,
            })
        })
        .collect()
}

pub(super) async fn list_active_leases(
    repo: &PgRepositories,
    member_key: &str,
    now: f64,
) -> Result<Vec<MemberLeaseItem>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    // Literal prefix for strpos; LIKE would treat _ / % in member_key as wildcards.
    let prefix = format!("{member_key}:");
    let rows = sqlx::query(SELECT_MEMBER_ACTIVE_LEASES)
        .bind(member_key)
        .bind(&prefix)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            let expires: f64 = r.try_get("lease_expires_at")?;
            Ok(MemberLeaseItem {
                node_id: r.try_get("node_id")?,
                task_id: r.try_get("task_id")?,
                lease_epoch: r.try_get("lease_epoch")?,
                claimed_by: r.try_get("claimed_by")?,
                lease_expires_at: expires,
                remaining_seconds: (expires - now).max(0.0),
            })
        })
        .collect()
}

pub(super) async fn save_checkpoint(
    repo: &PgRepositories,
    req: &SaveCheckpointRequest,
) -> Result<SaveCheckpointOutcome, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;

    // Lock the target node row first to serialize retries against original execution.
    let row = sqlx::query(
        "SELECT status, version, lease_epoch, claimed_by, lease_expires_at
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

    // Check disconnect-replay receipt BEFORE lease status check so a released retry replays cleanly.
    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "save_checkpoint",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: SaveCheckpointOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt checkpoint receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || req.lease_epoch.is_some_and(|e| e != current_epoch)
        || req.expected_version.is_some_and(|v| v != version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for save_checkpoint".into(),
        ));
    }

    let draft = (!req.checkpoint_code.trim().is_empty()).then_some(req.checkpoint_code.as_str());
    if req.release {
        // Do NOT clear budget columns manually: `clear_participant_budget` trigger handles them.
        sqlx::query(SAVE_CHECKPOINT_AND_RELEASE)
            .bind(draft)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(SAVE_CHECKPOINT_KEEP_LEASE)
            .bind(draft)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .execute(&mut *tx)
            .await?;
    }

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    if req.release {
        sqlx::query(CLOSE_SESSION_ON_CHECKPOINT_RELEASE)
            .bind(req.now)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(UPDATE_SESSION_ON_CHECKPOINT)
            .bind(req.now)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    }

    let outcome = SaveCheckpointOutcome {
        node_id: req.node_id.clone(),
        lease_epoch: current_epoch,
        version,
        status: if req.release {
            "OPEN".into()
        } else {
            "LEASED".into()
        },
        released: req.release,
        replayed: false,
        saved_at: req.now,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode checkpoint receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "save_checkpoint",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.checkpoint_or_fail.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .node_id(Some(req.node_id.as_str()))
            .lease_epoch(Some(current_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some(status.as_str()), Some(outcome.status.as_str()))
            .anomaly_if(draft.is_none(), "blank_checkpoint_marked_saved")
            .detail_kv("op", json!("save_checkpoint"))
            .detail_kv("release", json!(req.release))
            .detail_kv("draft_present", json!(draft.is_some()));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}

pub(super) async fn report_failure(
    repo: &PgRepositories,
    req: &ReportFailureRequest,
) -> Result<ReportFailureOutcome, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;

    let row = sqlx::query(
        "SELECT status, version, lease_epoch, claimed_by, lease_expires_at
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "report_failure",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: ReportFailureOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt failure receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || req.lease_epoch.is_some_and(|e| e != current_epoch)
        || req.expected_version.is_some_and(|v| v != version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for report_failure".into(),
        ));
    }

    let failure_id: i64 = sqlx::query_scalar(INSERT_NEGATIVE_CACHE)
        .bind(&req.node_id)
        .bind(version)
        .bind(&req.failure_class)
        .bind(&req.strategy_fingerprint)
        .bind(&req.tried_approach)
        .bind(&req.lean_error_digest)
        .bind(&req.verifiable_fact)
        .bind(&req.recommended_action)
        .bind(&req.member_key)
        .bind(&req.model_family)
        .bind(&req.compiler_fact)
        .bind(&req.compiler_digest)
        .fetch_one(&mut *tx)
        .await?;

    sqlx::query(EVICT_NEGATIVE_CACHE_OVER_CAP)
        .bind(&req.node_id)
        .execute(&mut *tx)
        .await?;

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    if req.release {
        sqlx::query(RELEASE_NODE_TO_OPEN)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        sqlx::query(CLOSE_SESSION_ON_FAILURE)
            .bind(req.now)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(UPDATE_SESSION_ON_FAILURE)
            .bind(req.now)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    }

    let outcome = ReportFailureOutcome {
        failure_id,
        node_id: req.node_id.clone(),
        version,
        lease_epoch: current_epoch,
        status: if req.release {
            "OPEN".into()
        } else {
            "LEASED".into()
        },
        released: req.release,
        replayed: false,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode failure receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "report_failure",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.checkpoint_or_fail.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .node_id(Some(req.node_id.as_str()))
            .lease_epoch(Some(current_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some(status.as_str()), Some(outcome.status.as_str()))
            .anomaly_if(
                req.failure_class == "STATEMENT_FALSE",
                "failed_false_missing",
            )
            .detail_kv("op", json!("report_failure"))
            .detail_kv("failure_class", json!(req.failure_class))
            .detail_kv("release", json!(req.release))
            .detail_kv("failure_id", json!(failure_id));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}

pub(super) async fn record_or_replay_submission_receipt(
    repo: &PgRepositories,
    key: &SubmissionReceiptKey,
    request_digest: &str,
    result_json: &str,
) -> Result<SubmissionReceiptOutcome, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let inserted = sqlx::query(INSERT_SUBMISSION_RECEIPT)
        .bind(&key.operation)
        .bind(&key.member_id)
        .bind(&key.agent_id)
        .bind(&key.node_id)
        .bind(key.lease_epoch)
        .bind(&key.submission_id)
        .bind(request_digest)
        .bind(result_json)
        .execute(&mut *tx)
        .await?;
    if inserted.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(SubmissionReceiptOutcome::Recorded);
    }

    let receipt_key = ReceiptKey {
        operation: &key.operation,
        member_id: &key.member_id,
        agent_id: &key.agent_id,
        node_id: &key.node_id,
        lease_epoch: key.lease_epoch,
        submission_id: &key.submission_id,
    };
    let cached = check_receipt_replay(&mut tx, &receipt_key, request_digest)
        .await?
        .ok_or_else(|| DataError::Conflict("submission receipt disappeared".into()))?;
    tx.commit().await?;
    Ok(SubmissionReceiptOutcome::Replayed(cached))
}

pub(super) async fn post_note(
    repo: &PgRepositories,
    req: &PostNoteRequest,
) -> Result<TaskNoteRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let task_exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE task_id = $1")
        .bind(&req.task_id)
        .fetch_optional(&mut *tx)
        .await?;
    if task_exists.is_none() {
        return Err(DataError::NotFound(format!("task {}", req.task_id)));
    }
    let note_id: i64 = sqlx::query_scalar(INSERT_TASK_NOTE)
        .bind(&req.task_id)
        .bind(&req.node_id)
        .bind(&req.author_member)
        .bind(&req.author_role)
        .bind(&req.kind)
        .bind(&req.authority)
        .bind(&req.content)
        .bind(req.now)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(TaskNoteRecord {
        note_id,
        task_id: req.task_id.clone(),
        node_id: req.node_id.clone(),
        author_member: req.author_member.clone(),
        author_role: req.author_role.clone(),
        kind: req.kind.clone(),
        authority: req.authority.clone(),
        content: req.content.clone(),
        created_at: req.now,
    })
}

pub(super) async fn list_notes(
    repo: &PgRepositories,
    query: &ListNotesQuery,
) -> Result<Vec<TaskNoteRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(SELECT_TASK_NOTES)
        .bind(&query.task_id)
        .bind(&query.node_id)
        .bind(&query.kind)
        .bind(query.after_note_id)
        .bind(query.limit.clamp(1, 200))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            Ok(TaskNoteRecord {
                note_id: r.try_get("note_id")?,
                task_id: r.try_get("task_id")?,
                node_id: r.try_get("node_id")?,
                author_member: r.try_get("author_member")?,
                author_role: r.try_get("author_role")?,
                kind: r.try_get("kind")?,
                authority: r.try_get("authority")?,
                content: r.try_get("content")?,
                created_at: r.try_get("created_at")?,
            })
        })
        .collect()
}

pub(super) async fn report_presence(
    repo: &PgRepositories,
    req: &ReportPresenceRequest,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let roles_json = serde_json::to_string(&req.roles)
        .map_err(|e| DataError::Decode(format!("encode roles: {e}")))?;
    sqlx::query(UPSERT_MEMBER_PRESENCE)
        .bind(&req.member_key)
        .bind(&req.role)
        .bind(&roles_json)
        .bind(&req.harness)
        .bind(&req.model_id)
        .bind(req.now)
        .bind(&req.last_action)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn lock_nodes_ascending(
    repo: &PgRepositories,
    node_ids: &[String],
) -> Result<Vec<LockedNodeSnapshot>, DataError> {
    let ordered: Vec<String> = node_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ordered.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = repo.pool.begin_read_write().await?;
    let rows = sqlx::query(LOCK_NODES_ASCENDING)
        .bind(ordered.as_slice())
        .fetch_all(&mut *tx)
        .await?;
    let snapshots: Vec<LockedNodeSnapshot> = rows
        .iter()
        .map(|r| {
            Ok(LockedNodeSnapshot {
                node_id: r.try_get("node_id")?,
                task_id: r.try_get("task_id")?,
                status: r.try_get("status")?,
                version: r.try_get("version")?,
                lease_epoch: r.try_get("lease_epoch")?,
                claimed_by: r.try_get("claimed_by")?,
            })
        })
        .collect::<Result<_, DataError>>()?;
    tx.commit().await?;
    Ok(snapshots)
}

const COUNT_MEMBER_ACTIVE_LEASES: &str = "
SELECT COUNT(*)
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)";

const LOCK_NODE_WITH_TASK: &str = "
SELECT n.node_id, n.task_id, n.status, n.dispatch_paused, n.version, n.lease_epoch,
       n.lease_expires_at, n.depends_on, n.min_tier,
       t.status AS task_status, t.dispatch_enabled, t.tags AS task_tags
FROM nodes n
JOIN tasks t USING(task_id)
WHERE n.node_id = $1
FOR UPDATE OF n";

const HAS_ACTIVE_CHILD: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE parent_node_id = $1 AND status <> 'PRUNED'
    UNION ALL
    SELECT 1
    FROM node_edges edge
    JOIN nodes child
      ON child.task_id = edge.task_id AND child.node_id = edge.child_id
    WHERE edge.parent_id = $1 AND child.status <> 'PRUNED'
)";

const COUNT_UNSATISFIED_DEPS: &str = "
SELECT COUNT(*)
FROM unnest($1::text[]) AS dep(dep_id)
LEFT JOIN nodes n ON n.node_id = dep.dep_id
WHERE n.node_id IS NULL OR n.status NOT IN ('VERIFIED', 'DECOMPOSED')";

const EXPIRE_ACTIVE_SESSION_FOR_NODE: &str = "
UPDATE contribution_sessions
SET outcome = 'EXPIRED',
    ended_at = $1,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

const FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE: &str = "
UPDATE contribution_sessions
SET outcome = 'FORCE_RELEASED',
    ended_at = $1,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

const CLAIM_NEXT_NODE_SKIP_LOCKED: &str = "
WITH candidate AS (
    SELECT n.node_id
    FROM nodes n
    JOIN tasks t USING(task_id)
    WHERE t.status = 'ACTIVE'
      AND t.dispatch_enabled = 1
      AND NOT (t.tags::jsonb ? $2)
      AND ($1::text[] IS NULL OR n.task_id = ANY($1))
      AND n.status = 'OPEN'
      AND n.dispatch_paused = 0
      AND (
          cardinality($3::text[]) = 0
          OR n.min_tier IS NULL
          OR n.min_tier = ANY($3)
      )
      AND NOT EXISTS (
          SELECT 1 FROM nodes c
          WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
      )
      AND NOT EXISTS (
          SELECT 1
          FROM node_edges edge
          JOIN nodes c
            ON c.task_id = edge.task_id AND c.node_id = edge.child_id
          WHERE edge.task_id = n.task_id AND edge.parent_id = n.node_id AND c.status <> 'PRUNED'
      )
      AND NOT EXISTS (
          SELECT 1
          FROM jsonb_array_elements_text(n.depends_on::jsonb) AS dep(dep_id)
          LEFT JOIN nodes dn ON dn.node_id = dep.dep_id
          WHERE dn.node_id IS NULL OR dn.status NOT IN ('VERIFIED', 'DECOMPOSED')
      )
    ORDER BY t.priority DESC, n.seq ASC
    FOR UPDATE OF n SKIP LOCKED
    LIMIT 1
)
UPDATE nodes n
SET status = 'LEASED',
    claimed_by = $4,
    model_id = $5,
    model_family = $6,
    harness = $7,
    harness_version = $8,
    lease_expires_at = $9,
    initial_activity_deadline_at = $10,
    lease_epoch = n.lease_epoch + 1
FROM candidate
WHERE n.node_id = candidate.node_id
RETURNING n.node_id, n.task_id, n.version, n.lease_epoch, n.status, n.claimed_by,
          n.lease_expires_at, n.initial_activity_deadline_at, n.statement, n.imports,
          n.depends_on, n.draft_checkpoint, n.planner_guidance, n.difficulty,
          n.min_tier, n.preferred_tier";

const CAS_RENEW_LEASE: &str = "
UPDATE nodes
SET lease_expires_at = $1
WHERE node_id = $2
  AND status = 'LEASED'
  AND claimed_by = $3
  AND lease_expires_at > $4
  AND ($5::int IS NULL OR lease_epoch = $5)
RETURNING version, lease_epoch, lease_expires_at, initial_activity_deadline_at";

const SELECT_LATEST_SUBMISSION_ATTEMPT: &str = "
SELECT state, error
FROM submission_attempts
WHERE node_id = $1 AND agent_id = $2
ORDER BY updated_at DESC, seq DESC
LIMIT 1";

const SELECT_OPEN_NODES_BY_TASK: &str = "
SELECT n.node_id, n.task_id, n.version, n.statement, n.difficulty,
       n.min_tier, n.preferred_tier, n.depends_on, n.planner_guidance
FROM nodes n
WHERE n.task_id = $1
  AND n.dispatch_paused = 0
  AND (n.status = 'OPEN' OR (n.status = 'LEASED' AND n.lease_expires_at <= $2))
  AND NOT EXISTS (
      SELECT 1 FROM nodes c
      WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
  )
  AND NOT EXISTS (
      SELECT 1
      FROM node_edges edge
      JOIN nodes c
        ON c.task_id = edge.task_id AND c.node_id = edge.child_id
      WHERE edge.task_id = n.task_id AND edge.parent_id = n.node_id AND c.status <> 'PRUNED'
  )
ORDER BY n.seq ASC";

const SELECT_MEMBER_ACTIVE_LEASES: &str = "
SELECT node_id, task_id, lease_epoch, claimed_by, lease_expires_at
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)
ORDER BY lease_expires_at ASC, node_id ASC";

const INSERT_SUBMISSION_RECEIPT: &str = "
INSERT INTO submission_receipts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, result_json
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO NOTHING";

const SAVE_CHECKPOINT_KEEP_LEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    initial_activity_deadline_at = CASE WHEN $1::text IS NOT NULL THEN NULL ELSE initial_activity_deadline_at END
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

const SAVE_CHECKPOINT_AND_RELEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

const UPDATE_SESSION_ON_CHECKPOINT: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const CLOSE_SESSION_ON_CHECKPOINT_RELEASE: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    outcome = 'CHECKPOINT',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const INSERT_NEGATIVE_CACHE: &str = "
INSERT INTO negative_cache(
    node_id, version, failure_class, strategy_fingerprint, tried_approach,
    lean_error_digest, verifiable_fact, recommended_action, member_key,
    model_family, compiler_fact, compiler_digest
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
RETURNING id";

// #410§5: bound the failure-guidance cache per node. report_failure keeps the
// newest 32 negative_cache rows for a node and evicts the oldest (lowest id),
// so a lease-holding worker cannot grow negative_cache without limit. The
// per-node cap is the author's stated 口径 (#410 "每节点 ≤ 32"); newest-first
// keeps the current version's recent observations and drops stale ones first.
const EVICT_NEGATIVE_CACHE_OVER_CAP: &str = "
DELETE FROM negative_cache
WHERE node_id = $1
  AND id NOT IN (
    SELECT id FROM negative_cache
    WHERE node_id = $1
    ORDER BY id DESC
    LIMIT 32
  )";

const RELEASE_NODE_TO_OPEN: &str = "
UPDATE nodes
SET status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL
WHERE node_id = $1 AND lease_epoch = $2 AND version = $3";

const UPDATE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const CLOSE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET outcome = 'FAILED',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const INSERT_TASK_NOTE: &str = "
INSERT INTO task_notes(
    task_id, node_id, author_member, author_role, kind, authority, content, created_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
RETURNING note_id";

const SELECT_TASK_NOTES: &str = "
SELECT note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at
FROM task_notes
WHERE task_id = $1
  AND ($2::text IS NULL OR node_id = $2)
  AND ($3::text IS NULL OR kind = $3)
  AND note_id > $4
ORDER BY note_id ASC
LIMIT $5";

const UPSERT_MEMBER_PRESENCE: &str = "
INSERT INTO member_presence(
    member_key, role, roles, harness, model_id, last_seen_at, last_action
) VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(member_key) DO UPDATE SET
    role = EXCLUDED.role,
    roles = EXCLUDED.roles,
    harness = EXCLUDED.harness,
    model_id = EXCLUDED.model_id,
    last_seen_at = EXCLUDED.last_seen_at,
    last_action = EXCLUDED.last_action";

const LOCK_NODES_ASCENDING: &str = "
SELECT node_id, task_id, status, version, lease_epoch, claimed_by
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";
