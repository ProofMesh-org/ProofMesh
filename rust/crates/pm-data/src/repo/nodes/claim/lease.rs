//! Lease renewal, status inspection, open-node listing, and active-lease queries
//! (`pm-data::repo::nodes::claim::lease`).

use super::super::{
    capped_expiry, current_schedule_policy, decode_json_vec,
    member_quota::{lease_now, lock_claim_gates},
    TOUCH_SESSION_ACTIVITY,
};
use super::compute_renew_expiry;
use super::sql::{
    CAS_RENEW_LEASE, SELECT_LATEST_SUBMISSION_ATTEMPT, SELECT_MEMBER_ACTIVE_LEASES,
    SELECT_OPEN_NODES_BY_TASK,
};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

pub(crate) async fn renew_lease(
    repo: &PgRepositories,
    req: &RenewLeaseRequest,
) -> Result<LeaseStatusRecord, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    // Renew has no member parameter. Discover the exact key without locking
    // the node. Recheck the key and epoch in the CAS even if the caller omits the epoch.
    let (member_key, epoch): (Option<String>, i32) =
        sqlx::query_as("SELECT lease_member_key, lease_epoch FROM nodes WHERE node_id = $1")
            .bind(&req.node_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?;
    if req.lease_epoch.is_some_and(|expected| expected != epoch) {
        return Err(DataError::Conflict("stale or expired node lease".into()));
    }
    // Only legacy leases lack the member key (migration 0046).
    let member = member_key
        .as_deref()
        .unwrap_or_else(|| req.agent_id.split(':').next().unwrap_or_default().trim());
    lock_claim_gates(&mut tx, member, &req.agent_id, true).await?;

    let existing = sqlx::query(
        "SELECT task_id, lease_expires_at, initial_activity_deadline_at, session_deadline_at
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
    let session_deadline: Option<f64> = existing.try_get("session_deadline_at")?;
    let checked_at = lease_now(&mut tx, req.now + started.elapsed().as_secs_f64()).await?;
    let policy = current_schedule_policy(&mut tx, checked_at).await?;
    let proposed = old_expiry.map_or(req.now + req.lease_ttl_seconds, |old| {
        old.max(req.now + req.lease_ttl_seconds)
    });
    let capped = capped_expiry(&policy, &task_id, proposed);
    let next_expiry = compute_renew_expiry(
        req.now,
        req.lease_ttl_seconds,
        old_expiry,
        initial_deadline,
        req.planner_override,
        capped,
        session_deadline,
    );

    // Waiting consumes time on the old lease, without adding time to the requested TTL.
    let updated = sqlx::query(CAS_RENEW_LEASE)
        .bind(next_expiry)
        .bind(&req.node_id)
        .bind(&req.agent_id)
        .bind(checked_at)
        .bind(epoch)
        .bind(member_key)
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
        remaining_seconds: (final_expiry - checked_at).max(0.0),
        initial_activity_deadline_at: init_after,
        latest_submission_state: latest_state,
        latest_submission_error: latest_error,
    })
}

pub(crate) async fn get_lease_status(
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

pub(crate) async fn list_open_nodes(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
    after_node_id: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<OpenNodeItem>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(SELECT_OPEN_NODES_BY_TASK)
        .bind(task_id)
        .bind(now)
        .bind(after_node_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            let deps_raw: String = r.try_get("depends_on")?;
            Ok(OpenNodeItem {
                node_id: r.try_get("node_id")?,
                has_checkpoint: r.try_get("has_checkpoint")?,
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

pub(crate) async fn list_active_leases(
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
