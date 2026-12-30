use super::helpers::{authorize_locked_targets, map_sqlx};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;

pub(super) async fn set_node_guidance(
    repo: &PgRepositories,
    actor: &PlannerActor,
    node_id: &str,
    guidance: &str,
    expected: Option<&pm_domain::GuidanceBaseline>,
) -> Result<SetNodeGuidanceResult, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT n.task_id, n.version, n.planner_guidance FROM nodes n WHERE n.node_id = $1 FOR UPDATE OF n",
    )
    .bind(node_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Err(DomainError::NotFound(node_id.to_string()));
    };
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;

    // Guidance edits do not increment the proof version. Check both under the node lock.
    if let Some(base) = expected {
        if row.try_get::<i32, _>("version").map_err(map_sqlx)? != base.version
            || row
                .try_get::<String, _>("planner_guidance")
                .map_err(map_sqlx)?
                != base.planner_guidance
        {
            return Err(DomainError::Conflict("node guidance changed".into()));
        }
    }
    sqlx::query("UPDATE nodes SET planner_guidance = $1 WHERE node_id = $2")
        .bind(guidance)
        .bind(node_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(SetNodeGuidanceResult {
        node_id: node_id.to_string(),
        planner_guidance: guidance.to_string(),
    })
}

pub(super) async fn set_node_routing(
    repo: &PgRepositories,
    params: &SetNodeRoutingDbParams,
) -> Result<SetNodeRoutingResult, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT n.difficulty, n.min_tier, n.preferred_tier, n.task_id \
         FROM nodes n \
         WHERE n.node_id = $1 FOR UPDATE OF n",
    )
    .bind(&params.node_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Err(DomainError::NotFound(params.node_id.clone()));
    };
    authorize_locked_targets(&mut tx, &params.actor, std::slice::from_ref(&row)).await?;

    let current_diff: String = row.try_get("difficulty").map_err(map_sqlx)?;
    let current_min: Option<String> = row.try_get("min_tier").map_err(map_sqlx)?;
    let current_pref: Option<String> = row.try_get("preferred_tier").map_err(map_sqlx)?;

    let difficulty = params.difficulty.clone().unwrap_or(current_diff);
    let min_tier = match &params.min_tier {
        None => current_min,
        Some(opt) => opt.clone(),
    };
    let preferred_tier = match &params.preferred_tier {
        None => current_pref,
        Some(opt) => opt.clone(),
    };

    sqlx::query(
        "UPDATE nodes SET difficulty = $1, min_tier = $2, preferred_tier = $3 \
         WHERE node_id = $4",
    )
    .bind(&difficulty)
    .bind(&min_tier)
    .bind(&preferred_tier)
    .bind(&params.node_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(SetNodeRoutingResult {
        node_id: params.node_id.clone(),
        difficulty,
        min_tier,
        preferred_tier,
    })
}

pub(super) async fn node_task_id(
    repo: &PgRepositories,
    node_id: &str,
) -> Result<Option<String>, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_only()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query("SELECT task_id FROM nodes WHERE node_id = $1")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    row.map(|r| r.try_get("task_id").map_err(map_sqlx))
        .transpose()
}
