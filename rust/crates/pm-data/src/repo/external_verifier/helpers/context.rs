use super::decode_str_vec;
use crate::DataError;
use pm_domain::{
    DecompositionVerificationContext, LeafDependencyStatement, LeafVerificationContext,
};
use sqlx::Row;
use std::collections::{BTreeSet, HashMap};

pub(in crate::repo::external_verifier) async fn load_leaf_context_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node_id: &str,
) -> Result<Option<LeafVerificationContext>, DataError> {
    let row = sqlx::query(
        "SELECT n.node_id, n.task_id, n.version, n.lease_epoch, n.status,
                n.claimed_by, n.lease_expires_at, n.model_id,
                n.max_verify_attempts, n.verify_attempts_used, n.session_deadline_at,
                n.statement, n.imports AS node_imports, n.depends_on,
                t.imports AS task_imports, t.allowed_imports,
                t.shared_prelude, t.module_name, t.backend
         FROM nodes n
         JOIN tasks t ON t.task_id = n.task_id
         WHERE n.node_id = $1",
    )
    .bind(node_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let task_id: String = row.try_get("task_id")?;
    let dep_ids = decode_str_vec(&row.try_get::<String, _>("depends_on")?)?;
    let mut deps = Vec::with_capacity(dep_ids.len());
    if !dep_ids.is_empty() {
        let dep_rows = sqlx::query(
            "SELECT node_id, statement, imports
             FROM nodes
             WHERE task_id = $1 AND node_id = ANY($2)",
        )
        .bind(&task_id)
        .bind(&dep_ids)
        .fetch_all(&mut **tx)
        .await?;
        let mut by_id = HashMap::with_capacity(dep_rows.len());
        for dep_row in dep_rows {
            let id: String = dep_row.try_get("node_id")?;
            let statement: String = dep_row.try_get("statement")?;
            let imports = decode_str_vec(&dep_row.try_get::<String, _>("imports")?)?;
            by_id.insert(
                id.clone(),
                LeafDependencyStatement {
                    node_id: id,
                    statement,
                    imports,
                },
            );
        }
        for dep_id in dep_ids {
            if let Some(dep) = by_id.remove(&dep_id) {
                deps.push(dep);
            }
        }
    }
    Ok(Some(LeafVerificationContext {
        node_id: row.try_get("node_id")?,
        task_id,
        node_version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        model_id: row.try_get("model_id")?,
        max_verify_attempts: row.try_get("max_verify_attempts")?,
        verify_attempts_used: row.try_get("verify_attempts_used")?,
        session_deadline_at: row.try_get("session_deadline_at")?,
        statement: row.try_get("statement")?,
        node_imports: decode_str_vec(&row.try_get::<String, _>("node_imports")?)?,
        task_imports: decode_str_vec(&row.try_get::<String, _>("task_imports")?)?,
        allowed_imports: decode_str_vec(&row.try_get::<String, _>("allowed_imports")?)?,
        shared_prelude: row.try_get("shared_prelude")?,
        module_name: row.try_get("module_name")?,
        backend: row.try_get("backend")?,
        deps,
    }))
}

pub(in crate::repo) async fn load_decomposition_context_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node_id: &str,
    shared_child_ids: &[String],
) -> Result<Option<DecompositionVerificationContext>, DataError> {
    let Some(leaf) = load_leaf_context_in_tx(tx, node_id).await? else {
        return Ok(None);
    };
    let mut unique_shared = Vec::with_capacity(shared_child_ids.len());
    let mut seen = BTreeSet::new();
    for shared_id in shared_child_ids {
        if !seen.insert(shared_id.as_str()) {
            continue;
        }
        if shared_id == node_id {
            return Err(DataError::Conflict(
                "cannot reference parent node as its own shared child".into(),
            ));
        }
        unique_shared.push(shared_id.clone());
    }
    let mut shared_children = Vec::with_capacity(unique_shared.len());
    if !unique_shared.is_empty() {
        let rows = sqlx::query(
            "SELECT node_id, task_id, status, statement, imports
             FROM nodes
             WHERE node_id = ANY($1)",
        )
        .bind(&unique_shared)
        .fetch_all(&mut **tx)
        .await?;
        let mut by_id = HashMap::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get("node_id")?;
            let task_id: String = row.try_get("task_id")?;
            let status: String = row.try_get("status")?;
            let statement: String = row.try_get("statement")?;
            let imports = decode_str_vec(&row.try_get::<String, _>("imports")?)?;
            by_id.insert(id, (task_id, status, statement, imports));
        }
        for shared_id in unique_shared {
            let Some((task_id, status, statement, imports)) = by_id.remove(&shared_id) else {
                return Err(DataError::NotFound(format!("shared child {shared_id}")));
            };
            if task_id != leaf.task_id {
                return Err(DataError::Conflict(format!(
                    "shared child {shared_id} belongs to a different task"
                )));
            }
            if status == "PRUNED" {
                return Err(DataError::Conflict(format!(
                    "shared child {shared_id} is PRUNED"
                )));
            }
            shared_children.push(LeafDependencyStatement {
                node_id: shared_id,
                statement,
                imports,
            });
        }
    }
    Ok(Some(DecompositionVerificationContext {
        leaf,
        shared_children,
    }))
}
