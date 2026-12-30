use super::helpers::{decode_task_metadata, map_sqlx};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use std::collections::BTreeSet;

pub(super) async fn create_root_task(
    repo: &PgRepositories,
    params: &CreateTaskDbParams,
) -> Result<TaskPolicyMetadata, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let imports_json = serde_json::to_string(&params.imports)
        .map_err(|e| DomainError::Internal(format!("serialize imports: {e}")))?;
    let allowed_json = serde_json::to_string(&params.allowed_imports)
        .map_err(|e| DomainError::Internal(format!("serialize allowed_imports: {e}")))?;
    let co_json = serde_json::to_string(&params.co_planners)
        .map_err(|e| DomainError::Internal(format!("serialize co_planners: {e}")))?;
    let tags_json = serde_json::to_string(&params.tags)
        .map_err(|e| DomainError::Internal(format!("serialize tags: {e}")))?;
    let dispatch_flag = if params.dispatch_enabled {
        1_i32
    } else {
        0_i32
    };

    let row = sqlx::query(
        "INSERT INTO tasks \
         (task_id, module_name, frozen_statement, imports, backend, status, \
          allowed_imports, shared_prelude, owner_planner, co_planners, priority, tags, dispatch_enabled) \
         VALUES ($1, $2, $3, $4, $5, 'ACTIVE', $6, $7, $8, $9, $10, $11, $12) \
         RETURNING task_id, module_name, status, backend, owner_planner, \
                   co_planners, priority, tags, dispatch_enabled, pause_reason",
    )
    .bind(&params.task_id)
    .bind(&params.module_name)
    .bind(&params.frozen_statement)
    .bind(&imports_json)
    .bind(&params.backend)
    .bind(&allowed_json)
    .bind(&params.shared_prelude)
    .bind(&params.owner_planner)
    .bind(&co_json)
    .bind(params.priority)
    .bind(&tags_json)
    .bind(dispatch_flag)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status) \
         VALUES($1, $2, NULL, $3, $4, 'OPEN')",
    )
    .bind(&params.root_node_id)
    .bind(&params.task_id)
    .bind(&params.frozen_statement)
    .bind(&imports_json)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let meta = decode_task_metadata(&row)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(meta)
}

pub(super) async fn update_task_policy(
    repo: &PgRepositories,
    params: &UpdateTaskPolicyDbParams,
) -> Result<TaskPolicyMetadata, DomainError> {
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let existing = sqlx::query(
        "SELECT task_id, module_name, status, backend, owner_planner, \
                co_planners, priority, tags, dispatch_enabled, pause_reason \
         FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(&params.task_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    let Some(existing) = existing else {
        return Err(DomainError::NotFound(params.task_id.clone()));
    };
    let mut current = decode_task_metadata(&existing)?;

    let change_members = params.owner_planner.is_some() || params.co_planners.is_some();
    check_can_manage_task(
        &params.actor,
        current.owner_planner.as_deref(),
        &current.co_planners,
        change_members,
    )?;

    if let Some(expected_tags) = &params.expected_tags {
        if &current.tags != expected_tags {
            return Err(DomainError::Conflict(
                "task tags changed during policy update".into(),
            ));
        }
    }
    if let Some(expected_co_planners) = &params.expected_co_planners {
        let current_members = current.co_planners.iter().collect::<BTreeSet<_>>();
        let expected_members = expected_co_planners.iter().collect::<BTreeSet<_>>();
        if current_members != expected_members {
            return Err(DomainError::Conflict(
                "task co_planners changed during policy update".into(),
            ));
        }
    }

    if let Some(priority) = params.priority {
        current.priority = priority;
    }
    if let Some(new_tags) = params.tags.as_deref() {
        current.tags = compute_updated_task_tags(&current.tags, Some(new_tags))?;
    }
    if let Some(co) = &params.co_planners {
        current.co_planners = co.clone();
    }
    if let Some(dispatch) = params.dispatch_enabled {
        current.dispatch_enabled = dispatch;
    }
    if let Some(owner) = &params.owner_planner {
        current.owner_planner = owner.clone();
    }

    let co_json = serde_json::to_string(&current.co_planners)
        .map_err(|e| DomainError::Internal(format!("serialize co_planners: {e}")))?;
    let tags_json = serde_json::to_string(&current.tags)
        .map_err(|e| DomainError::Internal(format!("serialize tags: {e}")))?;
    let dispatch_flag = if current.dispatch_enabled {
        1_i32
    } else {
        0_i32
    };

    let updated = sqlx::query(
        "UPDATE tasks \
         SET priority = $1, tags = $2, co_planners = $3, dispatch_enabled = $4, owner_planner = $5, \
             pause_reason = CASE WHEN $4 = 1 THEN NULL ELSE pause_reason END \
         WHERE task_id = $6 \
         RETURNING task_id, module_name, status, backend, owner_planner, \
                   co_planners, priority, tags, dispatch_enabled, pause_reason",
    )
    .bind(current.priority)
    .bind(&tags_json)
    .bind(&co_json)
    .bind(dispatch_flag)
    .bind(&current.owner_planner)
    .bind(&params.task_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx)?;

    let meta = decode_task_metadata(&updated)?;
    tx.commit().await.map_err(map_sqlx)?;
    Ok(meta)
}
