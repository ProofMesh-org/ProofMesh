use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskNote {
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
