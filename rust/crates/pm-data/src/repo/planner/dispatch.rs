use super::helpers::{
    authorize_locked_targets, canonical_node_lock_order, force_release_node_session_tx,
    locked_release_epoch, map_sqlx,
};
use crate::{repo::nodes::member_quota::lease_now, DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;

pub(super) async fn set_node_dispatch(
    repo: &PgRepositories,
    params: &SetNodeDispatchDbParams,
) -> Result<SetNodeDispatchResult, DomainError> {
    let started = std::time::Instant::now();
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    // Deduplicate & lock in ascending node_id order to prevent AB-BA deadlocks and N+1 queries.
    let mut sorted_ids = params.node_ids.clone();
    sorted_ids.sort();
    sorted_ids.dedup();
    if params.expected_lease_epoch.is_some()
        && (!params.paused || !params.force_release || sorted_ids.len() != 1)
    {
        return Err(DomainError::BadRequest(
            "expected_lease_epoch requires a single-node pause with force_release".into(),
        ));
    }
    let rows = sqlx::query(
        "SELECT n.node_id, n.status, n.lease_epoch, n.lease_expires_at, n.task_id \
         FROM nodes n \
         WHERE n.node_id = ANY($1) ORDER BY n.node_id ASC FOR UPDATE OF n",
    )
    .bind(&sorted_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if rows.len() != sorted_ids.len() {
        return Err(DomainError::NotFound(
            "one or more node_ids not found".into(),
        ));
    }

    authorize_locked_targets(&mut tx, &params.actor, &rows).await?;

    // Include lock waits in simulated fixture time. Production samples PostgreSQL.
    let checked_at = lease_now(&mut tx, params.now + started.elapsed().as_secs_f64())
        .await
        .map_err(DataError::into_domain)?;
    let mut released = Vec::new();
    let paused_flag = if params.paused { 1_i32 } else { 0_i32 };
    let pause_reason = if params.paused {
        params.reason.as_str()
    } else {
        ""
    };
    let pause_category = if params.paused {
        params.category.as_str()
    } else {
        ""
    };
    let pause_origin = if params.paused { "MANUAL" } else { "" };

    for r in &rows {
        let nid: String = r.try_get("node_id").map_err(map_sqlx)?;
        if params.paused && params.force_release {
            if let Some(epoch) = locked_release_epoch(r, params.expected_lease_epoch, checked_at)? {
                force_release_node_session_tx(&mut tx, &nid, epoch, checked_at).await?;
                released.push(nid.clone());
            }
        }
        sqlx::query(
            "UPDATE nodes \
             SET dispatch_paused = $1, pause_reason = $2, pause_category = $3, \
                 dispatch_pause_origin = $4 \
             WHERE node_id = $5",
        )
        .bind(paused_flag)
        .bind(pause_reason)
        .bind(pause_category)
        .bind(pause_origin)
        .bind(&nid)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        sqlx::query(
            "INSERT INTO dispatch_events(node_id, actor, paused, category, reason, created_at) \
             VALUES($1, $2, $3, $4, $5, $6)",
        )
        .bind(&nid)
        .bind(&params.actor_label)
        .bind(paused_flag)
        .bind(&params.category)
        .bind(&params.reason)
        .bind(checked_at)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    Ok(SetNodeDispatchResult {
        node_ids: sorted_ids,
        paused: params.paused,
        force_released: !released.is_empty(),
        released_node_ids: released,
    })
}

pub(super) async fn force_release_node(
    repo: &PgRepositories,
    actor: &PlannerActor,
    node_id: &str,
    reason: &str,
    expected_lease_epoch: Option<i32>,
    now: f64,
) -> Result<ForceReleaseNodeResult, DomainError> {
    let started = std::time::Instant::now();
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT n.status, n.lease_epoch, n.lease_expires_at, n.task_id \
         FROM nodes n \
         WHERE n.node_id = $1 FOR UPDATE OF n",
    )
    .bind(node_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Err(DomainError::NotFound(node_id.to_string()));
    };
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;

    let checked_at = lease_now(&mut tx, now + started.elapsed().as_secs_f64())
        .await
        .map_err(DataError::into_domain)?;
    let lease_epoch = locked_release_epoch(&row, expected_lease_epoch, checked_at)?
        .ok_or_else(|| DomainError::BadRequest("node is not leased".into()))?;
    force_release_node_session_tx(&mut tx, node_id, lease_epoch, checked_at).await?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(ForceReleaseNodeResult {
        node_id: node_id.to_string(),
        status: "OPEN".into(),
        released: true,
        reason: reason.to_string(),
    })
}

pub(super) async fn resolve_failure_aggregate(
    repo: &PgRepositories,
    actor: &PlannerActor,
    aggregate_id: i64,
    reason: &str,
    now: f64,
) -> Result<ResolveFailureAggregateResult, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT aggregate_id, task_id, status, paused_node_ids FROM failure_aggregates
             WHERE aggregate_id=$1 FOR UPDATE",
    )
    .bind(aggregate_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(aggregate_id.to_string()))?;
    let task_id: String = row.try_get("task_id").map_err(map_sqlx)?;
    let status: String = row.try_get("status").map_err(map_sqlx)?;
    let paused: Vec<String> = if status == "RESOLVED" {
        Vec::new()
    } else {
        let parsed: Vec<String> = serde_json::from_str(
            row.try_get::<String, _>("paused_node_ids")
                .map_err(map_sqlx)?
                .as_str(),
        )
        .map_err(|_| DomainError::Internal("invalid stored paused_node_ids".into()))?;
        // Canonicalize and lock `nodes` in strictly ascending `node_id` order
        // BEFORE locking `tasks FOR SHARE` so this path follows the global
        // `nodes (ASC) -> tasks` lock hierarchy and cannot deadlock with
        // `set_node_dispatch` + `update_task_policy`.
        canonical_node_lock_order(parsed)
    };
    let locked_nodes = if !paused.is_empty() {
        sqlx::query(
            "SELECT node_id, dispatch_paused, dispatch_pause_origin
                 FROM nodes
                 WHERE node_id = ANY($1)
                 ORDER BY node_id ASC
                 FOR UPDATE",
        )
        .bind(&paused)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?
    } else {
        Vec::new()
    };
    let task =
        sqlx::query("SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR SHARE")
            .bind(&task_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    let owner: Option<String> = task.try_get("owner_planner").map_err(map_sqlx)?;
    let co_planners: Vec<String> = serde_json::from_str(
        task.try_get::<String, _>("co_planners")
            .map_err(map_sqlx)?
            .as_str(),
    )
    .map_err(|_| DomainError::Internal("invalid stored co_planners".into()))?;
    check_can_manage_task(actor, owner.as_deref(), &co_planners, false)?;
    if status == "RESOLVED" {
        tx.commit().await.map_err(map_sqlx)?;
        return Ok(ResolveFailureAggregateResult {
            aggregate_id,
            status,
            reason: reason.to_string(),
            resumed_node_ids: Vec::new(),
            skipped_manual_pause_ids: Vec::new(),
        });
    }
    let origin = format!("AUTO_FAILURE_AGGREGATE_{aggregate_id}");
    let mut resumed = Vec::new();
    let mut skipped = Vec::new();
    for node in locked_nodes {
        let node_id: String = node.try_get("node_id").map_err(map_sqlx)?;
        let paused_now: i32 = node.try_get("dispatch_paused").map_err(map_sqlx)?;
        let node_origin: String = node.try_get("dispatch_pause_origin").map_err(map_sqlx)?;
        if paused_now != 0 && node_origin == origin {
            sqlx::query("UPDATE nodes SET dispatch_paused=0, pause_reason='', pause_category='', dispatch_pause_origin='' WHERE node_id=$1")
                .bind(&node_id).execute(&mut *tx).await.map_err(map_sqlx)?;
            sqlx::query("INSERT INTO dispatch_events(node_id,actor,paused,category,reason,created_at) VALUES($1,$2,0,'MANUAL',$3,$4)")
                .bind(&node_id).bind(actor.member_id.as_deref().unwrap_or(&actor.role))
                .bind(format!("Resolved failure aggregate {aggregate_id}: {reason}").chars().take(512).collect::<String>())
                .bind(now).execute(&mut *tx).await.map_err(map_sqlx)?;
            resumed.push(node_id);
        } else if paused_now != 0 {
            skipped.push(node_id);
        }
    }
    sqlx::query("UPDATE failure_aggregates SET status='RESOLVED', paused_node_ids='[]', resolved_at=$1, resolution_reason=$2, updated_at=$1 WHERE aggregate_id=$3")
        .bind(now).bind(reason).bind(aggregate_id).execute(&mut *tx).await.map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(ResolveFailureAggregateResult {
        aggregate_id,
        status: "RESOLVED".into(),
        reason: reason.into(),
        resumed_node_ids: resumed,
        skipped_manual_pause_ids: skipped,
    })
}
