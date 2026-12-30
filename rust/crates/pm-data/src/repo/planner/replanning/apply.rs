//! Native PostgreSQL transaction for child-preserving replan decompositions
//! (`approve_replan_proposal` and `replan_node(action="execute")` with
//! `keep_children` / `child_specs` / `glue_proof`).
//!
//! Global lock ordering: `child ID keys (asc)` -> `nodes (node_id ASC)` -> `tasks` -> `replan_proposals`.

use super::super::helpers::{authorize_locked_targets, map_sqlx};
use super::dag::{
    compute_kept_and_pruned, dedup_children, reject_duplicate_ids, validate_replan_graph,
};
use super::validation::{
    discover_and_lock_replan_nodes, validate_child_dependencies, validate_keep_children,
    validate_new_child_ids, validate_shared_children, ReplanLockMode,
};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;

const INSERT_REPLAN_CHILD: &str = "
INSERT INTO nodes(
    node_id, task_id, parent_node_id, statement, imports, depends_on,
    difficulty, min_tier, preferred_tier, hypothesis_changes, planner_guidance
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
ON CONFLICT (node_id) DO NOTHING
RETURNING node_id";

const INSERT_REPLAN_EDGE: &str = "
INSERT INTO node_edges(task_id, parent_id, child_id)
VALUES ($1, $2, $3)
ON CONFLICT (task_id, parent_id, child_id) DO NOTHING";

const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";

/// Both replan paths hold the task lock and have ruled out ARCHIVED. Retain
/// unrelated states (e.g. standby) and the independent dispatch policy.
/// An already promoted Lake task may rely on module-local declarations
/// even after a reduction. Only single-file tasks enter single-file recovery.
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
             merged_source = NULL, merged_manifest_json = NULL,
             single_file_recovery = single_file_recovery OR ($3 AND merge_mode = 'single_file'),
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
    let target_difficulty = locked.target.difficulty.clone();
    let target_min_tier = locked.target.min_tier.clone();
    let target_preferred_tier = locked.target.preferred_tier.clone();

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

    // 4. Validate keep_children and partition descendants into kept vs pruned.
    validate_keep_children(
        &locked.nodes,
        &task_id,
        &req.target_node_id,
        &req.keep_children,
    )?;
    let (_, prune_ids) = compute_kept_and_pruned(
        &mut tx,
        &req.target_node_id,
        &locked.subtree_ids,
        &req.keep_children,
    )
    .await?;
    let affected = super::validation::check_verified_context(
        &mut tx,
        &locked,
        &req.target_node_id,
        &req.keep_children,
        &req.shared_child_ids,
        &prune_ids,
        &req.expected_context_digest,
    )
    .await?;
    if let Some(pid) = req.proposal_id.as_deref() {
        super::verified::check_proposal(
            &mut tx,
            &req.target_node_id,
            pid,
            &target_status,
            affected.as_deref(),
        )
        .await?;
    }

    // 5. Validate shared_child_ids (same task, unpruned, not inside target subtree).
    let unique_shared = req.shared_child_ids.clone();
    validate_shared_children(&locked.nodes, &task_id, &locked.subtree_ids, &unique_shared)?;

    // 6. Reject pruning any descendant still shared by an active parent outside the pruned region.
    let mut cleanup_scope = Vec::with_capacity(prune_ids.len() + 1);
    cleanup_scope.push(req.target_node_id.clone());
    cleanup_scope.extend(prune_ids.iter().cloned());

    if !prune_ids.is_empty() {
        let externally_shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM node_edges e
                 JOIN nodes p ON p.task_id = e.task_id AND p.node_id = e.parent_id
                 WHERE e.child_id = ANY($1)
                   AND NOT (e.parent_id = ANY($2))
                   AND p.status <> 'PRUNED'
             )",
        )
        .bind(&prune_ids)
        .bind(&cleanup_scope)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if externally_shared {
            return Err(DomainError::Conflict(
                "cannot prune a descendant shared by an active parent outside the replanned region"
                    .into(),
            ));
        }
    }

    // 7. Validate new child specs and full post-replan DAG acyclicity / liveness.
    let seen_new = validate_new_child_ids(&locked.nodes, &deduped_children)?;
    validate_child_dependencies(
        &locked.nodes,
        &task_id,
        &prune_ids,
        &seen_new,
        &deduped_children,
    )?;
    validate_replan_graph(
        &mut tx,
        &task_id,
        &req.target_node_id,
        "DECOMPOSED",
        &prune_ids,
        &unique_shared,
        &deduped_children,
    )
    .await?;

    let budget = crate::repo::fragment_usage::check_replan_budget(
        &mut tx,
        &task_id,
        &req.target_node_id,
        &prune_ids,
        Some((&req.glue_proof, &req.glue_helpers, &deduped_children)),
    )
    .await
    .map_err(DataError::into_domain)?;

    let unresolved_shared_count = unique_shared
        .iter()
        .filter(|id| {
            locked
                .nodes
                .get(*id)
                .is_some_and(|shared| shared.status != "VERIFIED")
        })
        .count();
    let unresolved_retained_count = req
        .keep_children
        .iter()
        .filter(|id| {
            locked
                .nodes
                .get(*id)
                .is_some_and(|retained| retained.status != "VERIFIED")
        })
        .count();
    let single_new_obligation = crate::repo::nodes::has_single_unresolved_new_child(
        seen_new.len(),
        unresolved_shared_count,
        unresolved_retained_count,
    );

    // 8. Force-release active sessions & remove outgoing shared edges on target + pruned nodes.
    sqlx::query(
        "UPDATE contribution_sessions
         SET outcome = 'FORCE_RELEASED', ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         WHERE node_id = ANY($2) AND outcome = 'ACTIVE'",
    )
    .bind(req.now)
    .bind(&cleanup_scope)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    sqlx::query("DELETE FROM node_edges WHERE parent_id = ANY($1)")
        .bind(&cleanup_scope)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

    let mut pruned_actual: Vec<String> = Vec::new();
    if !prune_ids.is_empty() {
        pruned_actual = sqlx::query_scalar(
            "UPDATE nodes SET status='PRUNED',verifying_job_id=NULL,claimed_by=NULL,lease_started_at=NULL,lease_expires_at=NULL,
                              initial_activity_deadline_at=NULL,session_deadline_at=NULL,
                              max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0
             WHERE node_id = ANY($1) AND status <> 'PRUNED'
             RETURNING node_id",
        )
        .bind(&prune_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }

    // 9. Insert new child nodes and shared edges.
    let mut created_children = Vec::with_capacity(deduped_children.len());
    for child in &deduped_children {
        let (child_difficulty, child_min_tier, child_preferred_tier) =
            crate::repo::nodes::effective_child_routing(
                &target_difficulty,
                target_min_tier.as_deref(),
                target_preferred_tier.as_deref(),
                child,
                single_new_obligation,
            );
        let imports = if child.imports.is_empty() {
            &req.parent_imports
        } else {
            &child.imports
        };
        let imports_json = serde_json::to_string(imports)
            .map_err(|e| DomainError::Internal(format!("encode child imports: {e}")))?;
        let deps_json = serde_json::to_string(&child.depends_on)
            .map_err(|e| DomainError::Internal(format!("encode child depends_on: {e}")))?;
        let hyp_json = serde_json::to_string(&child.hypothesis_changes)
            .map_err(|e| DomainError::Internal(format!("encode hypothesis_changes: {e}")))?;
        let inserted: Option<String> = sqlx::query_scalar(INSERT_REPLAN_CHILD)
            .bind(&child.node_id)
            .bind(&task_id)
            .bind(&req.target_node_id)
            .bind(&child.statement)
            .bind(&imports_json)
            .bind(&deps_json)
            .bind(&child_difficulty)
            .bind(child_min_tier)
            .bind(child_preferred_tier)
            .bind(&hyp_json)
            .bind(&child.planner_guidance)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        let Some(new_id) = inserted else {
            return Err(DomainError::Conflict(format!(
                "child node_id {} already exists",
                child.node_id
            )));
        };
        created_children.push(new_id);
    }

    for shared_id in &unique_shared {
        sqlx::query(INSERT_REPLAN_EDGE)
            .bind(&task_id)
            .bind(&req.target_node_id)
            .bind(shared_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    }

    // 10. Update target node to DECOMPOSED with new verified glue & bumped version.
    let parent_imports_json = serde_json::to_string(&req.parent_imports)
        .map_err(|e| DomainError::Internal(format!("encode parent imports: {e}")))?;
    let new_version: i32 = sqlx::query_scalar(
        "UPDATE nodes
         SET version = version + 1,
             replan_count = replan_count + 1,
             status = 'DECOMPOSED', verifying_job_id = NULL,
             claimed_by = NULL, lease_started_at = NULL, lease_expires_at = NULL,
             initial_activity_deadline_at = NULL, session_deadline_at = NULL,
             max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0,
             contributor = NULL,
             glue_proof = $1, glue_helpers = $2,
             verified_body = NULL, verified_helpers = '',
             draft_checkpoint = NULL, first_false_family = NULL, first_false_version = NULL,
             imports = $3
         WHERE node_id = $4 AND version = $5
         RETURNING version",
    )
    .bind(&req.glue_proof)
    .bind(&req.glue_helpers)
    .bind(&parent_imports_json)
    .bind(&req.target_node_id)
    .bind(target_version)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    // 11. Settle approved proposal (if any) and supersede all other PENDING proposals
    //     on the replanned node and pruned descendants.
    if let Some(pid) = req.proposal_id.as_deref() {
        let reviewer = req.reviewer.as_deref().unwrap_or("planner");
        let updated = sqlx::query(
            "UPDATE replan_proposals
             SET status = 'APPROVED', reviewed_by = $1, review_note = $2, reviewed_at = $3
             WHERE proposal_id = $4 AND status = 'PENDING'",
        )
        .bind(reviewer)
        .bind(&req.review_note)
        .bind(req.now)
        .bind(pid)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if updated.rows_affected() != 1 {
            return Err(DomainError::Conflict(format!(
                "proposal {pid} is no longer pending"
            )));
        }
    }
    sqlx::query(
        "UPDATE replan_proposals
         SET status = 'SUPERSEDED'
         WHERE target_node_id = ANY($1) AND status = 'PENDING'",
    )
    .bind(&cleanup_scope)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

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
        "shared_child_ids": unique_shared,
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
