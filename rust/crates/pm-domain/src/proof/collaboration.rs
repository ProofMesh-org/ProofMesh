use serde::{Deserialize, Serialize};

/// Request to append a task collaboration note.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PostNoteRequest {
    pub task_id: String,
    pub node_id: Option<String>,
    pub author_member: String,
    pub author_role: String,
    #[serde(default)]
    pub actor_member_id: Option<String>,
    pub kind: String,
    pub authority: String,
    pub content: String,
    pub now: f64,
}

/// Stored row from `task_notes`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskNoteRecord {
    pub note_id: i64,
    pub task_id: String,
    pub node_id: Option<String>,
    pub author_member: String,
    pub author_role: String,
    pub kind: String,
    pub authority: String,
    pub content: String,
    pub created_at: f64,
}

/// Query filter for `list_notes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNotesQuery {
    pub task_id: String,
    pub node_id: Option<String>,
    pub kind: Option<String>,
    pub after_note_id: i64,
    pub limit: i64,
}

/// Upsert payload for `member_presence`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportPresenceRequest {
    pub member_key: String,
    pub role: String,
    pub roles: Vec<String>,
    pub harness: String,
    pub model_id: String,
    pub last_action: String,
    pub now: f64,
}

/// Frozen import scope for a single task (`get_allowed_import_signatures`, `search_task_imports`, `search_toolkit_catalog`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScopeRecord {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
    pub allowed_imports: Vec<String>,
    pub trusted_module_versions: String,
    pub overlay_pins: String,
}

/// Filter parameters for cross-task verified lemma discovery (`search_verified_lemmas`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchVerifiedLemmasQuery {
    pub tokens: Vec<String>,
    pub task_id: Option<String>,
    pub tag: Option<String>,
    pub only_merged: bool,
    pub include_proof: bool,
    pub candidate_limit: i64,
}

/// Cluster-verified Lean lemma projection returned by `search_verified_lemmas`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedLemmaRecord {
    pub task_id: String,
    pub module_name: String,
    pub task_status: String,
    pub tags: Vec<String>,
    pub node_id: String,
    pub is_root: bool,
    pub statement: String,
    pub imports: Vec<String>,
    pub contributor: Option<String>,
    pub verified_body: String,
}
