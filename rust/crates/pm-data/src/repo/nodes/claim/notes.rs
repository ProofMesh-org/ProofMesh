//! Task notes, member presence heartbeats, and ascending-order node locking
//! (`pm-data::repo::nodes::claim::notes`).

use crate::{DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;
use std::collections::BTreeSet;

/// Per-task `task_notes` cap (docs/ARCHITECTURE.md: 500 notes per task).
const MAX_TASK_NOTES: i64 = 500;

pub(crate) async fn post_note(
    repo: &PgRepositories,
    req: &PostNoteRequest,
) -> Result<TaskNoteRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Serialize note writers per task so the 500-row cap check and the insert
    // cannot race across concurrent post_note calls (#804, SEAM-02).
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
         hashtext('pm_task_notes'), hashtext(current_schema() || ':' || $1))",
    )
    .bind(&req.task_id)
    .execute(&mut *tx)
    .await?;
    let task_row =
        sqlx::query("SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR SHARE")
            .bind(&req.task_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(task_row) = task_row else {
        return Err(DataError::NotFound(format!("task {}", req.task_id)));
    };
    if req.kind == "planner_broadcast" {
        let owner_planner: Option<String> = task_row.try_get("owner_planner")?;
        let co_raw: String = task_row.try_get("co_planners")?;
        let co_planners: Vec<String> = serde_json::from_str(&co_raw)
            .map_err(|e| DataError::Decode(format!("invalid co_planners JSON: {e}")))?;
        let actor = PlannerActor {
            role: req.author_role.clone(),
            member_id: req.actor_member_id.clone(),
        };
        check_can_manage_task(&actor, owner_planner.as_deref(), &co_planners, false).map_err(
            |err| match err {
                DomainError::Forbidden(msg) => DataError::Forbidden(msg),
                other => DataError::Decode(other.to_string()),
            },
        )?;
    }
    if let Some(node_id) = req.node_id.as_deref() {
        let node_belongs: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM nodes WHERE node_id = $1 AND task_id = $2")
                .bind(node_id)
                .bind(&req.task_id)
                .fetch_optional(&mut *tx)
                .await?;
        if node_belongs.is_none() {
            return Err(DataError::NotFound(format!(
                "node {node_id} does not belong to task {}",
                req.task_id
            )));
        }
    }
    let note_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_notes WHERE task_id = $1")
        .bind(&req.task_id)
        .fetch_one(&mut *tx)
        .await?;
    if note_count >= MAX_TASK_NOTES {
        return Err(DataError::Conflict(format!(
            "task note limit reached ({MAX_TASK_NOTES})"
        )));
    }
    let note_id: i64 = sqlx::query_scalar(INSERT_TASK_NOTE)
        .bind(&req.task_id)
        .bind(&req.node_id)
        .bind(&req.author_member)
        .bind(&req.author_role)
        .bind(&req.kind)
        .bind(&req.authority)
        .bind(&req.content)
        .bind(req.now)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(TaskNoteRecord {
        note_id,
        task_id: req.task_id.clone(),
        node_id: req.node_id.clone(),
        author_member: req.author_member.clone(),
        author_role: req.author_role.clone(),
        kind: req.kind.clone(),
        authority: req.authority.clone(),
        content: req.content.clone(),
        created_at: req.now,
    })
}

pub(crate) async fn list_notes(
    repo: &PgRepositories,
    query: &ListNotesQuery,
) -> Result<Vec<TaskNoteRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(SELECT_TASK_NOTES)
        .bind(&query.task_id)
        .bind(&query.node_id)
        .bind(&query.kind)
        .bind(query.after_note_id)
        .bind(query.limit.clamp(1, 200))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            Ok(TaskNoteRecord {
                note_id: r.try_get("note_id")?,
                task_id: r.try_get("task_id")?,
                node_id: r.try_get("node_id")?,
                author_member: r.try_get("author_member")?,
                author_role: r.try_get("author_role")?,
                kind: r.try_get("kind")?,
                authority: r.try_get("authority")?,
                content: r.try_get("content")?,
                created_at: r.try_get("created_at")?,
            })
        })
        .collect()
}

pub(crate) async fn report_presence(
    repo: &PgRepositories,
    req: &ReportPresenceRequest,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let roles_json = serde_json::to_string(&req.roles)
        .map_err(|e| DataError::Decode(format!("encode roles: {e}")))?;
    sqlx::query(UPSERT_MEMBER_PRESENCE)
        .bind(&req.member_key)
        .bind(&req.role)
        .bind(&roles_json)
        .bind(&req.harness)
        .bind(&req.model_id)
        .bind(req.now)
        .bind(&req.last_action)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn lock_nodes_ascending(
    repo: &PgRepositories,
    node_ids: &[String],
) -> Result<Vec<LockedNodeSnapshot>, DataError> {
    let ordered: Vec<String> = node_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ordered.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = repo.pool.begin_read_write().await?;
    let rows = sqlx::query(LOCK_NODES_ASCENDING)
        .bind(ordered.as_slice())
        .fetch_all(&mut *tx)
        .await?;
    let snapshots: Vec<LockedNodeSnapshot> = rows
        .iter()
        .map(|r| {
            Ok(LockedNodeSnapshot {
                node_id: r.try_get("node_id")?,
                task_id: r.try_get("task_id")?,
                status: r.try_get("status")?,
                version: r.try_get("version")?,
                lease_epoch: r.try_get("lease_epoch")?,
                claimed_by: r.try_get("claimed_by")?,
            })
        })
        .collect::<Result<_, DataError>>()?;
    tx.commit().await?;
    Ok(snapshots)
}

const INSERT_TASK_NOTE: &str = "
INSERT INTO task_notes(
    task_id, node_id, author_member, author_role, kind, authority, content, created_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
RETURNING note_id";

const SELECT_TASK_NOTES: &str = "
SELECT note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at
FROM task_notes
WHERE task_id = $1
  AND ($2::text IS NULL OR node_id = $2)
  AND ($3::text IS NULL OR kind = $3)
  AND note_id > $4
ORDER BY note_id ASC
LIMIT $5";

const UPSERT_MEMBER_PRESENCE: &str = "
INSERT INTO member_presence(
    member_key, role, roles, harness, model_id, last_seen_at, last_action
) VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(member_key) DO UPDATE SET
    role = EXCLUDED.role,
    roles = EXCLUDED.roles,
    harness = CASE
        WHEN EXCLUDED.harness <> '' AND EXCLUDED.harness <> 'unknown' THEN EXCLUDED.harness
        ELSE member_presence.harness
    END,
    model_id = CASE
        WHEN EXCLUDED.model_id <> '' AND EXCLUDED.model_id <> 'unknown' THEN EXCLUDED.model_id
        ELSE member_presence.model_id
    END,
    last_seen_at = EXCLUDED.last_seen_at,
    last_action = EXCLUDED.last_action";

const LOCK_NODES_ASCENDING: &str = "
SELECT node_id, task_id, status, version, lease_epoch, claimed_by
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";
