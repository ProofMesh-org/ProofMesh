//! Replan DAG validation, read-only pre-Lean structural preflight, and stale
//! proposal superseding under global lock order (`nodes -> tasks -> replan_proposals`).
use super::super::helpers::{authorize_locked_targets, decode_str_list, map_sqlx};
use crate::{DataError, PgRepositories};
use pm_domain::assembly::{validate_assembly_graph, AssemblyNode};
use pm_domain::{ChildNodeSpec, DomainError, PlannerActor, ReplanPreflightRequest};
use sqlx::{PgConnection, Row};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn reject_duplicate_ids(field: &str, items: &[String]) -> Result<(), DomainError> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate entry {item:?} in {field}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn dedup_children(children: &[ChildNodeSpec]) -> Vec<ChildNodeSpec> {
    children
        .iter()
        .cloned()
        .map(|mut child| {
            let mut seen = BTreeSet::new();
            child.depends_on.retain(|dep| seen.insert(dep.clone()));
            child
        })
        .collect()
}

pub(crate) async fn compute_kept_and_pruned(
    db: &mut PgConnection,
    target_node_id: &str,
    subtree_ids: &[String],
    keep_children: &[String],
) -> Result<(BTreeSet<String>, Vec<String>), DomainError> {
    let kept_subtree_ids: BTreeSet<String> = if keep_children.is_empty() {
        BTreeSet::new()
    } else {
        sqlx::query_scalar::<_, String>(
            "WITH RECURSIVE kept AS (
                 SELECT node_id FROM nodes WHERE node_id = ANY($1)
                 UNION
                 SELECT n.node_id FROM nodes n JOIN kept k ON n.parent_node_id = k.node_id
             )
             SELECT node_id FROM kept",
        )
        .bind(keep_children)
        .fetch_all(&mut *db)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .collect()
    };
    let prune_ids: Vec<String> = subtree_ids
        .iter()
        .filter(|id| id.as_str() != target_node_id && !kept_subtree_ids.contains(*id))
        .cloned()
        .collect();
    Ok((kept_subtree_ids, prune_ids))
}

/// Validates the full post-replan live task DAG with `validate_assembly_graph`:
/// sets the target to OPEN (reset) or DECOMPOSED (replacement), excludes
/// `prune_ids`, replaces `target_node_id`'s outgoing `node_edges` with
/// `unique_shared`, appends new `children`, and rejects cycles (via `parent_node_id`,
/// `shared_child_ids`, or `depends_on`), duplicate `depends_on`, and dangling
/// `depends_on` from kept/external live nodes into `prune_ids`.
pub(crate) async fn validate_replan_graph(
    db: &mut PgConnection,
    task_id: &str,
    target_node_id: &str,
    target_status: &str,
    prune_ids: &[String],
    unique_shared: &[String],
    children: &[ChildNodeSpec],
) -> Result<(), DomainError> {
    let prune_set: BTreeSet<&str> = prune_ids.iter().map(String::as_str).collect();
    let rows = sqlx::query(
        "SELECT n.node_id, n.parent_node_id, n.status, n.depends_on,
            ARRAY(SELECT e.child_id FROM node_edges e
                  JOIN nodes c ON c.node_id = e.child_id AND c.task_id = e.task_id
                  WHERE e.task_id = n.task_id AND e.parent_id = n.node_id AND c.status <> 'PRUNED')
                  AS shared_children
         FROM nodes n
         WHERE n.task_id = $1 AND n.status <> 'PRUNED'",
    )
    .bind(task_id)
    .fetch_all(&mut *db)
    .await
    .map_err(map_sqlx)?;

    let mut owned_edges = Vec::with_capacity(rows.len());
    for row in &rows {
        let deps = decode_str_list(row.try_get("depends_on").map_err(map_sqlx)?)?;
        let shared = row
            .try_get::<Vec<String>, _>("shared_children")
            .map_err(map_sqlx)?;
        owned_edges.push((deps, shared));
    }

    let mut graph = Vec::with_capacity(rows.len() + children.len());
    for (row, (depends_on, existing_shared)) in rows.iter().zip(&owned_edges) {
        let node_id: &str = row.try_get("node_id").map_err(map_sqlx)?;
        if prune_set.contains(node_id) {
            continue;
        }
        let shared_children: Vec<&str> = if node_id == target_node_id {
            unique_shared.iter().map(String::as_str).collect()
        } else {
            existing_shared
                .iter()
                .map(String::as_str)
                .filter(|cid| !prune_set.contains(*cid))
                .collect()
        };
        let status: &str = if node_id == target_node_id {
            target_status
        } else {
            row.try_get("status").map_err(map_sqlx)?
        };
        graph.push(AssemblyNode {
            node_id,
            parent_node_id: row.try_get("parent_node_id").map_err(map_sqlx)?,
            status,
            depends_on,
            shared_children,
            has_assembly_body: false,
        });
    }
    for child in children {
        graph.push(AssemblyNode {
            node_id: &child.node_id,
            parent_node_id: Some(target_node_id),
            status: "OPEN",
            depends_on: &child.depends_on,
            shared_children: Vec::new(),
            has_assembly_body: false,
        });
    }
    validate_assembly_graph(&graph).map_err(DomainError::Conflict)
}

pub(crate) fn domain_to_data(err: DomainError) -> DataError {
    match err {
        DomainError::BadRequest(m) => DataError::InvalidInput(m),
        DomainError::Forbidden(m) => DataError::Forbidden(m),
        DomainError::NotFound(m) => DataError::NotFound(m),
        DomainError::Conflict(m) => DataError::Conflict(m),
        DomainError::ServiceUnavailable(m) => DataError::Unavailable(m),
        other => DataError::Query(other.to_string()),
    }
}

/// Used on a read-only snapshot before Lean assembly and again under the
/// task lock before inserting a verification job.
pub(crate) async fn preflight_replan_structure(
    tx: &mut PgConnection,
    req: &ReplanPreflightRequest,
) -> Result<Vec<String>, DataError> {
    reject_duplicate_ids("keep_children", &req.keep_children).map_err(domain_to_data)?;
    reject_duplicate_ids("shared_child_ids", &req.shared_child_ids).map_err(domain_to_data)?;
    let children = dedup_children(&req.children);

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
    .await?;
    if subtree_ids.is_empty() {
        return Err(DataError::NotFound(req.target_node_id.clone()));
    }

    let mut check_ids: BTreeSet<String> = subtree_ids.iter().cloned().collect();
    check_ids.extend(req.keep_children.iter().cloned());
    check_ids.extend(req.shared_child_ids.iter().cloned());
    for child in &children {
        check_ids.insert(child.node_id.clone());
        check_ids.extend(child.depends_on.iter().cloned());
    }
    let ordered: Vec<String> = check_ids.into_iter().collect();
    let rows = sqlx::query(
        "SELECT node_id, task_id, parent_node_id, status, replan_count, version
         FROM nodes
         WHERE node_id = ANY($1)",
    )
    .bind(&ordered)
    .fetch_all(&mut *tx)
    .await?;
    let mut by_id = BTreeMap::new();
    for row in rows {
        let id: String = row.try_get("node_id")?;
        if req.operation == "replan_node" && id == req.target_node_id {
            let version: i32 = row.try_get("version")?;
            if req
                .expected_version
                .is_some_and(|expected| expected != version)
            {
                return Err(DataError::Conflict(
                    "node version differs from expected_version".into(),
                ));
            }
        }
        by_id.insert(
            id,
            (
                row.try_get::<String, _>("task_id")?,
                row.try_get::<Option<String>, _>("parent_node_id")?,
                row.try_get::<String, _>("status")?,
                row.try_get::<i32, _>("replan_count")?,
            ),
        );
    }
    let Some((task_id, _, target_status, replan_count)) = by_id.get(&req.target_node_id).cloned()
    else {
        return Err(DataError::NotFound(req.target_node_id.clone()));
    };
    if req.operation == "propose_replan" && matches!(target_status.as_str(), "PRUNED" | "VERIFIED")
    {
        return Err(DataError::Conflict(format!(
            "cannot propose replan for {target_status} node"
        )));
    }
    if target_status == "PRUNED" {
        return Err(DataError::Conflict("cannot replan a pruned node".into()));
    }
    if replan_count >= 5 {
        return Err(DataError::Conflict("node replan limit reached".into()));
    }
    // The initial read-only preflight cannot use FOR SHARE. Reservation
    // and graph mutation take their own task locks after the node locks.
    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
        .bind(&task_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::NotFound(task_id.clone()))?;
    if task_status == "ARCHIVED" {
        return Err(DataError::Conflict("cannot replan an archived task".into()));
    }

    for keep_id in &req.keep_children {
        let Some((ktask, kparent, kstatus, _)) = by_id.get(keep_id) else {
            return Err(DataError::NotFound(format!("keep child {keep_id}")));
        };
        if ktask != &task_id {
            return Err(DataError::Conflict(format!(
                "keep child {keep_id} belongs to a different task"
            )));
        }
        if kstatus == "PRUNED" {
            return Err(DataError::Conflict(format!(
                "keep child {keep_id} is PRUNED"
            )));
        }
        if kparent.as_deref() != Some(req.target_node_id.as_str()) {
            return Err(DataError::InvalidInput(format!(
                "keep_children entry {keep_id} is not a direct child of {}",
                req.target_node_id
            )));
        }
    }

    let subtree_set: BTreeSet<&str> = subtree_ids.iter().map(String::as_str).collect();
    for shared_id in &req.shared_child_ids {
        let Some((stask, _, sstatus, _)) = by_id.get(shared_id) else {
            return Err(DataError::NotFound(format!("shared child {shared_id}")));
        };
        if stask != &task_id {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if sstatus == "PRUNED" {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        if subtree_set.contains(shared_id.as_str()) {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} is inside target subtree; use keep_children for direct children"
            )));
        }
    }

    let mut seen_new = BTreeSet::new();
    for child in &children {
        if !seen_new.insert(child.node_id.as_str()) {
            return Err(DataError::InvalidInput(format!(
                "duplicate child_spec node_id {}",
                child.node_id
            )));
        }
        if by_id.contains_key(&child.node_id) {
            return Err(DataError::Conflict(format!(
                "child node_id {} already exists",
                child.node_id
            )));
        }
    }

    let (_, prune_ids) = compute_kept_and_pruned(
        &mut *tx,
        &req.target_node_id,
        &subtree_ids,
        &req.keep_children,
    )
    .await
    .map_err(domain_to_data)?;

    if !prune_ids.is_empty() {
        let mut cleanup_scope = Vec::with_capacity(prune_ids.len() + 1);
        cleanup_scope.push(req.target_node_id.clone());
        cleanup_scope.extend(prune_ids.iter().cloned());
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
        .await?;
        if externally_shared {
            return Err(DataError::Conflict(
                "cannot prune a descendant shared by an active parent outside the replanned region"
                    .into(),
            ));
        }
    }

    validate_replan_graph(
        &mut *tx,
        &task_id,
        &req.target_node_id,
        "DECOMPOSED",
        &prune_ids,
        &req.shared_child_ids,
        &children,
    )
    .await
    .map_err(domain_to_data)?;

    crate::repo::fragment_usage::check_replan_budget(
        tx,
        &task_id,
        &req.target_node_id,
        &prune_ids,
        Some((&req.glue_proof, &req.glue_helpers, &children)),
    )
    .await?;
    Ok(prune_ids)
}

/// Marks a `PENDING` proposal `SUPERSEDED` if its target node is `PRUNED` /
/// `VERIFIED` or has moved past `target_version`, preserving the global
/// `nodes -> tasks -> replan_proposals` lock order.
pub(crate) async fn supersede_stale_replan_proposal(
    repo: &PgRepositories,
    actor: &PlannerActor,
    proposal_id: &str,
) -> Result<bool, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let target_node_id: Option<String> =
        sqlx::query_scalar("SELECT target_node_id FROM replan_proposals WHERE proposal_id = $1")
            .bind(proposal_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    let Some(target_node_id) = target_node_id else {
        return Err(DomainError::NotFound(proposal_id.to_string()));
    };
    let node_row =
        sqlx::query("SELECT task_id, status, version FROM nodes WHERE node_id = $1 FOR UPDATE")
            .bind(&target_node_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?
            .ok_or_else(|| DomainError::NotFound(target_node_id.clone()))?;
    let task_id: String = node_row.try_get("task_id").map_err(map_sqlx)?;
    let target_status: String = node_row.try_get("status").map_err(map_sqlx)?;
    let target_version: i32 = node_row.try_get("version").map_err(map_sqlx)?;

    let task_row = sqlx::query(
        "SELECT task_id, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(&task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&task_row)).await?;

    let prop_row = sqlx::query(
        "SELECT status, target_version FROM replan_proposals WHERE proposal_id = $1 FOR UPDATE",
    )
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?
    .ok_or_else(|| DomainError::NotFound(proposal_id.to_string()))?;
    let p_status: String = prop_row.try_get("status").map_err(map_sqlx)?;
    let p_version: i32 = prop_row.try_get("target_version").map_err(map_sqlx)?;
    if p_status != "PENDING" {
        return Err(DomainError::Conflict(format!(
            "replan proposal {proposal_id} is already {p_status}"
        )));
    }
    let stale =
        matches!(target_status.as_str(), "PRUNED" | "VERIFIED") || p_version != target_version;
    if stale {
        sqlx::query(
            "UPDATE replan_proposals SET status = 'SUPERSEDED'
             WHERE proposal_id = $1 AND status = 'PENDING'",
        )
        .bind(proposal_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    Ok(stale)
}
