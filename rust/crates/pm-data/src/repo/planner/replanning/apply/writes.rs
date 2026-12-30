use super::super::validation::LockedReplanNode;
use super::{children::ChildPlan, map_sqlx};
use pm_domain::{ApplyReplanDecompositionRequest, DomainError};
use sqlx::PgConnection;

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

pub(super) async fn prune(
    tx: &mut PgConnection,
    req: &ApplyReplanDecompositionRequest,
    plan: &ChildPlan,
) -> Result<Vec<String>, DomainError> {
    let checked_at = crate::lease_clock::lease_now(tx, req.now)
        .await
        .map_err(crate::DataError::into_domain)?;
    // 8. Force-release active sessions & remove outgoing shared edges on target + pruned nodes.
    sqlx::query(
        "UPDATE contribution_sessions
         SET outcome = 'FORCE_RELEASED', ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         WHERE node_id = ANY($2) AND outcome = 'ACTIVE'",
    )
    .bind(checked_at)
    .bind(&plan.cleanup_scope)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    sqlx::query("DELETE FROM node_edges WHERE parent_id = ANY($1)")
        .bind(&plan.cleanup_scope)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

    let mut pruned_actual: Vec<String> = Vec::new();
    if !plan.prune_ids.is_empty() {
        pruned_actual = sqlx::query_scalar(
            "UPDATE nodes SET status='PRUNED',settlement_mode=NULL,verifying_job_id=NULL,claimed_by=NULL,lease_started_at=NULL,lease_expires_at=NULL,
                              initial_activity_deadline_at=NULL,session_deadline_at=NULL,
                              max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0
             WHERE node_id = ANY($1) AND status <> 'PRUNED'
             RETURNING node_id",
        )
        .bind(&plan.prune_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    Ok(pruned_actual)
}

pub(super) async fn insert_children(
    tx: &mut PgConnection,
    req: &ApplyReplanDecompositionRequest,
    target: &LockedReplanNode,
    plan: &ChildPlan,
) -> Result<Vec<String>, DomainError> {
    // 9. Insert new child nodes and shared edges.
    let mut created_children = Vec::with_capacity(plan.deduped_children.len());
    for child in &plan.deduped_children {
        let (child_difficulty, child_min_tier, child_preferred_tier) =
            crate::repo::nodes::effective_child_routing(
                &target.difficulty,
                target.min_tier.as_deref(),
                target.preferred_tier.as_deref(),
                child,
                plan.single_new_obligation,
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
            .bind(&target.task_id)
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

    for shared_id in &plan.unique_shared {
        sqlx::query(INSERT_REPLAN_EDGE)
            .bind(&target.task_id)
            .bind(&req.target_node_id)
            .bind(shared_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    }
    Ok(created_children)
}

pub(super) async fn update_target(
    tx: &mut PgConnection,
    req: &ApplyReplanDecompositionRequest,
    target_version: i32,
) -> Result<i32, DomainError> {
    // 10. Update target node to DECOMPOSED with new verified glue & bumped version.
    let parent_imports_json = serde_json::to_string(&req.parent_imports)
        .map_err(|e| DomainError::Internal(format!("encode parent imports: {e}")))?;
    let new_version: i32 = sqlx::query_scalar(
        "UPDATE nodes
         SET version = version + 1,
             replan_count = replan_count + 1,
             status = 'DECOMPOSED', settlement_mode = NULL, verifying_job_id = NULL,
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
    Ok(new_version)
}

pub(super) async fn settle_proposals(
    tx: &mut PgConnection,
    req: &ApplyReplanDecompositionRequest,
    cleanup_scope: &[String],
) -> Result<(), DomainError> {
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
    .bind(cleanup_scope)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}
