//! Shared subtree discovery, ascending row locking, and child/dependency
//! validation helpers for replan proposals and transactional replan applies.
//!
//! Global lock ordering: `child ID keys (asc)` -> `nodes (node_id ASC)` -> `tasks` -> `replan_proposals`.

use super::super::helpers::{decode_str_list, map_sqlx};
use pm_domain::{ChildNodeSpec, DomainError};
use sqlx::{PgConnection, Row};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub(super) enum ReplanLockMode {
    Share,
    Update,
}

#[derive(Clone)]
pub(super) struct LockedReplanNode {
    pub(super) task_id: String,
    pub(super) parent_node_id: Option<String>,
    pub(super) status: String,
    pub(super) version: i32,
    pub(super) replan_count: i32,
    pub(super) difficulty: String,
    pub(super) min_tier: Option<String>,
    pub(super) preferred_tier: Option<String>,
}

pub(super) struct LockedReplanSubtree {
    pub(super) subtree_ids: Vec<String>,
    pub(super) nodes: BTreeMap<String, LockedReplanNode>,
    pub(super) target: LockedReplanNode,
}

const DISCOVER_SUBTREE_IDS: &str = "
WITH RECURSIVE descendants AS (
    SELECT node_id FROM nodes WHERE node_id = $1
    UNION
    SELECT n.node_id FROM nodes n JOIN descendants d ON n.parent_node_id = d.node_id
)
SELECT node_id FROM descendants";

const LOCK_REPLAN_NODES_SHARE: &str = "
SELECT node_id, task_id, parent_node_id, status, version, replan_count,
       difficulty, min_tier, preferred_tier
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR SHARE";

const LOCK_REPLAN_NODES_UPDATE: &str = "
SELECT node_id, task_id, parent_node_id, status, version, replan_count,
       difficulty, min_tier, preferred_tier
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";

/// Discovers the target subtree and acquires ascending `node_id` locks on all
/// subtree, kept, shared, new, and dependency nodes.
pub(super) async fn discover_and_lock_replan_nodes(
    db: &mut PgConnection,
    target_node_id: &str,
    keep_children: &[String],
    shared_child_ids: &[String],
    children: &[ChildNodeSpec],
    lock_mode: ReplanLockMode,
) -> Result<LockedReplanSubtree, DomainError> {
    // Only applying a replan creates nodes. Take the same locks as refinement
    // before acquiring any row locks, leaving proposal reads unaffected.
    if matches!(lock_mode, ReplanLockMode::Update) {
        crate::repo::nodes::lock_new_child_ids(db, children)
            .await
            .map_err(crate::DataError::into_domain)?;
    }
    let subtree_ids: Vec<String> = sqlx::query_scalar(DISCOVER_SUBTREE_IDS)
        .bind(target_node_id)
        .fetch_all(&mut *db)
        .await
        .map_err(map_sqlx)?;
    if subtree_ids.is_empty() {
        return Err(DomainError::NotFound(target_node_id.to_string()));
    }

    let mut lock_ids: BTreeSet<String> = subtree_ids.iter().cloned().collect();
    // The target's existing prerequisite statements enter the verified glue
    // even if the new children do not explicitly depend on them.
    let deps: String = sqlx::query_scalar("SELECT depends_on FROM nodes WHERE node_id = $1")
        .bind(target_node_id)
        .fetch_optional(&mut *db)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(target_node_id.to_string()))?;
    lock_ids.extend(decode_str_list(&deps)?);
    lock_ids.extend(keep_children.iter().cloned());
    lock_ids.extend(shared_child_ids.iter().cloned());
    for child in children {
        lock_ids.insert(child.node_id.clone());
        lock_ids.extend(child.depends_on.iter().cloned());
    }
    let ordered: Vec<String> = lock_ids.into_iter().collect();
    let lock_sql = match lock_mode {
        ReplanLockMode::Share => LOCK_REPLAN_NODES_SHARE,
        ReplanLockMode::Update => LOCK_REPLAN_NODES_UPDATE,
    };
    let rows = sqlx::query(lock_sql)
        .bind(&ordered)
        .fetch_all(&mut *db)
        .await
        .map_err(map_sqlx)?;

    if matches!(lock_mode, ReplanLockMode::Update) {
        let grew: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM nodes WHERE parent_node_id = ANY($1) AND NOT (node_id = ANY($1)))",
        )
        .bind(&subtree_ids)
        .fetch_one(&mut *db)
        .await
        .map_err(map_sqlx)?;
        if grew {
            return Err(DomainError::Conflict(
                "replan subtree changed concurrently; retry".into(),
            ));
        }
    }

    let mut nodes = BTreeMap::new();
    for row in rows {
        let id: String = row.try_get("node_id").map_err(map_sqlx)?;
        nodes.insert(
            id,
            LockedReplanNode {
                task_id: row.try_get("task_id").map_err(map_sqlx)?,
                parent_node_id: row.try_get("parent_node_id").map_err(map_sqlx)?,
                status: row.try_get("status").map_err(map_sqlx)?,
                version: row.try_get("version").map_err(map_sqlx)?,
                replan_count: row.try_get("replan_count").map_err(map_sqlx)?,
                difficulty: row.try_get("difficulty").map_err(map_sqlx)?,
                min_tier: row.try_get("min_tier").map_err(map_sqlx)?,
                preferred_tier: row.try_get("preferred_tier").map_err(map_sqlx)?,
            },
        );
    }

    let Some(target) = nodes.get(target_node_id).cloned() else {
        return Err(DomainError::NotFound(target_node_id.to_string()));
    };
    Ok(LockedReplanSubtree {
        subtree_ids,
        nodes,
        target,
    })
}

/// Re-read the verification inputs under the graph and task locks. This
/// closes the gap between an inline poll (or a replay) and the graph write.
pub(super) async fn check_verified_context(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    locked: &LockedReplanSubtree,
    target_node_id: &str,
    kept: &[String],
    shared: &[String],
    prune_ids: &[String],
    expected: &str,
) -> Result<Option<String>, DomainError> {
    let children: Vec<_> = kept.iter().chain(shared).cloned().collect();
    let ctx = crate::repo::external_verifier::load_decomposition_context_in_tx(
        tx,
        target_node_id,
        &children,
    )
    .await
    .map_err(crate::DataError::into_domain)?
    .ok_or_else(|| DomainError::NotFound(target_node_id.to_string()))?;
    let affected = super::verified::affected_work(tx, target_node_id, prune_ids).await?;
    if ctx
        .leaf
        .deps
        .iter()
        .any(|dep| !locked.nodes.contains_key(&dep.node_id))
        || pm_domain::DecompositionVerificationContext::replan_write_digest(
            ctx.replan_context_digest()?,
            affected.as_deref(),
        ) != expected
    {
        return Err(DomainError::Conflict(
            "replan verification context changed; inspect affected verified proofs and revise the plan".into(),
        ));
    }
    Ok(affected)
}

pub(super) fn validate_keep_children(
    nodes: &BTreeMap<String, LockedReplanNode>,
    task_id: &str,
    target_node_id: &str,
    keep_children: &[String],
) -> Result<(), DomainError> {
    for keep_id in keep_children {
        let Some(node) = nodes.get(keep_id) else {
            return Err(DomainError::NotFound(format!("keep child {keep_id}")));
        };
        if node.task_id != task_id {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} belongs to a different task"
            )));
        }
        if node.status == "PRUNED" {
            return Err(DomainError::Conflict(format!(
                "keep child {keep_id} is PRUNED"
            )));
        }
        if node.parent_node_id.as_deref() != Some(target_node_id) {
            return Err(DomainError::BadRequest(format!(
                "keep_children entry {keep_id} is not a direct child of {target_node_id}"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_shared_children(
    nodes: &BTreeMap<String, LockedReplanNode>,
    task_id: &str,
    subtree_ids: &[String],
    shared_child_ids: &[String],
) -> Result<(), DomainError> {
    let subtree_set: BTreeSet<&str> = subtree_ids.iter().map(String::as_str).collect();
    for shared_id in shared_child_ids {
        let Some(node) = nodes.get(shared_id) else {
            return Err(DomainError::NotFound(format!("shared child {shared_id}")));
        };
        if node.task_id != task_id {
            return Err(DomainError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if node.status == "PRUNED" {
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
    Ok(())
}

pub(super) fn validate_new_child_ids<'a>(
    nodes: &BTreeMap<String, LockedReplanNode>,
    children: &'a [ChildNodeSpec],
) -> Result<BTreeSet<&'a str>, DomainError> {
    let mut new_ids = BTreeSet::new();
    for child in children {
        if !new_ids.insert(child.node_id.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate child_spec node_id {}",
                child.node_id
            )));
        }
        if nodes.contains_key(&child.node_id) {
            return Err(DomainError::Conflict(format!(
                "child node_id {} already exists",
                child.node_id
            )));
        }
    }
    Ok(new_ids)
}

pub(super) fn validate_child_dependencies(
    nodes: &BTreeMap<String, LockedReplanNode>,
    task_id: &str,
    prune_ids: &[String],
    new_ids: &BTreeSet<&str>,
    children: &[ChildNodeSpec],
) -> Result<(), DomainError> {
    for child in children {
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
            let Some(dep_node) = nodes.get(dep) else {
                return Err(DomainError::NotFound(format!("dependency node {dep}")));
            };
            if dep_node.task_id != task_id || dep_node.status == "PRUNED" {
                return Err(DomainError::Conflict(format!(
                    "invalid dependency node {dep} for child {}",
                    child.node_id
                )));
            }
        }
    }
    Ok(())
}
