//! Replanning mutations hold node locks in order before locking the task.
pub(crate) mod apply;
pub(crate) mod child_specs;
pub(crate) mod dag;
pub(crate) mod proposals;
pub(crate) mod validation;

use super::*;

pub(super) async fn replan_node(
    repo: &PgRepositories,
    actor: &PlannerActor,
    args: &serde_json::Value,
    now: f64,
) -> Result<serde_json::Value, DomainError> {
    let node_id = args
        .get("node_id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    // Collect and lock target + all descendants in strictly ascending node_id
    // order BEFORE locking the task row (preserving the global nodes -> tasks
    // lock hierarchy and preventing AB-BA deadlocks).
    let subtree_ids: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE descendants AS (
             SELECT node_id FROM nodes WHERE node_id = $1
             UNION
             SELECT n.node_id FROM nodes n JOIN descendants d ON n.parent_node_id = d.node_id
         )
         SELECT node_id FROM nodes
         WHERE node_id IN (SELECT node_id FROM descendants)
         ORDER BY node_id ASC
         FOR UPDATE",
    )
    .bind(node_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if subtree_ids.is_empty() {
        return Err(DomainError::NotFound(node_id.into()));
    }
    // A concurrent decomposition could have committed while we waited for
    // the parent. Abort instead of extending the lock set out of order.
    let grew: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE parent_node_id = ANY($1) AND NOT (node_id = ANY($1)))",
    )
    .bind(&subtree_ids)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if grew || !subtree_ids.iter().any(|id| id == node_id) {
        return Err(DomainError::Conflict(
            "replan subtree changed or missing".into(),
        ));
    }
    let target = sqlx::query(
        "SELECT task_id, status, version, replan_count, parent_node_id
         FROM nodes
         WHERE node_id = $1",
    )
    .bind(node_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
    let task_id: String = target.try_get("task_id").map_err(map_sqlx)?;
    let status: String = target.try_get("status").map_err(map_sqlx)?;
    let version: i32 = target.try_get("version").map_err(map_sqlx)?;
    let replan_count: i32 = target.try_get("replan_count").map_err(map_sqlx)?;
    let parent: Option<String> = target.try_get("parent_node_id").map_err(map_sqlx)?;

    let descendant_ids: Vec<String> = subtree_ids
        .iter()
        .filter(|id| id.as_str() != node_id)
        .cloned()
        .collect();

    let task_row = sqlx::query(
        "SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR NO KEY UPDATE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    let owner: Option<String> = task_row.try_get("owner_planner").map_err(map_sqlx)?;
    let co_raw: String = task_row.try_get("co_planners").map_err(map_sqlx)?;
    check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;
    if status == "PRUNED" {
        return Err(DomainError::Conflict("cannot replan a pruned node".into()));
    }
    if replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
    }
    let has_keep_children = match args.get("keep_children") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Array(items)) => !items.is_empty(),
        Some(_) => {
            return Err(DomainError::BadRequest(
                "keep_children must be an array".into(),
            ));
        }
    };
    let has_unsupported_payload = has_keep_children
        || args.get("proof_body").is_some_and(|v| !v.is_null())
        || args.get("child_specs").is_some_and(|v| !v.is_null())
        || args.get("glue_proof").is_some_and(|v| !v.is_null());
    if has_unsupported_payload {
        return Err(DomainError::ServiceUnavailable(
            "native replan proof and decomposition verification requires the upstream Lean verifier".into(),
        ));
    }
    if args.get("new_statement").is_some_and(|v| !v.is_null()) {
        if parent.is_none() {
            return Err(DomainError::BadRequest(
                "the root statement is frozen and cannot be changed".into(),
            ));
        }
        return Err(DomainError::ServiceUnavailable(
            "native statement changes require upstream Lean revalidation".into(),
        ));
    }

    if !descendant_ids.is_empty() {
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
        .bind(&descendant_ids)
        .bind(&subtree_ids)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if externally_shared {
            return Err(DomainError::Conflict(
                "cannot replan subtree while a descendant is shared by an active parent".into(),
            ));
        }
    }

    // Close any active contribution sessions on the target node and all pruned descendants.
    sqlx::query(
        "UPDATE contribution_sessions
         SET outcome = 'FORCE_RELEASED', ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         WHERE node_id = ANY($2) AND outcome = 'ACTIVE'",
    )
    .bind(now)
    .bind(&subtree_ids)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    // Remove outgoing shared-child edges so the replanned node does not stay
    // permanently blocked by HAS_ACTIVE_CHILD.
    sqlx::query("DELETE FROM node_edges WHERE parent_id = ANY($1)")
        .bind(&subtree_ids)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

    let mut touched_nodes = Vec::with_capacity(descendant_ids.len() + 1);
    if !descendant_ids.is_empty() {
        let pruned_ids: Vec<String> = sqlx::query_scalar(
            "UPDATE nodes SET status='PRUNED',claimed_by=NULL,lease_expires_at=NULL,
                              initial_activity_deadline_at=NULL,session_deadline_at=NULL,
                              max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0
             WHERE node_id = ANY($1) AND status <> 'PRUNED'
             RETURNING node_id",
        )
        .bind(&descendant_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        touched_nodes.extend(pruned_ids);
    }
    let updated = sqlx::query(
        "UPDATE nodes SET version=version+1,replan_count=replan_count+1,status='OPEN',
                claimed_by=NULL,lease_expires_at=NULL,initial_activity_deadline_at=NULL,
                session_deadline_at=NULL,max_verify_attempts=NULL,token_budget=NULL,
                verify_attempts_used=0,glue_proof=NULL,glue_helpers='',
                verified_body=NULL,verified_helpers='',draft_checkpoint=NULL,
                first_false_family=NULL,first_false_version=NULL
         WHERE node_id=$1 AND version=$2
         RETURNING version",
    )
    .bind(node_id)
    .bind(version)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    touched_nodes.push(node_id.to_string());
    sqlx::query(
        "UPDATE replan_proposals
         SET status = 'SUPERSEDED'
         WHERE target_node_id = ANY($1) AND status = 'PENDING'",
    )
    .bind(&subtree_ids)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    crate::summary_changes::touch_node_summary_changes(&mut tx, &touched_nodes)
        .await
        .map_err(DataError::into_domain)?;
    sqlx::query("UPDATE tasks SET merged_source=NULL,merge_error=NULL WHERE task_id=$1")
        .bind(&task_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(
        serde_json::json!({"node_id": node_id, "version": updated.try_get::<i32,_>("version").map_err(map_sqlx)?, "status": "OPEN", "replanned_at": now}),
    )
}

pub(super) async fn review_count_counterexample(
    repo: &PgRepositories,
    actor: &PlannerActor,
    args: &serde_json::Value,
    now: f64,
) -> Result<serde_json::Value, DomainError> {
    let node_id = args
        .get("node_id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
    let failure_id = args
        .get("failure_id")
        .and_then(|v| v.as_i64())
        .filter(|v| *v > 0)
        .ok_or_else(|| DomainError::BadRequest("failure_id must be a positive integer".into()))?;
    let decision = args
        .get("decision")
        .and_then(|v| v.as_str())
        .ok_or_else(|| DomainError::BadRequest("decision is required".into()))?;
    if !matches!(decision, "confirm" | "dismiss") {
        return Err(DomainError::BadRequest(
            "decision must be confirm or dismiss".into(),
        ));
    }
    let note = args
        .get("review_note")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 2048)
        .ok_or_else(|| {
            DomainError::BadRequest("review_note must be non-empty and at most 2048 bytes".into())
        })?;
    let reviewer = actor.member_id.as_deref().unwrap_or(actor.role.as_str());
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let node = sqlx::query("SELECT task_id,version,status FROM nodes WHERE node_id=$1 FOR UPDATE")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&node)).await?;
    let version: i32 = node.try_get("version").map_err(map_sqlx)?;
    let status: String = node.try_get("status").map_err(map_sqlx)?;
    let raw: String = sqlx::query_scalar("SELECT count_counterexample FROM negative_cache WHERE id=$1 AND node_id=$2 AND version=$3 AND count_counterexample IS NOT NULL FOR UPDATE")
        .bind(failure_id).bind(node_id).bind(version).fetch_optional(&mut *tx).await.map_err(map_sqlx)?
        .ok_or_else(|| DomainError::Conflict("counterexample is not for the current active node version".into()))?;
    let mut evidence: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| DomainError::Internal(format!("invalid counterexample: {e}")))?;
    let disposition = if decision == "confirm" {
        "CONFIRMED"
    } else {
        "DISMISSED"
    };
    let was_pending = {
        let prior = evidence
            .get("disposition")
            .and_then(|v| v.as_str())
            .unwrap_or("PENDING");
        if prior != "PENDING" && prior != disposition {
            return Err(DomainError::Conflict(
                "counterexample was already reviewed".into(),
            ));
        }
        prior == "PENDING"
    };
    if was_pending && decision == "confirm" {
        if !matches!(status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN") {
            return Err(DomainError::Conflict(
                "confirmation requires an unresolved leaf".into(),
            ));
        }
        if status == "LEASED" {
            sqlx::query(
                "UPDATE contribution_sessions
                 SET outcome = 'FORCE_RELEASED', ended_at = $1,
                     active_seconds = GREATEST(0.0, last_activity_at - started_at)
                 WHERE node_id = $2 AND outcome = 'ACTIVE'",
            )
            .bind(now)
            .bind(node_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        }
        sqlx::query(
            "UPDATE nodes SET status='NEEDS_REPLAN',claimed_by=NULL,lease_expires_at=NULL,\
             initial_activity_deadline_at=NULL,session_deadline_at=NULL,\
             max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0 \
             WHERE node_id=$1",
        )
        .bind(node_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    if was_pending {
        evidence["disposition"] = serde_json::json!(disposition);
        evidence["review_note"] = serde_json::json!(note);
        evidence["reviewed_by"] = serde_json::json!(reviewer);
        evidence["reviewed_at"] = serde_json::json!(now);
        sqlx::query("UPDATE negative_cache SET count_counterexample=$1 WHERE id=$2")
            .bind(evidence.to_string())
            .bind(failure_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        crate::summary_changes::touch_node_summary_change_by_id(&mut tx, node_id)
            .await
            .map_err(DataError::into_domain)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    let resulting_status = if was_pending && decision == "confirm" {
        "NEEDS_REPLAN"
    } else {
        status.as_str()
    };
    Ok(
        serde_json::json!({"node_id":node_id,"version":version,"failure_id":failure_id,"disposition":disposition,"status":resulting_status}),
    )
}
