//! Native PostgreSQL transactions for replan proposals and child-preserving
//! replan decompositions (`propose_replan`, `approve_replan_proposal`, and
//! `replan_node(action="execute")` with `keep_children` / `child_specs` / `glue_proof`).
//!
//! Global lock ordering: `nodes (node_id ASC)` -> `tasks` -> `replan_proposals`.
use super::super::helpers::{authorize_locked_targets, decode_str_list, map_sqlx};
use super::dag::{
    compute_kept_and_pruned, dedup_children, reject_duplicate_ids, validate_replan_graph,
};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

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

fn decode_proposal_row(row: &sqlx::postgres::PgRow) -> Result<ReplanProposalDetail, DomainError> {
    let keep_raw: String = row.try_get("keep_children").map_err(map_sqlx)?;
    let shared_raw: String = row.try_get("shared_child_ids").map_err(map_sqlx)?;
    let specs_raw: String = row.try_get("child_specs").map_err(map_sqlx)?;
    let keep_children = decode_str_list(&keep_raw)?;
    let shared_child_ids = decode_str_list(&shared_raw)?;
    let child_specs: Vec<ChildNodeSpec> = serde_json::from_str(&specs_raw)
        .map_err(|e| DomainError::Internal(format!("invalid proposal child_specs JSON: {e}")))?;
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

    let subtree_ids: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE descendants AS (
             SELECT node_id FROM nodes WHERE node_id = $1
             UNION
             SELECT n.node_id FROM nodes n JOIN descendants d ON n.parent_node_id = d.node_id
         )
         SELECT node_id FROM descendants",
    )
    .bind(&req.target_node_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if subtree_ids.is_empty() {
        return Err(DomainError::NotFound(req.target_node_id.clone()));
    }

    let mut lock_ids: BTreeSet<String> = subtree_ids.iter().cloned().collect();
    lock_ids.extend(req.keep_children.iter().cloned());
    lock_ids.extend(req.shared_child_ids.iter().cloned());
    for child in &deduped_specs {
        lock_ids.insert(child.node_id.clone());
        lock_ids.extend(child.depends_on.iter().cloned());
    }
    let ordered: Vec<String> = lock_ids.into_iter().collect();
    let rows = sqlx::query(
        "SELECT node_id, task_id, parent_node_id, status, version, replan_count
         FROM nodes
         WHERE node_id = ANY($1)
         ORDER BY node_id ASC
         FOR SHARE",
    )
    .bind(&ordered)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let mut by_id = BTreeMap::new();
    for row in rows {
        let id: String = row.try_get("node_id").map_err(map_sqlx)?;
        by_id.insert(
            id,
            (
                row.try_get::<String, _>("task_id").map_err(map_sqlx)?,
                row.try_get::<Option<String>, _>("parent_node_id")
                    .map_err(map_sqlx)?,
                row.try_get::<String, _>("status").map_err(map_sqlx)?,
                row.try_get::<i32, _>("version").map_err(map_sqlx)?,
                row.try_get::<i32, _>("replan_count").map_err(map_sqlx)?,
            ),
        );
    }

    let Some((task_id, _, target_status, target_version, replan_count)) =
        by_id.get(&req.target_node_id)
    else {
        return Err(DomainError::NotFound(req.target_node_id.clone()));
    };
    let task_id = task_id.clone();
    let target_version = *target_version;
    let replan_count = *replan_count;
    if matches!(target_status.as_str(), "PRUNED" | "VERIFIED") {
        return Err(DomainError::Conflict(format!(
            "cannot propose replan for {target_status} node"
        )));
    }
    if replan_count >= 5 {
        return Err(DomainError::Conflict("node replan limit reached".into()));
    }
    if target_version != req.expected_version {
        return Err(DomainError::Conflict(
            "target node version changed during glue verification; retry proposal".into(),
        ));
    }

    // Lock task row `FOR SHARE` after node locks (`nodes -> tasks` hierarchy).
    let task_status: String =
        sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1 FOR SHARE")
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

    for keep_id in &req.keep_children {
        let Some((ktask, kparent, kstatus, _, _)) = by_id.get(keep_id) else {
            return Err(DomainError::NotFound(format!("keep child {keep_id}")));
        };
        if ktask != &task_id {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} belongs to a different task"
            )));
        }
        if kstatus == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} is PRUNED"
            )));
        }
        if kparent.as_deref() != Some(req.target_node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "keep_children entry {keep_id} is not a direct child of {}",
                req.target_node_id
            )));
        }
    }

    let subtree_set: BTreeSet<&str> = subtree_ids.iter().map(String::as_str).collect();
    for shared_id in &req.shared_child_ids {
        let Some((stask, _, sstatus, _, _)) = by_id.get(shared_id) else {
            return Err(DomainError::NotFound(format!("shared child {shared_id}")));
        };
        if stask != &task_id {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if sstatus == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        if subtree_set.contains(shared_id.as_str()) {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} is inside target subtree; use keep_children for direct children"
            )));
        }
    }

    let mut new_ids = BTreeSet::new();
    for child in &deduped_specs {
        if !new_ids.insert(child.node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate child_spec node_id {}",
                child.node_id
            )));
        }
        if by_id.contains_key(&child.node_id) {
            return Err(DomainError::Conflict(format!(
                "child node_id {} already exists",
                child.node_id
            )));
        }
    }

    let (_, prune_ids) = compute_kept_and_pruned(
        &mut tx,
        &req.target_node_id,
        &subtree_ids,
        &req.keep_children,
    )
    .await?;

    for child in &deduped_specs {
        for dep in &child.depends_on {
            if dep == &child.node_id {
                return Err(DomainError::BadRequest(format!(
                    "child {} cannot depend on itself",
                    child.node_id
                )));
            }
            if new_ids.contains(dep.as_str()) {
                continue;
            }
            if prune_ids.iter().any(|p| p == dep) {
                return Err(DomainError::Conflict(format!(
                    "child {} cannot depend on pruned node {dep}",
                    child.node_id
                )));
            }
            let Some((dtask, _, dstatus, _, _)) = by_id.get(dep) else {
                return Err(DomainError::NotFound(format!("dependency node {dep}")));
            };
            if dtask != &task_id || dstatus == "PRUNED" {
                return Err(DomainError::Conflict(format!(
                    "invalid dependency node {dep} for child {}",
                    child.node_id
                )));
            }
        }
    }

    validate_replan_graph(
        &mut tx,
        &task_id,
        &req.target_node_id,
        &prune_ids,
        &req.shared_child_ids,
        &deduped_specs,
    )
    .await?;

    let keep_json = serde_json::to_string(&req.keep_children)
        .map_err(|e| DomainError::Internal(format!("serialize keep_children: {e}")))?;
    let shared_json = serde_json::to_string(&req.shared_child_ids)
        .map_err(|e| DomainError::Internal(format!("serialize shared_child_ids: {e}")))?;
    let specs_json = serde_json::to_string(&deduped_specs)
        .map_err(|e| DomainError::Internal(format!("serialize child_specs: {e}")))?;

    sqlx::query(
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
         )",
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

    tx.commit().await.map_err(map_sqlx)?;
    Ok(json!({
        "proposal_id": req.proposal_id,
        "task_id": task_id,
        "target_node_id": req.target_node_id,
        "target_version": target_version,
        "status": "PENDING",
        "keep_children": req.keep_children,
        "shared_child_ids": req.shared_child_ids,
        "child_count": req.child_specs.len(),
        "created_at": req.now,
    }))
}

/// Atomically applies a Lean-verified replan decomposition (keeping specified
/// direct children and their subtrees, pruning all other descendants, inserting
/// new child specs + shared edges, bumping `version` & `replan_count`, and
/// settling `replan_proposals` when `proposal_id` is supplied).
pub(crate) async fn apply_replan_decomposition(
    repo: &PgRepositories,
    actor: &PlannerActor,
    req: &ApplyReplanDecompositionRequest,
) -> Result<serde_json::Value, DomainError> {
    reject_duplicate_ids("keep_children", &req.keep_children)?;
    reject_duplicate_ids("shared_child_ids", &req.shared_child_ids)?;
    let deduped_children = dedup_children(&req.children);

    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;

    // 1. Discover target subtree + referenced nodes, lock ALL in ascending order.
    let subtree_ids: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE descendants AS (
             SELECT node_id FROM nodes WHERE node_id = $1
             UNION
             SELECT n.node_id FROM nodes n JOIN descendants d ON n.parent_node_id = d.node_id
         )
         SELECT node_id FROM descendants",
    )
    .bind(&req.target_node_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if subtree_ids.is_empty() {
        return Err(DomainError::NotFound(req.target_node_id.clone()));
    }

    let mut lock_set: BTreeSet<String> = subtree_ids.iter().cloned().collect();
    lock_set.extend(req.keep_children.iter().cloned());
    lock_set.extend(req.shared_child_ids.iter().cloned());
    for child in &deduped_children {
        lock_set.insert(child.node_id.clone());
        lock_set.extend(child.depends_on.iter().cloned());
    }
    let ordered_lock_ids: Vec<String> = lock_set.into_iter().collect();
    let locked_rows = sqlx::query(
        "SELECT node_id, task_id, parent_node_id, status, version, replan_count, difficulty, min_tier, preferred_tier
         FROM nodes
         WHERE node_id = ANY($1)
         ORDER BY node_id ASC
         FOR UPDATE",
    )
    .bind(&ordered_lock_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let grew: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE parent_node_id = ANY($1) AND NOT (node_id = ANY($1)))",
    )
    .bind(&subtree_ids)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if grew {
        return Err(DomainError::Conflict(
            "replan subtree changed concurrently; retry".into(),
        ));
    }

    let mut locked_map = BTreeMap::new();
    for row in locked_rows {
        let id: String = row.try_get("node_id").map_err(map_sqlx)?;
        locked_map.insert(
            id,
            (
                row.try_get::<String, _>("task_id").map_err(map_sqlx)?,
                row.try_get::<Option<String>, _>("parent_node_id")
                    .map_err(map_sqlx)?,
                row.try_get::<String, _>("status").map_err(map_sqlx)?,
                row.try_get::<i32, _>("version").map_err(map_sqlx)?,
                row.try_get::<i32, _>("replan_count").map_err(map_sqlx)?,
                row.try_get::<String, _>("difficulty").map_err(map_sqlx)?,
                row.try_get::<Option<String>, _>("min_tier")
                    .map_err(map_sqlx)?,
                row.try_get::<Option<String>, _>("preferred_tier")
                    .map_err(map_sqlx)?,
            ),
        );
    }

    let Some((
        task_id,
        _,
        target_status,
        target_version,
        replan_count,
        target_difficulty,
        target_min_tier,
        target_preferred_tier,
    )) = locked_map.get(&req.target_node_id).cloned()
    else {
        return Err(DomainError::NotFound(req.target_node_id.clone()));
    };

    // 2. Lock task row and verify planner ownership (nodes -> tasks lock order).
    let task_row = sqlx::query(
        "SELECT task_id, status, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    let task_status: String = task_row.try_get("status").map_err(map_sqlx)?;
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&task_row)).await?;

    // 3. If approving a proposal, lock its row and fence against stale version / VERIFIED / PRUNED.
    if let Some(pid) = req.proposal_id.as_deref() {
        let prop_row = sqlx::query(
            "SELECT task_id, target_node_id, status, target_version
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

    if task_status == "ARCHIVED" {
        return Err(DomainError::Conflict(
            "cannot replan an archived task".into(),
        ));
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
    for keep_id in &req.keep_children {
        let Some((ktask, kparent, kstatus, _, _, _, _, _)) = locked_map.get(keep_id) else {
            return Err(DomainError::NotFound(format!("keep child {keep_id}")));
        };
        if ktask != &task_id {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} belongs to a different task"
            )));
        }
        if kstatus == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} is PRUNED"
            )));
        }
        if kparent.as_deref() != Some(req.target_node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "keep_children entry {keep_id} is not a direct child of {}",
                req.target_node_id
            )));
        }
    }

    let (_, prune_ids) = compute_kept_and_pruned(
        &mut tx,
        &req.target_node_id,
        &subtree_ids,
        &req.keep_children,
    )
    .await?;

    // 5. Validate shared_child_ids (same task, unpruned, not inside target subtree).
    let subtree_set: BTreeSet<&str> = subtree_ids.iter().map(String::as_str).collect();
    let unique_shared = req.shared_child_ids.clone();
    for shared_id in &unique_shared {
        let Some((stask, _, sstatus, _, _, _, _, _)) = locked_map.get(shared_id) else {
            return Err(DomainError::NotFound(format!("shared child {shared_id}")));
        };
        if stask != &task_id {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if sstatus == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        if subtree_set.contains(shared_id.as_str()) {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} is inside target subtree; use keep_children for direct children"
            )));
        }
    }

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
    let mut seen_new = BTreeSet::new();
    for child in &deduped_children {
        if !seen_new.insert(child.node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate child_spec node_id {}",
                child.node_id
            )));
        }
        if locked_map.contains_key(&child.node_id) {
            return Err(DomainError::Conflict(format!(
                "child node_id {} already exists",
                child.node_id
            )));
        }
    }
    for child in &deduped_children {
        for dep in &child.depends_on {
            if dep == &child.node_id {
                return Err(DomainError::BadRequest(format!(
                    "child {} cannot depend on itself",
                    child.node_id
                )));
            }
            if seen_new.contains(dep.as_str()) {
                continue;
            }
            if prune_ids.iter().any(|p| p == dep) {
                return Err(DomainError::Conflict(format!(
                    "child {} cannot depend on pruned node {dep}",
                    child.node_id
                )));
            }
            let Some((dtask, _, dstatus, _, _, _, _, _)) = locked_map.get(dep) else {
                return Err(DomainError::NotFound(format!("dependency node {dep}")));
            };
            if dtask != &task_id || dstatus == "PRUNED" {
                return Err(DomainError::Conflict(format!(
                    "invalid dependency node {dep} for child {}",
                    child.node_id
                )));
            }
        }
    }
    validate_replan_graph(
        &mut tx,
        &task_id,
        &req.target_node_id,
        &prune_ids,
        &unique_shared,
        &deduped_children,
    )
    .await?;

    let unresolved_shared_count = unique_shared
        .iter()
        .filter(|id| {
            locked_map
                .get(*id)
                .is_some_and(|shared| shared.2 != "VERIFIED")
        })
        .count();
    let unresolved_retained_count = req
        .keep_children
        .iter()
        .filter(|id| {
            locked_map
                .get(*id)
                .is_some_and(|retained| retained.2 != "VERIFIED")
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

    let mut touched_nodes = Vec::with_capacity(prune_ids.len() + req.children.len() + 1);
    let mut pruned_actual = Vec::new();
    if !prune_ids.is_empty() {
        pruned_actual = sqlx::query_scalar(
            "UPDATE nodes SET status='PRUNED',claimed_by=NULL,lease_expires_at=NULL,
                              initial_activity_deadline_at=NULL,session_deadline_at=NULL,
                              max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0
             WHERE node_id = ANY($1) AND status <> 'PRUNED'
             RETURNING node_id",
        )
        .bind(&prune_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        touched_nodes.extend(pruned_actual.iter().cloned());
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
        created_children.push(new_id.clone());
        touched_nodes.push(new_id);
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
             status = 'DECOMPOSED',
             claimed_by = NULL, lease_expires_at = NULL,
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
    touched_nodes.push(req.target_node_id.clone());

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

    crate::summary_changes::touch_node_summary_changes(&mut tx, &touched_nodes)
        .await
        .map_err(DataError::into_domain)?;

    // If all task nodes are now terminal (e.g. replan kept only VERIFIED children),
    // bump merge_version so the background merge reconciler runs immediately.
    // If non-terminal leaves exist on a previously completed/merge-failed task,
    // reopen the task to ACTIVE so new OPEN leaves remain claimable.
    let non_terminal_exists: bool = sqlx::query_scalar(HAS_NON_TERMINAL_TASK_NODE)
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    if !non_terminal_exists {
        sqlx::query(
            "UPDATE tasks
             SET merged_source = NULL, merge_error = NULL, merge_version = merge_version + 1
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    } else if matches!(
        task_status.as_str(),
        "MERGE_FAILED" | "MERGED" | "PREFLIGHT_PASSED" | "GOLDBACH_PROVED"
    ) {
        sqlx::query(
            "UPDATE tasks
             SET status = 'ACTIVE', merged_source = NULL, merge_error = NULL
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    } else {
        sqlx::query("UPDATE tasks SET merged_source = NULL, merge_error = NULL WHERE task_id = $1")
            .bind(&task_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    }

    tx.commit().await.map_err(map_sqlx)?;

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
    if let Some(pid) = &req.proposal_id {
        out["proposal_id"] = json!(pid);
        out["proposal_status"] = json!("APPROVED");
        out["reviewed_by"] = json!(req.reviewer.as_deref().unwrap_or("planner"));
        out["review_note"] = json!(req.review_note);
        out["reviewed_at"] = json!(req.now);
    }
    Ok(out)
}
