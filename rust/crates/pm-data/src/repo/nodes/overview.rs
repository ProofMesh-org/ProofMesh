//! Read-only task scope and overview queries (`pm-data::repo::nodes::overview`).

mod bundle;
mod failures;
mod lemmas;

pub(super) use bundle::get_task_overview_bundle;
pub(super) use failures::list_failure_history;
pub(super) use lemmas::search_verified_lemmas;

use super::decode_json_vec;
use crate::{DataError, PgRepositories};
use pm_domain::TaskScopeRecord;
use sqlx::Row;

/// One aggregate for the visible task, never one query per open node. Use
/// octet_length on stored columns so no proof bodies cross the DB boundary.
pub(super) async fn lean_fragment_usage(
    repo: &PgRepositories,
    task_id: &str,
) -> Result<Option<(usize, String)>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let total = crate::repo::fragment_usage::fragment_usage(&mut tx, task_id, None, &[]).await?;
    tx.commit().await?;
    Ok(total.map(|usage| (usage.current as usize, usage.merge_mode)))
}

pub(super) async fn get_task_scope(
    repo: &PgRepositories,
    task_id: &str,
) -> Result<Option<TaskScopeRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT task_id, module_name, status, backend, priority, tags, dispatch_enabled,
                allowed_imports, trusted_module_versions, overlay_pins
         FROM tasks WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let tags_raw: String = row.try_get("tags")?;
    let allowed_raw: String = row.try_get("allowed_imports")?;
    Ok(Some(TaskScopeRecord {
        task_id: row.try_get("task_id")?,
        module_name: row.try_get("module_name")?,
        status: row.try_get("status")?,
        backend: row.try_get("backend")?,
        priority: row.try_get("priority")?,
        tags: decode_json_vec(&tags_raw)?,
        dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
        allowed_imports: decode_json_vec(&allowed_raw)?,
        trusted_module_versions: row.try_get("trusted_module_versions")?,
        overlay_pins: row.try_get("overlay_pins")?,
    }))
}
