//! Replanning mutations hold node locks in order before locking the task.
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

pub(super) fn parse_replan_child_specs(raw: &str) -> Result<Vec<ChildNodeSpec>, DomainError> {
    let items: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| DomainError::BadRequest(format!("invalid child_specs JSON: {e}")))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| DomainError::BadRequest("each child_spec must be an object".into()))?;
        let node_id = obj
            .get("node_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.node_id is required".into()))?
            .to_string();
        let statement = obj
            .get("statement")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.statement is required".into()))?
            .to_string();
        let str_list = |key: &str| -> Vec<String> {
            obj.get(key)
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let opt_tier = |key: &str| -> Option<String> {
            obj.get(key).and_then(|v| v.as_str()).map(str::to_string)
        };
        let difficulty = match obj.get("difficulty").and_then(|v| v.as_str()) {
            Some("hard") => "hard",
            Some("chore") => "chore",
            _ => "normal",
        };
        out.push(ChildNodeSpec {
            node_id,
            hole_name: obj
                .get("hole_name")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            statement,
            imports: str_list("imports"),
            depends_on: str_list("depends_on"),
            difficulty: difficulty.to_string(),
            min_tier: opt_tier("min_tier"),
            preferred_tier: opt_tier("preferred_tier"),
            hypothesis_changes: str_list("hypothesis_changes"),
            planner_guidance: obj
                .get("planner_guidance")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(out)
}

pub(super) async fn approve_replan_proposal(
    repo: &PgRepositories,
    actor: &PlannerActor,
    proposal_id: &str,
    reviewer: &str,
    review_note: &str,
    now: f64,
) -> Result<serde_json::Value, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let row = sqlx::query(
        "SELECT proposal_id, task_id, target_node_id, status, proposer_member, \
                proposer_model_id, proposer_model_family, proposer_harness, \
                keep_children, shared_child_ids, child_specs, glue_proof, glue_helpers, \
                target_version \
         FROM replan_proposals WHERE proposal_id = $1",
    )
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Err(DomainError::NotFound(proposal_id.to_string()));
    };
    let task_id: String = row.try_get("task_id").map_err(map_sqlx)?;
    let target_node_id: String = row.try_get("target_node_id").map_err(map_sqlx)?;
    let target_version: i32 = row.try_get("target_version").map_err(map_sqlx)?;
    let proposer_member: String = row.try_get("proposer_member").map_err(map_sqlx)?;
    let proposer_model_id: String = row.try_get("proposer_model_id").map_err(map_sqlx)?;
    let proposer_model_family: String = row.try_get("proposer_model_family").map_err(map_sqlx)?;
    let proposer_harness: String = row.try_get("proposer_harness").map_err(map_sqlx)?;
    let raw_keep: String = row.try_get("keep_children").map_err(map_sqlx)?;
    let raw_shared: String = row.try_get("shared_child_ids").map_err(map_sqlx)?;
    let raw_children: String = row.try_get("child_specs").map_err(map_sqlx)?;
    let glue_proof: String = row.try_get("glue_proof").map_err(map_sqlx)?;
    let glue_helpers: String = row.try_get("glue_helpers").map_err(map_sqlx)?;
    let keep_children = decode_str_list(&raw_keep)?;
    let shared_child_ids = decode_str_list(&raw_shared)?;
    let children = parse_replan_child_specs(&raw_children)?;

    // Lock the target subtree plus explicitly shared children in strictly
    // ascending node_id order BEFORE touching the task row (repo-wide lock
    // hierarchy: nodes asc -> tasks -> proposal).
    let locked_nodes = sqlx::query(
        "WITH RECURSIVE sub(node_id) AS ( \
             SELECT $1::text \
             UNION SELECT n.node_id FROM nodes n JOIN sub s ON n.parent_node_id = s.node_id \
         ) \
         SELECT node_id, task_id, status, version, replan_count, imports \
         FROM nodes WHERE node_id IN (SELECT node_id FROM sub) OR node_id = ANY($2) \
         ORDER BY node_id ASC FOR UPDATE",
    )
    .bind(&target_node_id)
    .bind(&shared_child_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(node_row) = locked_nodes.iter().find(|r| {
        r.try_get::<String, _>("node_id").ok().as_deref() == Some(target_node_id.as_str())
    }) else {
        return Err(DomainError::NotFound(target_node_id.clone()));
    };
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;
    let status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1 FOR UPDATE")
            .bind(proposal_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    if status != "PENDING" {
        return Err(DomainError::Conflict(format!(
            "replan proposal is no longer pending (current status: {status})"
        )));
    }
    let node_task: String = node_row.try_get("task_id").map_err(map_sqlx)?;
    if node_task != task_id {
        return Err(DomainError::Conflict(
            "replan proposal task does not match target node".into(),
        ));
    }
    let node_status: String = node_row.try_get("status").map_err(map_sqlx)?;
    if node_status == "PRUNED" {
        return Err(DomainError::Conflict(
            "cannot approve a replan for a pruned node".into(),
        ));
    }
    let node_version: i32 = node_row.try_get("version").map_err(map_sqlx)?;
    if node_version != target_version {
        return Err(DomainError::Conflict(
            "target node changed since proposal was created".into(),
        ));
    }
    let replan_count: i32 = node_row.try_get("replan_count").map_err(map_sqlx)?;
    if replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
    }
    let node_imports: String = node_row.try_get("imports").map_err(map_sqlx)?;

    let existing_children: Vec<String> =
        sqlx::query_scalar("SELECT node_id FROM nodes WHERE parent_node_id = $1 AND task_id = $2")
            .bind(&target_node_id)
            .bind(&task_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_sqlx)?;

    let mut new_child_ids: Vec<String> = Vec::with_capacity(children.len());
    for child in &children {
        if new_child_ids.iter().any(|id| id == &child.node_id) {
            return Err(DomainError::Conflict(format!(
                "duplicate child node_id {}",
                child.node_id
            )));
        }
        let imports_json = if child.imports.is_empty() {
            node_imports.clone()
        } else {
            serde_json::to_string(&child.imports)
                .map_err(|e| DomainError::Internal(format!("encode child imports: {e}")))?
        };
        let deps_json = serde_json::to_string(&child.depends_on)
            .map_err(|e| DomainError::Internal(format!("encode child depends_on: {e}")))?;
        let hyp_json = serde_json::to_string(&child.hypothesis_changes)
            .map_err(|e| DomainError::Internal(format!("encode hypothesis_changes: {e}")))?;
        let difficulty = match child.difficulty.as_str() {
            "hard" => "hard",
            "chore" => "chore",
            _ => "normal",
        };
        let inserted: Option<String> = sqlx::query_scalar(
            "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, depends_on, \
                                difficulty, min_tier, preferred_tier, hypothesis_changes, planner_guidance) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) \
             ON CONFLICT (node_id) DO NOTHING RETURNING node_id",
        )
        .bind(&child.node_id)
        .bind(&task_id)
        .bind(&target_node_id)
        .bind(&child.statement)
        .bind(&imports_json)
        .bind(&deps_json)
        .bind(difficulty)
        .bind(&child.min_tier)
        .bind(&child.preferred_tier)
        .bind(&hyp_json)
        .bind(&child.planner_guidance)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if inserted.is_none() {
            return Err(DomainError::Conflict(format!(
                "child node {} already exists",
                child.node_id
            )));
        }
        new_child_ids.push(child.node_id.clone());
    }

    for shared_id in &shared_child_ids {
        if shared_id == &target_node_id {
            return Err(DomainError::Conflict(
                "cannot reference target node as its own shared child".into(),
            ));
        }
        let shared_row = sqlx::query("SELECT task_id, status FROM nodes WHERE node_id = $1")
            .bind(shared_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?
            .ok_or_else(|| DomainError::NotFound(format!("shared child {shared_id}")))?;
        let shared_task: String = shared_row.try_get("task_id").map_err(map_sqlx)?;
        if shared_task != task_id {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        let shared_status: String = shared_row.try_get("status").map_err(map_sqlx)?;
        if shared_status == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        sqlx::query(
            "INSERT INTO node_edges(task_id, parent_id, child_id) VALUES ($1,$2,$3) \
             ON CONFLICT (task_id, parent_id, child_id) DO NOTHING",
        )
        .bind(&task_id)
        .bind(&target_node_id)
        .bind(shared_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }

    let prune_roots: Vec<String> = existing_children
        .into_iter()
        .filter(|id| {
            !keep_children.contains(id)
                && !shared_child_ids.contains(id)
                && !new_child_ids.contains(id)
        })
        .collect();
    let mut pruned_ids: Vec<String> = Vec::new();
    if !prune_roots.is_empty() {
        pruned_ids = sqlx::query_scalar(
            "WITH RECURSIVE d(node_id) AS ( \
                 SELECT node_id FROM nodes WHERE node_id = ANY($1) \
                 UNION SELECT n.node_id FROM nodes n JOIN d ON n.parent_node_id = d.node_id \
             ) \
             UPDATE nodes SET status='PRUNED', claimed_by=NULL, lease_expires_at=NULL, \
                 initial_activity_deadline_at=NULL, session_deadline_at=NULL, \
                 max_verify_attempts=NULL, token_budget=NULL, verify_attempts_used=0 \
             WHERE node_id IN (SELECT node_id FROM d) AND status <> 'PRUNED' \
             RETURNING node_id",
        )
        .bind(&prune_roots)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }

    let next_status =
        if new_child_ids.is_empty() && shared_child_ids.is_empty() && keep_children.is_empty() {
            "OPEN"
        } else {
            "DECOMPOSED"
        };
    let updated_version: i32 = sqlx::query_scalar(
        "UPDATE nodes SET status=$1, glue_proof=$2, glue_helpers=$3, \
             version=version+1, replan_count=replan_count+1, \
             claimed_by=NULL, lease_expires_at=NULL, initial_activity_deadline_at=NULL, \
             session_deadline_at=NULL, max_verify_attempts=NULL, token_budget=NULL, \
             verify_attempts_used=0, verified_body=NULL, verified_helpers='', \
             draft_checkpoint=NULL, first_false_family=NULL, first_false_version=NULL, \
             contributor=$4, model_id=$5, model_family=$6, harness=$7 \
         WHERE node_id=$8 AND version=$9 RETURNING version",
    )
    .bind(next_status)
    .bind(&glue_proof)
    .bind(&glue_helpers)
    .bind(&proposer_member)
    .bind(&proposer_model_id)
    .bind(&proposer_model_family)
    .bind(&proposer_harness)
    .bind(&target_node_id)
    .bind(target_version)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let updated = sqlx::query(
        "UPDATE replan_proposals SET status='APPROVED', reviewed_by=$1, review_note=$2, \
             reviewed_at=$3 WHERE proposal_id=$4 AND status='PENDING'",
    )
    .bind(reviewer)
    .bind(review_note)
    .bind(now)
    .bind(proposal_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if updated.rows_affected() != 1 {
        return Err(DomainError::Conflict(
            "replan proposal is no longer pending".into(),
        ));
    }

    sqlx::query("UPDATE tasks SET merged_source=NULL, merge_error=NULL WHERE task_id=$1")
        .bind(&task_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

    let mut touched: Vec<String> = Vec::with_capacity(2 + new_child_ids.len() + pruned_ids.len());
    touched.push(target_node_id.clone());
    touched.extend(new_child_ids.clone());
    touched.extend(pruned_ids.clone());
    crate::summary_changes::touch_node_summary_changes(&mut tx, &touched)
        .await
        .map_err(DataError::into_domain)?;
    tx.commit().await.map_err(map_sqlx)?;

    Ok(serde_json::json!({
        "proposal_id": proposal_id,
        "status": "APPROVED",
        "reviewed_by": reviewer,
        "reviewed_at": now,
        "target_node_id": target_node_id,
        "version": updated_version,
        "node_status": next_status,
        "children": new_child_ids,
        "pruned_child_ids": pruned_ids,
    }))
}
