//! Native PostgreSQL reads and proposal insertion for replan proposals
//! (`propose_replan`, `get_replan_proposal`, `list_replan_proposals_detail`,
//! `authorize_task_management`).
//!
//! Global lock ordering: `nodes (node_id ASC)` -> `tasks` -> `replan_proposals`.

use super::super::helpers::{decode_str_list, map_sqlx};
use super::child_specs::decode_proposal_child_specs;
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

fn decode_proposal_row(row: &sqlx::postgres::PgRow) -> Result<ReplanProposalDetail, DomainError> {
    let keep_raw: String = row.try_get("keep_children").map_err(map_sqlx)?;
    let shared_raw: String = row.try_get("shared_child_ids").map_err(map_sqlx)?;
    let specs_raw: String = row.try_get("child_specs").map_err(map_sqlx)?;
    let keep_children = decode_str_list(&keep_raw)?;
    let shared_child_ids = decode_str_list(&shared_raw)?;
    let child_specs = decode_proposal_child_specs(&specs_raw)?;
    Ok(ReplanProposalDetail {
        proposal_id: row.try_get("proposal_id").map_err(map_sqlx)?,
        task_id: row.try_get("task_id").map_err(map_sqlx)?,
        target_node_id: row.try_get("target_node_id").map_err(map_sqlx)?,
        proposer_member: row.try_get("proposer_member").map_err(map_sqlx)?,
        proposer_model_id: row.try_get("proposer_model_id").map_err(map_sqlx)?,
        proposer_model_family: row.try_get("proposer_model_family").map_err(map_sqlx)?,
        proposer_harness: row.try_get("proposer_harness").map_err(map_sqlx)?,
        proposer_tier: row.try_get("proposer_tier").map_err(map_sqlx)?,
        status: row.try_get("status").map_err(map_sqlx)?,
        keep_children,
        shared_child_ids,
        child_specs,
        glue_proof: row.try_get("glue_proof").map_err(map_sqlx)?,
        glue_helpers: row.try_get("glue_helpers").map_err(map_sqlx)?,
        rationale: row.try_get("rationale").map_err(map_sqlx)?,
        target_version: row.try_get("target_version").map_err(map_sqlx)?,
        reviewed_by: row.try_get("reviewed_by").map_err(map_sqlx)?,
        review_note: row.try_get("review_note").map_err(map_sqlx)?,
        created_at: row.try_get("created_at").map_err(map_sqlx)?,
        reviewed_at: row.try_get("reviewed_at").map_err(map_sqlx)?,
    })
}

pub(crate) async fn get_replan_proposal(
    repo: &PgRepositories,
    proposal_id: &str,
) -> Result<Option<ReplanProposalDetail>, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_only()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT proposal_id, task_id, target_node_id, proposer_member,
                proposer_model_id, proposer_model_family, proposer_harness, proposer_tier,
                status, keep_children, shared_child_ids, child_specs,
                glue_proof, glue_helpers, rationale, target_version,
                reviewed_by, review_note, created_at, reviewed_at
         FROM replan_proposals
         WHERE proposal_id = $1",
    )
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    row.as_ref().map(decode_proposal_row).transpose()
}

pub(crate) async fn list_replan_proposals_detail(
    repo: &PgRepositories,
    task_id: &str,
    status: Option<&str>,
) -> Result<Vec<ReplanProposalDetail>, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_only()
        .await
        .map_err(DataError::into_domain)?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE task_id = $1)")
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    if !exists {
        return Err(DomainError::NotFound(task_id.to_string()));
    }
    let rows = sqlx::query(
        "SELECT proposal_id, task_id, target_node_id, proposer_member,
                proposer_model_id, proposer_model_family, proposer_harness, proposer_tier,
                status, keep_children, shared_child_ids, child_specs,
                glue_proof, glue_helpers, rationale, target_version,
                reviewed_by, review_note, created_at, reviewed_at
         FROM replan_proposals
         WHERE task_id = $1 AND ($2::text IS NULL OR status = $2)
         ORDER BY created_at DESC, seq DESC",
    )
    .bind(task_id)
    .bind(status)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    rows.iter().map(decode_proposal_row).collect()
}

pub(crate) async fn authorize_task_management(
    repo: &PgRepositories,
    actor: &PlannerActor,
    task_id: &str,
) -> Result<(), DomainError> {
    let mut tx = repo
        .pool
        .begin_read_only()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query("SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(task_id.to_string()))?;
    let owner: Option<String> = row.try_get("owner_planner").map_err(map_sqlx)?;
    let co_raw: String = row.try_get("co_planners").map_err(map_sqlx)?;
    check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(())
}

/// Inserts a Lean-verified `PENDING` replan proposal while holding `FOR SHARE`
/// node locks in ascending `node_id` order so the target version, retained
/// direct children, shared children, and new child IDs are consistent.
pub(crate) async fn insert_replan_proposal(
    repo: &PgRepositories,
    req: &ProposeReplanRequest,
) -> Result<serde_json::Value, DomainError> {
    reject_duplicate_ids("keep_children", &req.keep_children)?;
    reject_duplicate_ids("shared_child_ids", &req.shared_child_ids)?;
    let deduped_specs = dedup_children(&req.child_specs);

    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;

    let locked = discover_and_lock_replan_nodes(
        &mut tx,
        &req.target_node_id,
        &req.keep_children,
        &req.shared_child_ids,
        &deduped_specs,
        ReplanLockMode::Share,
    )
    .await?;

    let task_id = locked.target.task_id.clone();
    let target_version = locked.target.version;
    if matches!(locked.target.status.as_str(), "PRUNED" | "VERIFIED") {
        return Err(DomainError::Conflict(format!(
            "cannot propose replan for {} node",
            locked.target.status
        )));
    }
    if locked.target.replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
    }
    if target_version != req.expected_version {
        return Err(DomainError::Conflict(
            "target node version changed during glue verification; retry proposal".into(),
        ));
    }

    // Lock task row `FOR UPDATE` after node locks (`nodes -> tasks` hierarchy)
    // to serialize same-proposer deduplication and pending-proposal cap checks.
    let task_status: String =
        sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1 FOR UPDATE")
            .bind(&task_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?
            .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    if task_status == "ARCHIVED" {
        return Err(DomainError::Conflict(
            "cannot replan an archived task".into(),
        ));
    }

    validate_keep_children(
        &locked.nodes,
        &task_id,
        &req.target_node_id,
        &req.keep_children,
    )?;
    validate_shared_children(
        &locked.nodes,
        &task_id,
        &locked.subtree_ids,
        &req.shared_child_ids,
    )?;
    let new_ids = validate_new_child_ids(&locked.nodes, &deduped_specs)?;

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

    validate_child_dependencies(
        &locked.nodes,
        &task_id,
        &prune_ids,
        &new_ids,
        &deduped_specs,
    )?;
    validate_replan_graph(
        &mut tx,
        &task_id,
        &req.target_node_id,
        "DECOMPOSED",
        &prune_ids,
        &req.shared_child_ids,
        &deduped_specs,
    )
    .await?;

    crate::repo::fragment_usage::check_replan_budget(
        &mut tx,
        &task_id,
        &req.target_node_id,
        &prune_ids,
        Some((&req.glue_proof, &req.glue_helpers, &deduped_specs)),
    )
    .await
    .map_err(DataError::into_domain)?;

    let keep_json = serde_json::to_string(&req.keep_children)
        .map_err(|e| DomainError::Internal(format!("serialize keep_children: {e}")))?;
    let shared_json = serde_json::to_string(&req.shared_child_ids)
        .map_err(|e| DomainError::Internal(format!("serialize shared_child_ids: {e}")))?;
    let specs_json = serde_json::to_string(&deduped_specs)
        .map_err(|e| DomainError::Internal(format!("serialize child_specs: {e}")))?;

    const MAX_PENDING_PROPOSALS_PER_NODE: i64 = 5;
    const MAX_PENDING_PROPOSALS_PER_TASK: i64 = 20;

    let already_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM replan_proposals WHERE proposal_id = $1)")
            .bind(&req.proposal_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx)?;

    if !already_exists {
        // Supersede prior PENDING proposals from the same member targeting the
        // same node version so retries/revisions replace instead of piling up.
        sqlx::query(
            "UPDATE replan_proposals
             SET status = 'SUPERSEDED',
                 review_note = CASE WHEN review_note = '' THEN 'superseded by newer proposal from same proposer' ELSE review_note END,
                 reviewed_at = $5
             WHERE task_id = $1
               AND target_node_id = $2
               AND target_version = $3
               AND LOWER(proposer_member) = LOWER($4)
               AND status = 'PENDING'",
        )
        .bind(&task_id)
        .bind(&req.target_node_id)
        .bind(target_version)
        .bind(&req.proposer_member)
        .bind(req.now)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        let (node_pending, task_pending): (i64, i64) = sqlx::query_as(
            "SELECT
                 count(*) FILTER (WHERE target_node_id = $2),
                 count(*)
             FROM replan_proposals
             WHERE task_id = $1 AND status = 'PENDING'",
        )
        .bind(&task_id)
        .bind(&req.target_node_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        if node_pending >= MAX_PENDING_PROPOSALS_PER_NODE {
            return Err(DomainError::Conflict(format!(
                "node {} already has {node_pending} pending replan proposals (limit {MAX_PENDING_PROPOSALS_PER_NODE}); wait for planner review before proposing more",
                req.target_node_id
            )));
        }
        if task_pending >= MAX_PENDING_PROPOSALS_PER_TASK {
            return Err(DomainError::Conflict(format!(
                "task {task_id} already has {task_pending} pending replan proposals (limit {MAX_PENDING_PROPOSALS_PER_TASK}); wait for planner review before proposing more"
            )));
        }
    }

    let inserted = sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             proposer_model_id, proposer_model_family, proposer_harness, proposer_tier,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES (
             $1, $2, $3, $4,
             $5, $6, $7, $8,
             'PENDING', $9, $10, $11,
             $12, $13, $14, $15, $16
         ) ON CONFLICT (proposal_id) DO NOTHING",
    )
    .bind(&req.proposal_id)
    .bind(&task_id)
    .bind(&req.target_node_id)
    .bind(&req.proposer_member)
    .bind(&req.proposer_model_id)
    .bind(&req.proposer_model_family)
    .bind(&req.proposer_harness)
    .bind(&req.proposer_tier)
    .bind(&keep_json)
    .bind(&shared_json)
    .bind(&specs_json)
    .bind(&req.glue_proof)
    .bind(&req.glue_helpers)
    .bind(&req.rationale)
    .bind(target_version)
    .bind(req.now)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    // A replay of a verified proposal must neither duplicate it nor put an
    // already reviewed proposal back in PENDING.
    let (status, created_at) = if inserted.rows_affected() == 0 {
        sqlx::query_as::<_, (String, f64)>(
            "SELECT status, created_at FROM replan_proposals
             WHERE proposal_id = $1 AND task_id = $2 AND target_node_id = $3
               AND target_version = $4 AND proposer_member = $5",
        )
        .bind(&req.proposal_id)
        .bind(&task_id)
        .bind(&req.target_node_id)
        .bind(target_version)
        .bind(&req.proposer_member)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::Conflict("replan proposal ID already used".into()))?
    } else {
        super::verified::remember_proposal(
            &mut tx,
            &req.target_node_id,
            &req.proposal_id,
            &locked.target.status,
            affected.as_deref(),
        )
        .await?;
        ("PENDING".to_string(), req.now)
    };
    tx.commit().await.map_err(map_sqlx)?;
    Ok(json!({
        "proposal_id": req.proposal_id,
        "task_id": task_id,
        "target_node_id": req.target_node_id,
        "target_version": target_version,
        "status": status,
        "keep_children": req.keep_children,
        "shared_child_ids": req.shared_child_ids,
        "child_count": req.child_specs.len(),
        "created_at": created_at,
    }))
}
