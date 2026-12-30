//! Native PostgreSQL transaction for child-preserving replan decompositions
//! (`approve_replan_proposal` and `replan_node(action="execute")` with
//! `keep_children` / `child_specs` / `glue_proof`).
//!
//! Global lock ordering: `child ID keys (asc)` -> `nodes (node_id ASC)` -> `tasks` -> `replan_proposals`.

mod children;
mod writes;

use super::super::helpers::{authorize_locked_targets, map_sqlx};
use super::dag::{dedup_children, reject_duplicate_ids};
use super::validation::{discover_and_lock_replan_nodes, ReplanLockMode};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;

const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";

/// Both replan paths hold the task lock and have ruled out ARCHIVED. Retain
/// unrelated states (e.g. standby) and the independent dispatch policy.
pub(super) async fn reopen_task(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    ready_for_merge: bool,
    recovering: bool,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE tasks
         SET status = CASE WHEN status IN ('MERGE_FAILED', 'MERGED', 'PREFLIGHT_PASSED', 'GOLDBACH_PROVED')
                           THEN 'ACTIVE' ELSE status END,
             merged_source = NULL, merged_manifest_json = NULL, merge_mode = 'single_file',
             single_file_recovery = single_file_recovery OR $3,
             merge_error = NULL, merge_version = merge_version + $2
         WHERE task_id = $1",
    )
    .bind(task_id)
    .bind(i32::from(ready_for_merge))
    .bind(recovering)
    .execute(tx)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// Use the primary and hold ownership stable through the receipt read. Release
/// both locks before verification, even on a miss.
pub(crate) async fn replay_replan_decomposition(
    repo: &PgRepositories,
    actor: &PlannerActor,
    node_id: &str,
    operation: &ReplanOperation,
) -> Result<Option<serde_json::Value>, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let node = sqlx::query("SELECT task_id FROM nodes WHERE node_id = $1 FOR SHARE")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
    authorize_locked_targets(&mut tx, actor, &[node]).await?;
    let key = super::replan_receipt_key(actor, node_id, &operation.operation_id);
    let result = super::replay_receipt(&mut tx, &key, &operation.request_digest).await?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(result)
}

/// Atomically applies a Lean-verified replan decomposition (keeping specified
/// direct children and their subtrees, pruning all other descendants, inserting
/// new child specs + shared edges, bumping `version` & `replan_count`, and
/// settling `replan_proposals` when `proposal_id` is supplied).
pub(crate) async fn apply_replan_decomposition(
    repo: &PgRepositories,
    actor: &PlannerActor,
    req: &ApplyReplanDecompositionRequest,
    operation: Option<&ReplanOperation>,
) -> Result<serde_json::Value, DomainError> {
    if operation.is_some() && req.proposal_id.is_some() {
        return Err(DomainError::BadRequest(
            "operation_id only applies to direct replan execution".into(),
        ));
    }
    reject_duplicate_ids("keep_children", &req.keep_children)?;
    reject_duplicate_ids("shared_child_ids", &req.shared_child_ids)?;
    let deduped_children = dedup_children(&req.children);

    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;

    // 1. Discover target subtree + referenced nodes, lock ALL in ascending order.
    let locked = discover_and_lock_replan_nodes(
        &mut tx,
        &req.target_node_id,
        &req.keep_children,
        &req.shared_child_ids,
        &deduped_children,
        ReplanLockMode::Update,
    )
    .await?;

    let task_id = locked.target.task_id.clone();
    let target_status = locked.target.status.clone();
    let target_version = locked.target.version;
    let replan_count = locked.target.replan_count;

    // 2. Lock task row and verify planner ownership (nodes -> tasks lock order).
    let task_row = sqlx::query(
        "SELECT task_id, status, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&task_row)).await?;
    // A competing call can commit while Lean is running. The target lock
    // serializes receipt writers. Replay before any mutation preconditions.
    let receipt = operation.map(|op| {
        (
            super::replan_receipt_key(actor, &req.target_node_id, &op.operation_id),
            &op.request_digest,
        )
    });
    if let Some((key, digest)) = &receipt {
        if let Some(out) = super::replay_receipt(&mut tx, key, digest).await? {
            tx.commit().await.map_err(map_sqlx)?;
            return Ok(out);
        }
    }
    super::ensure_task_not_archived(task_row.try_get("status").map_err(map_sqlx)?)?;

    // 3. If approving a proposal, lock its row and fence against stale version / VERIFIED / PRUNED.
    if let Some(pid) = req.proposal_id.as_deref() {
        let prop_row = sqlx::query(
            "SELECT task_id, target_node_id, status, target_version, proposer_member
             FROM replan_proposals
             WHERE proposal_id = $1
             FOR UPDATE",
        )
        .bind(pid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(pid.to_string()))?;
        let p_task: String = prop_row.try_get("task_id").map_err(map_sqlx)?;
        let p_node: String = prop_row.try_get("target_node_id").map_err(map_sqlx)?;
        let p_status: String = prop_row.try_get("status").map_err(map_sqlx)?;
        let p_version: i32 = prop_row.try_get("target_version").map_err(map_sqlx)?;
        if p_task != task_id || p_node != req.target_node_id {
            return Err(DomainError::Conflict(
                "proposal does not match target task or node".into(),
            ));
        }
        actor.check_independent_review(prop_row.try_get("proposer_member").map_err(map_sqlx)?)?;
        if p_status != "PENDING" {
            return Err(DomainError::Conflict(format!(
                "replan proposal {pid} is already {p_status}"
            )));
        }
        if matches!(target_status.as_str(), "PRUNED" | "VERIFIED") || p_version != target_version {
            sqlx::query(
                "UPDATE replan_proposals SET status = 'SUPERSEDED'
                 WHERE proposal_id = $1 AND status = 'PENDING'",
            )
            .bind(pid)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
            tx.commit().await.map_err(map_sqlx)?;
            return Err(DomainError::Conflict(format!(
                "proposal {pid} targeted node version {p_version}, but current node is {target_status} v{target_version}; marked SUPERSEDED"
            )));
        }
    }

    if target_status == "PRUNED" {
        return Err(DomainError::Conflict("cannot replan a pruned node".into()));
    }
    if replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
    }
    if req
        .expected_version
        .is_some_and(|expected| expected != target_version)
    {
        return Err(DomainError::Conflict(
            "target node version changed concurrently; retry".into(),
        ));
    }

    super::validation::check_verified_context(
        &mut tx,
        &locked,
        &req.target_node_id,
        &req.keep_children,
        &req.shared_child_ids,
        &req.expected_context_digest,
    )
    .await?;

    let plan = children::validate(&mut tx, req, &locked, deduped_children).await?;
    let pruned_actual = writes::prune(&mut tx, req, &plan).await?;
    let created_children = writes::insert_children(&mut tx, req, &locked.target, &plan).await?;
    let new_version = writes::update_target(&mut tx, req, target_version).await?;
    writes::settle_proposals(&mut tx, req, &plan.cleanup_scope).await?;

    let budget = plan.budget;
    // Advance the generation here only if no leaf completion is left to do it.
    let non_terminal_exists: bool = sqlx::query_scalar(HAS_NON_TERMINAL_TASK_NODE)
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    reopen_task(
        &mut tx,
        &task_id,
        !non_terminal_exists,
        budget.is_some_and(ReplanBudget::recovering),
    )
    .await?;

    let mut out = json!({
        "node_id": req.target_node_id,
        "task_id": task_id,
        "version": new_version,
        "status": "DECOMPOSED",
        "kept_children": req.keep_children,
        "pruned_children": pruned_actual,
        "new_children": created_children,
        "shared_child_ids": plan.unique_shared,
        "replanned_at": req.now,
    });
    if let Some(budget) = budget {
        out["replan_budget"] = json!(budget);
    }
    if let Some(pid) = &req.proposal_id {
        out["proposal_id"] = json!(pid);
        out["proposal_status"] = json!("APPROVED");
        out["reviewed_by"] = json!(req.reviewer.as_deref().unwrap_or("planner"));
        out["review_note"] = json!(req.review_note);
        out["reviewed_at"] = json!(req.now);
    }
    if let Some((key, digest)) = receipt {
        super::insert_receipt(&mut tx, &key, digest, &out.to_string())
            .await
            .map_err(DataError::into_domain)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    Ok(out)
}
