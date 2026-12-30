use super::*;
use sha2::{Digest, Sha256};

pub(in super::super) async fn replan_node(
    repo: &PgRepositories,
    actor: &PlannerActor,
    req: &ResetNodeReplanRequest,
    operation_id: Option<&str>,
    expected_version: Option<i32>,
) -> Result<ResetNodeReplanResult, DomainError> {
    let node_id = req.node_id.trim();
    if node_id.is_empty() {
        return Err(DomainError::BadRequest("node_id is required".into()));
    }
    if expected_version.is_some_and(|version| version <= 0) {
        return Err(DomainError::BadRequest(
            "expected_version must be a positive integer".into(),
        ));
    }
    let operation_id = operation_id
        .map(|id| validate_entity_id("operation_id", id))
        .transpose()?;
    let receipt = operation_id.as_deref().map(|id| {
        let key = replan_receipt_key(actor, node_id, id);
        // Only the normalized target and optional version are business inputs.
        // The server timestamp is different on every retry.
        let payload = serde_json::json!([node_id, expected_version]).to_string();
        (key, format!("{:x}", Sha256::digest(payload.as_bytes())))
    });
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
    if !subtree_ids.iter().any(|id| id == node_id) {
        return Err(DomainError::Conflict(
            "replan subtree changed or missing".into(),
        ));
    }
    let target = sqlx::query(
        "SELECT task_id, status, version, replan_count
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

    let descendant_ids: Vec<String> = subtree_ids
        .iter()
        .filter(|id| id.as_str() != node_id)
        .cloned()
        .collect();

    let task_row = sqlx::query(
        "SELECT status, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR NO KEY UPDATE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    let owner: Option<String> = task_row.try_get("owner_planner").map_err(map_sqlx)?;
    let co_raw: String = task_row.try_get("co_planners").map_err(map_sqlx)?;
    check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;
    // The node lock serializes identical operations. Recheck authorization
    // before replay, but never apply current mutation preconditions to a receipt.
    if let Some((key, digest)) = &receipt {
        if let Some(result) = replay_receipt(&mut tx, key, digest).await? {
            tx.commit().await.map_err(map_sqlx)?;
            return Ok(result);
        }
    }
    if expected_version.is_some_and(|expected| expected != version) {
        return Err(DomainError::Conflict(
            "node version differs from expected_version".into(),
        ));
    }
    if grew {
        return Err(DomainError::Conflict(
            "replan subtree changed or missing".into(),
        ));
    }
    ensure_task_not_archived(task_row.try_get("status").map_err(map_sqlx)?)?;
    if status == "PRUNED" {
        return Err(DomainError::Conflict("cannot replan a pruned node".into()));
    }
    if replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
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

    // A live node outside the subtree may depend on a descendant without
    // sharing it via node_edges. Validate the reopened leaf before any writes.
    dag::validate_replan_graph(
        &mut tx,
        &task_id,
        node_id,
        "OPEN",
        &descendant_ids,
        &[],
        &[],
    )
    .await?;

    let budget = crate::repo::fragment_usage::check_replan_budget(
        &mut tx,
        &task_id,
        node_id,
        &descendant_ids,
        None,
    )
    .await
    .map_err(DataError::into_domain)?;

    let now = crate::lease_clock::lease_now(&mut tx, req.now)
        .await
        .map_err(DataError::into_domain)?;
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

    if !descendant_ids.is_empty() {
        sqlx::query(
            "UPDATE nodes SET status='PRUNED',settlement_mode=NULL,verifying_job_id=NULL,claimed_by=NULL,lease_started_at=NULL,lease_expires_at=NULL,
                              initial_activity_deadline_at=NULL,session_deadline_at=NULL,
                              max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0
             WHERE node_id = ANY($1) AND status <> 'PRUNED'",
        )
        .bind(&descendant_ids)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    let updated = sqlx::query(
        "UPDATE nodes SET version=version+1,replan_count=replan_count+1,status='OPEN',settlement_mode=NULL,verifying_job_id=NULL,
                lease_released_at=CASE WHEN status='LEASED' THEN LEAST(lease_expires_at, $3) ELSE lease_released_at END,
                claimed_by=NULL,lease_started_at=NULL,lease_expires_at=NULL,initial_activity_deadline_at=NULL,
                session_deadline_at=NULL,max_verify_attempts=NULL,token_budget=NULL,
                verify_attempts_used=0,glue_proof=NULL,glue_helpers='',
                verified_body=NULL,verified_helpers='',draft_checkpoint=NULL,
                first_false_family=NULL,first_false_version=NULL
         WHERE node_id=$1 AND version=$2
         RETURNING version",
    )
    .bind(node_id)
    .bind(version)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    sqlx::query(
        "UPDATE replan_proposals
         SET status = 'SUPERSEDED'
         WHERE target_node_id = ANY($1) AND status = 'PENDING'",
    )
    .bind(&subtree_ids)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    // The reset target is OPEN, so the last leaf completion will advance the generation.
    apply::reopen_task(
        &mut tx,
        &task_id,
        false,
        budget.is_some_and(ReplanBudget::recovering),
    )
    .await?;
    let new_version: i32 = updated.try_get("version").map_err(map_sqlx)?;
    let result = ResetNodeReplanResult {
        node_id: node_id.to_string(),
        version: new_version,
        status: "OPEN".into(),
        replanned_at: now,
    };
    if let Some((key, digest)) = &receipt {
        let encoded = serde_json::to_string(&result)
            .map_err(|e| DomainError::Internal(format!("encode replan receipt: {e}")))?;
        insert_receipt(&mut tx, key, digest, &encoded)
            .await
            .map_err(DataError::into_domain)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    Ok(result)
}
