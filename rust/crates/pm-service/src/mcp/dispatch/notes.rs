//! MCP `post_note` and `list_notes` handlers extracted from `dispatch.rs`
//! (with unified `<PM_UNTRUSTED_nonce>` spotlighting and `planner_broadcast`
//! task-ownership authority rules per C-011 / C-013).

use super::super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    pub(super) async fn post_note_tool(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let (task_id, node_id, content) = bounds::post_note_fields(args)?;
        let kind = optional_str(args, "kind").unwrap_or("proof_idea");
        if !NOTE_KINDS.contains(&kind) {
            return Err(DomainError::BadRequest("invalid note kind".into()).into());
        }
        // Only `planner_broadcast` validated by `to_planner_actor()` + per-task
        // `check_can_manage_task` in `notes.rs` receives `authority = "authoritative"`.
        // All non-broadcast notes stay `authority = "member"` so non-owner planners
        // cannot bypass untrusted peer spotlighting on another planner's task.
        let (author_role, actor_member_id, authority) = if kind == "planner_broadcast" {
            let actor = session.auth.to_planner_actor().map_err(|err| match err {
                DomainError::Forbidden(msg) => NativeToolError::Rpc(-32003, msg),
                other => NativeToolError::Domain(other),
            })?;
            (actor.role, actor.member_id, "authoritative")
        } else {
            let role = if session.is_instance() {
                "prover".to_string()
            } else {
                session
                    .auth
                    .primary_role
                    .clone()
                    .unwrap_or_else(|| "prover".into())
            };
            (role, session.auth.member_id.clone(), "member")
        };
        let author_member = actor_member_id.clone().unwrap_or_else(|| "host".into());
        let note = self
            .repo
            .post_note(&PostNoteRequest {
                task_id,
                node_id,
                author_member,
                author_role,
                actor_member_id,
                kind: kind.to_string(),
                authority: authority.to_string(),
                content,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!(note))
    }

    pub(super) async fn list_notes_tool(&self, args: &Value) -> Result<Value, NativeToolError> {
        let task_id = validate_task_id(required_str(args, "task_id")?)?;
        let after_note_id = optional_i64(args, "after_note_id")?.unwrap_or(0).max(0);
        let limit = optional_i64(args, "limit")?.unwrap_or(50).clamp(1, 200);
        let kind = optional_str(args, "kind");
        if kind.is_some_and(|k| !NOTE_KINDS.contains(&k)) {
            return Err(DomainError::BadRequest("invalid note kind".into()).into());
        }
        let notes = self
            .repo
            .list_notes(&ListNotesQuery {
                task_id: task_id.to_string(),
                node_id: optional_str(args, "node_id").map(str::to_string),
                kind: kind.map(str::to_string),
                after_note_id,
                limit,
            })
            .await
            .map_err(DataError::into_domain)?;
        let delimiter = crate::workbench::new_untrusted_delimiter()?;
        // `SELECT_TASK_NOTES` orders `ORDER BY note_id ASC`, so `.last()` carries the cursor.
        let latest_note_id = notes.last().map(|n| n.note_id).unwrap_or(after_note_id);
        let rows: Vec<Value> = notes
            .into_iter()
            .map(|note| {
                let content = crate::workbench::spotlight_note_content(
                    &note.content,
                    &note.authority,
                    &note.kind,
                    &delimiter,
                );
                json!({
                    "note_id": note.note_id,
                    "task_id": note.task_id,
                    "node_id": note.node_id,
                    "author_member": note.author_member,
                    "author_role": note.author_role,
                    "kind": note.kind,
                    "authority": note.authority,
                    "content": content,
                    "created_at": note.created_at,
                })
            })
            .collect();
        Ok(json!({
            "task_id": task_id,
            "peer_policy": crate::workbench::PEER_POLICY,
            "latest_note_id": latest_note_id,
            "notes": rows,
            "untrusted_data_delimiter": delimiter,
        }))
    }
}

#[cfg(test)]
mod tests;
