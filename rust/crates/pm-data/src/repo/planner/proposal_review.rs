use super::helpers::{decode_str_list, map_sqlx};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;

pub(super) async fn reject_replan_proposal(
    repo: &PgRepositories,
    actor: &PlannerActor,
    proposal_id: &str,
    reviewer: &str,
    review_note: &str,
    now: f64,
) -> Result<RejectReplanProposalResult, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    // Global lock order `nodes -> tasks -> replan_proposals`:
    // resolve `task_id` unlocked, lock `tasks` FOR SHARE and authorize,
    // then lock `replan_proposals` FOR UPDATE so concurrent approve/replan
    // and reject never invert lock order (`40P01`).
    let task_id: Option<String> =
        sqlx::query_scalar("SELECT task_id FROM replan_proposals WHERE proposal_id = $1")
            .bind(proposal_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    let Some(task_id) = task_id else {
        return Err(DomainError::NotFound(proposal_id.to_string()));
    };
    let task_row = sqlx::query(
        "SELECT task_id, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR SHARE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    let owner: Option<String> = task_row.try_get("owner_planner").map_err(map_sqlx)?;
    let co_raw: String = task_row.try_get("co_planners").map_err(map_sqlx)?;
    check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;

    let row = sqlx::query(
        "SELECT p.proposal_id, p.task_id, p.target_node_id, p.status, p.proposer_member \
         FROM replan_proposals p \
         WHERE p.proposal_id = $1 FOR UPDATE OF p",
    )
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Err(DomainError::NotFound(proposal_id.to_string()));
    };

    actor.check_independent_review(row.try_get("proposer_member").map_err(map_sqlx)?)?;
    let status: String = row.try_get("status").map_err(map_sqlx)?;
    if status != "PENDING" {
        return Err(DomainError::Conflict(format!(
            "replan proposal is no longer pending (current status: {status})"
        )));
    }

    sqlx::query(
        "UPDATE replan_proposals \
         SET status = 'REJECTED', reviewed_by = $1, review_note = $2, reviewed_at = $3 \
         WHERE proposal_id = $4",
    )
    .bind(reviewer)
    .bind(review_note)
    .bind(now)
    .bind(proposal_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let res = RejectReplanProposalResult {
        proposal_id: row.try_get("proposal_id").map_err(map_sqlx)?,
        task_id: row.try_get("task_id").map_err(map_sqlx)?,
        target_node_id: row.try_get("target_node_id").map_err(map_sqlx)?,
        status: "REJECTED".into(),
        reviewed_by: reviewer.to_string(),
        review_note: review_note.to_string(),
        reviewed_at: now,
    };
    tx.commit().await.map_err(map_sqlx)?;
    Ok(res)
}
