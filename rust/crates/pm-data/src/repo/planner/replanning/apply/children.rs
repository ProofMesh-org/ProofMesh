use super::super::dag::{compute_kept_and_pruned, validate_replan_graph};
use super::super::validation::{
    check_verified_context, validate_child_dependencies, validate_keep_children,
    validate_new_child_ids, validate_shared_children, LockedReplanSubtree,
};
use super::super::verified::check_proposal;
use super::map_sqlx;
use crate::DataError;
use pm_domain::{ApplyReplanDecompositionRequest, ChildNodeSpec, DomainError, ReplanBudget};

pub(super) struct ChildPlan {
    pub(super) prune_ids: Vec<String>,
    pub(super) cleanup_scope: Vec<String>,
    pub(super) unique_shared: Vec<String>,
    pub(super) deduped_children: Vec<ChildNodeSpec>,
    pub(super) single_new_obligation: bool,
    pub(super) budget: Option<ReplanBudget>,
}

pub(super) async fn validate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &ApplyReplanDecompositionRequest,
    locked: &LockedReplanSubtree,
    deduped_children: Vec<ChildNodeSpec>,
) -> Result<ChildPlan, DomainError> {
    let task_id = &locked.target.task_id;
    // 4. Validate keep_children and partition descendants into kept vs pruned.
    validate_keep_children(
        &locked.nodes,
        task_id,
        &req.target_node_id,
        &req.keep_children,
    )?;
    let (_, prune_ids) = compute_kept_and_pruned(
        tx,
        &req.target_node_id,
        &locked.subtree_ids,
        &req.keep_children,
    )
    .await?;
    let affected = check_verified_context(
        tx,
        locked,
        &req.target_node_id,
        &req.keep_children,
        &req.shared_child_ids,
        &prune_ids,
        &req.expected_context_digest,
    )
    .await?;
    if let Some(pid) = req.proposal_id.as_deref() {
        check_proposal(
            tx,
            &req.target_node_id,
            pid,
            &locked.target.status,
            affected.as_deref(),
        )
        .await?;
    }

    // 5. Validate shared_child_ids (same task, unpruned, not inside target subtree).
    let unique_shared = req.shared_child_ids.clone();
    validate_shared_children(&locked.nodes, task_id, &locked.subtree_ids, &unique_shared)?;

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
        .fetch_one(&mut **tx)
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
        task_id,
        &prune_ids,
        &seen_new,
        &deduped_children,
    )?;
    validate_replan_graph(
        tx,
        task_id,
        &req.target_node_id,
        "DECOMPOSED",
        &prune_ids,
        &unique_shared,
        &deduped_children,
    )
    .await?;

    let budget = crate::repo::fragment_usage::check_replan_budget(
        tx,
        task_id,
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

    Ok(ChildPlan {
        prune_ids,
        cleanup_scope,
        unique_shared,
        deduped_children,
        single_new_obligation,
        budget,
    })
}
