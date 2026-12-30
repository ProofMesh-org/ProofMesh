mod repo;

use crate::auth::AuthContext;
use crate::mcp::{McpConfig, McpService, McpSession, NativeToolError};
use pm_domain::TaskNoteRecord;
use repo::NoteTestRepo;
use serde_json::json;
use std::collections::BTreeSet;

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
