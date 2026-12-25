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
mod tests {
    use crate::auth::AuthContext;
    use crate::mcp::{McpConfig, McpService, McpSession, NativeToolError};
    use pm_data::{DataError, McpProverRepository, McpReadRepository, NodeWriteRepository};
    use pm_domain::{
        ClaimNextNodeRequest, ClaimNodeRequest, ClaimedNodeLease, CommitDecompositionOutcome,
        CommitDecompositionRequest, CommitVerifiedProofOutcome, CommitVerifiedProofRequest,
        EnqueueVerificationJobRequest, FailureHistoryPage, LeaseStatusRecord,
        ListFailureHistoryQuery, ListNotesQuery, LockedNodeSnapshot, MemberLeaseItem, OpenNodeItem,
        PostNoteRequest, PublicVerificationJobRecord, RenewLeaseRequest, ReportFailureOutcome,
        ReportFailureRequest, ReportPresenceRequest, SaveCheckpointOutcome, SaveCheckpointRequest,
        SearchVerifiedLemmasQuery, SubmissionReceiptKey, SubmissionReceiptOutcome,
        SubmissionStatusSnapshot, TaskNoteRecord, TaskOverviewBundle, TaskScopeRecord,
        VerificationJobOwner, VerifiedLemmaRecord,
    };
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    fn unused<T>() -> Result<T, DataError> {
        Err(DataError::Unavailable("unused in notes unit test".into()))
    }

    #[derive(Clone, Default)]
    struct NoteTestRepo {
        notes: Arc<Mutex<Vec<TaskNoteRecord>>>,
        posted: Arc<Mutex<Vec<PostNoteRequest>>>,
    }

    #[async_trait::async_trait]
    impl McpReadRepository for NoteTestRepo {
        async fn list_failure_history(
            &self,
            _: &ListFailureHistoryQuery,
            _: f64,
        ) -> Result<FailureHistoryPage, DataError> {
            unused()
        }
        async fn get_task_scope(&self, _: &str) -> Result<Option<TaskScopeRecord>, DataError> {
            unused()
        }
        async fn get_task_overview_bundle(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<TaskOverviewBundle>, DataError> {
            unused()
        }
        async fn search_verified_lemmas(
            &self,
            _: &SearchVerifiedLemmasQuery,
        ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
            unused()
        }
        async fn lookup_submission_status(
            &self,
            _: &SubmissionReceiptKey,
        ) -> Result<SubmissionStatusSnapshot, DataError> {
            unused()
        }
    }

    #[async_trait::async_trait]
    impl NodeWriteRepository for NoteTestRepo {
        async fn claim_node(
            &self,
            _: &ClaimNodeRequest,
            _: &pm_data::SkeletonEligibility<'_>,
        ) -> Result<ClaimedNodeLease, DataError> {
            unused()
        }
        async fn claim_next_node(
            &self,
            _: &ClaimNextNodeRequest,
        ) -> Result<Option<ClaimedNodeLease>, DataError> {
            unused()
        }
        async fn renew_lease(&self, _: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
            unused()
        }
        async fn get_lease_status(
            &self,
            _: &str,
            _: Option<&str>,
            _: f64,
        ) -> Result<Option<LeaseStatusRecord>, DataError> {
            unused()
        }
        async fn list_open_nodes_page(
            &self,
            _: &str,
            _: f64,
            _: Option<&str>,
            _: Option<i64>,
        ) -> Result<Vec<OpenNodeItem>, DataError> {
            unused()
        }
        async fn list_active_leases(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Vec<MemberLeaseItem>, DataError> {
            unused()
        }
        async fn save_checkpoint(
            &self,
            _: &SaveCheckpointRequest,
        ) -> Result<SaveCheckpointOutcome, DataError> {
            unused()
        }
        async fn report_failure(
            &self,
            _: &ReportFailureRequest,
        ) -> Result<ReportFailureOutcome, DataError> {
            unused()
        }
        async fn record_or_replay_submission_receipt(
            &self,
            _: &SubmissionReceiptKey,
            _: &str,
            _: &str,
        ) -> Result<SubmissionReceiptOutcome, DataError> {
            unused()
        }
        async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
            let mut posted = self.posted.lock().unwrap();
            let note_id = (posted.len() + 1) as i64;
            posted.push(req.clone());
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
        async fn list_notes(
            &self,
            query: &ListNotesQuery,
        ) -> Result<Vec<TaskNoteRecord>, DataError> {
            let notes = self.notes.lock().unwrap();
            Ok(notes
                .iter()
                .filter(|n| n.task_id == query.task_id && n.note_id > query.after_note_id)
                .take(query.limit as usize)
                .cloned()
                .collect())
        }
        async fn report_presence(&self, _: &ReportPresenceRequest) -> Result<(), DataError> {
            Ok(())
        }
        async fn lock_nodes_ascending(
            &self,
            _: &[String],
        ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
            unused()
        }
        async fn enqueue_verification_job(
            &self,
            _: &EnqueueVerificationJobRequest,
        ) -> Result<PublicVerificationJobRecord, DataError> {
            unused()
        }
        async fn verification_job_owners(
            &self,
            _: &[String],
        ) -> Result<Vec<VerificationJobOwner>, DataError> {
            unused()
        }
        async fn get_verification_job(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
            unused()
        }
        async fn commit_verified_proof(
            &self,
            _: &CommitVerifiedProofRequest,
        ) -> Result<CommitVerifiedProofOutcome, DataError> {
            unused()
        }
        async fn commit_decomposition(
            &self,
            _: &CommitDecompositionRequest,
        ) -> Result<CommitDecompositionOutcome, DataError> {
            unused()
        }
    }

    impl McpProverRepository for NoteTestRepo {}

    fn session(role: &str, member_id: Option<&str>, instance: bool) -> McpSession {
        McpSession::from_auth(AuthContext {
            member_id: member_id.map(str::to_string),
            roles: BTreeSet::from([role.to_string()]),
            primary_role: Some(role.to_string()),
            instance_enabled: instance.then_some(true),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_notes_tool_spotlights_untrusted_and_legacy_non_broadcast_notes_with_cursor() {
        let repo = NoteTestRepo::default();
        *repo.notes.lock().unwrap() = vec![
            TaskNoteRecord {
                note_id: 10,
                task_id: "task-1".into(),
                author_member: "Ada".into(),
                author_role: "prover".into(),
                kind: "proof_idea".into(),
                authority: "member".into(),
                content: "peer idea".into(),
                created_at: 100.0,
                ..Default::default()
            },
            TaskNoteRecord {
                note_id: 11,
                task_id: "task-1".into(),
                author_member: "PlanB".into(),
                author_role: "planner".into(),
                kind: "proof_idea".into(),
                authority: "planner".into(),
                content: "legacy planner non-broadcast".into(),
                created_at: 101.0,
                ..Default::default()
            },
            TaskNoteRecord {
                note_id: 12,
                task_id: "task-1".into(),
                author_member: "PlanA".into(),
                author_role: "planner".into(),
                kind: "planner_broadcast".into(),
                authority: "authoritative".into(),
                content: "official guidance".into(),
                created_at: 102.0,
                ..Default::default()
            },
            TaskNoteRecord {
                note_id: 13,
                task_id: "task-1".into(),
                author_member: "PlanA".into(),
                author_role: "planner".into(),
                kind: "planner_broadcast".into(),
                authority: "planner".into(),
                content: "legacy broadcast".into(),
                created_at: 103.0,
                ..Default::default()
            },
        ];
        let svc = McpService::new(repo, McpConfig::default());

        let out = svc
            .list_notes_tool(&json!({"task_id": "task-1", "after_note_id": 5}))
            .await
            .unwrap();
        assert_eq!(out["task_id"], "task-1");
        assert_eq!(out["peer_policy"], crate::workbench::PEER_POLICY);
        assert_eq!(out["latest_note_id"], 13);
        let delim = out["untrusted_data_delimiter"].as_str().unwrap();
        assert!(delim.starts_with("PM_UNTRUSTED_"));
        let notes = out["notes"].as_array().unwrap();
        assert_eq!(notes.len(), 4);
        assert_eq!(
            notes[0]["content"].as_str().unwrap(),
            format!("<{delim}>\npeer idea\n</{delim}>")
        );
        assert_eq!(
            notes[1]["content"].as_str().unwrap(),
            format!("<{delim}>\nlegacy planner non-broadcast\n</{delim}>")
        );
        assert_eq!(notes[2]["content"], "official guidance");
        assert_eq!(notes[3]["content"], "legacy broadcast");

        // Empty page preserves `after_note_id` as `latest_note_id`.
        let empty = svc
            .list_notes_tool(&json!({"task_id": "task-1", "after_note_id": 13}))
            .await
            .unwrap();
        assert_eq!(empty["latest_note_id"], 13);
        assert!(empty["notes"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn post_note_tool_enforces_authority_and_planner_broadcast_gate() {
        let repo = NoteTestRepo::default();
        let svc = McpService::new(repo.clone(), McpConfig::default());

        let prover = session("prover", Some("Ada"), false);
        let planner = session("planner", Some("PlanA"), false);
        let instance_planner = session("planner", Some("PlanA"), true);
        let host_token = session("planner", None, false);

        // Non-planner and instance credentials cannot post `planner_broadcast` (-32003).
        for denied in [&prover, &instance_planner] {
            let err = svc
                .post_note_tool(
                    denied,
                    &json!({
                        "task_id": "task-1",
                        "kind": "planner_broadcast",
                        "content": "forged broadcast"
                    }),
                    200.0,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, NativeToolError::Rpc(-32003, _)));
        }
        assert!(repo.posted.lock().unwrap().is_empty());

        // Non-broadcast note from a planner still persists with `authority = "member"`.
        svc.post_note_tool(
            &planner,
            &json!({
                "task_id": "task-1",
                "kind": "proof_idea",
                "content": "informal idea"
            }),
            201.0,
        )
        .await
        .unwrap();

        // Validated `planner_broadcast` from named planner persists `authority = "authoritative"`.
        svc.post_note_tool(
            &planner,
            &json!({
                "task_id": "task-1",
                "kind": "planner_broadcast",
                "content": "authoritative directive"
            }),
            202.0,
        )
        .await
        .unwrap();

        // Unnamed Host token `planner_broadcast` persists `author_member = "host"`, `actor_member_id = None`.
        svc.post_note_tool(
            &host_token,
            &json!({
                "task_id": "task-1",
                "kind": "planner_broadcast",
                "content": "host directive"
            }),
            203.0,
        )
        .await
        .unwrap();

        let posted = repo.posted.lock().unwrap();
        assert_eq!(posted.len(), 3);
        assert_eq!(posted[0].authority, "member");
        assert_eq!(posted[0].author_role, "planner");
        assert_eq!(posted[0].actor_member_id.as_deref(), Some("PlanA"));

        assert_eq!(posted[1].authority, "authoritative");
        assert_eq!(posted[1].author_role, "planner");
        assert_eq!(posted[1].author_member, "PlanA");
        assert_eq!(posted[1].actor_member_id.as_deref(), Some("PlanA"));

        assert_eq!(posted[2].authority, "authoritative");
        assert_eq!(posted[2].author_member, "host");
        assert_eq!(posted[2].actor_member_id, None);
    }
}
