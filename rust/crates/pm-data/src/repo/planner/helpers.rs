//! Shared SQL decoding and transaction helpers for `PlannerWriteRepository`.

use crate::DataError;
use pm_domain::*;
use sqlx::{PgConnection, Row};

pub(super) fn map_sqlx(err: sqlx::Error) -> DomainError {
    DataError::from(err).into_domain()
}

pub(super) fn decode_str_list(raw: &str) -> Result<Vec<String>, DomainError> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|e| DomainError::Internal(format!("invalid JSON string array: {e}")))
}

/// Deduplicates and sorts node IDs into the canonical ascending lock order
/// (`ORDER BY node_id ASC FOR UPDATE`) to prevent AB-BA deadlocks across
/// multi-node planner writes.
pub(super) fn canonical_node_lock_order(mut node_ids: Vec<String>) -> Vec<String> {
    node_ids.sort();
    node_ids.dedup();
    node_ids
}

// Lock all target nodes (or the proposal) before tasks. FOR SHARE allows
// concurrent writes on unrelated nodes but conflicts with membership updates.
// Read the policy under this lock, including after waiting for a revocation.
pub(super) async fn authorize_locked_targets(
    tx: &mut PgConnection,
    actor: &PlannerActor,
    targets: &[sqlx::postgres::PgRow],
) -> Result<(), DomainError> {
    let mut task_ids = targets
        .iter()
        .map(|row| row.try_get::<String, _>("task_id"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlx)?;
    task_ids.sort();
    task_ids.dedup();
    let tasks = sqlx::query(
        "SELECT owner_planner, co_planners FROM tasks
         WHERE task_id = ANY($1) ORDER BY task_id FOR SHARE",
    )
    .bind(&task_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if tasks.len() != task_ids.len() {
        return Err(DomainError::NotFound(
            "missing task for planner write".into(),
        ));
    }
    for task in tasks {
        let owner: Option<String> = task.try_get("owner_planner").map_err(map_sqlx)?;
        let co_raw: String = task.try_get("co_planners").map_err(map_sqlx)?;
        let co_planners = decode_str_list(&co_raw)?;
        check_can_manage_task(actor, owner.as_deref(), &co_planners, false)?;
    }
    Ok(())
}

pub(super) fn decode_task_metadata(
    r: &sqlx::postgres::PgRow,
) -> Result<TaskPolicyMetadata, DomainError> {
    let co_raw: String = r.try_get("co_planners").map_err(map_sqlx)?;
    let tags_raw: String = r.try_get("tags").map_err(map_sqlx)?;
    Ok(TaskPolicyMetadata {
        task_id: r.try_get("task_id").map_err(map_sqlx)?,
        module_name: r.try_get("module_name").map_err(map_sqlx)?,
        status: r.try_get("status").map_err(map_sqlx)?,
        backend: r.try_get("backend").map_err(map_sqlx)?,
        owner_planner: r.try_get("owner_planner").map_err(map_sqlx)?,
        co_planners: decode_str_list(&co_raw)?,
        priority: r.try_get("priority").map_err(map_sqlx)?,
        tags: decode_str_list(&tags_raw)?,
        dispatch_enabled: r.try_get::<i32, _>("dispatch_enabled").map_err(map_sqlx)? != 0,
        pause_reason: r.try_get("pause_reason").map_err(map_sqlx)?,
    })
}

/// Check the same locked snapshot that will be used to end the session.
/// A heartbeat may extend this lease without changing its epoch.
pub(super) fn locked_release_epoch(
    row: &sqlx::postgres::PgRow,
    expected: Option<i32>,
    now: f64,
) -> Result<Option<i32>, DomainError> {
    let status: &str = row.try_get("status").map_err(map_sqlx)?;
    let epoch: i32 = row.try_get("lease_epoch").map_err(map_sqlx)?;
    let leased = (status == "LEASED").then_some(epoch);
    if let Some(expected) = expected {
        let expires_at: Option<f64> = row.try_get("lease_expires_at").map_err(map_sqlx)?;
        if leased != Some(expected) || !expires_at.is_some_and(|until| until > now) {
            return Err(DomainError::Conflict("stale_lease".into()));
        }
    }
    Ok(leased)
}

/// Mirror `proofmesh/service.py::release_session` (`outcome = 'FORCE_RELEASED'`).
pub(super) async fn force_release_node_session_tx(
    tx: &mut PgConnection,
    node_id: &str,
    lease_epoch: i32,
    now: f64,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE contribution_sessions \
         SET outcome = 'FORCE_RELEASED', ended_at = $1, \
             active_seconds = GREATEST(0.0, last_activity_at - started_at) \
         WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'",
    )
    .bind(now)
    .bind(node_id)
    .bind(lease_epoch)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    sqlx::query(
        "UPDATE nodes SET status = 'OPEN', settlement_mode = NULL,
         lease_released_at = LEAST(lease_expires_at, $2),
         claimed_by = NULL, lease_started_at = NULL, lease_expires_at = NULL, \
         initial_activity_deadline_at = NULL, session_deadline_at = NULL, \
         max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0 \
         WHERE node_id = $1",
    )
    .bind(node_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}
