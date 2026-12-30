//! Global notices.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishNoticeInput {
    pub publisher: String,
    pub request_key: String,
    pub body: String,
    pub audience: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub starts_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishNoticeDbParams {
    pub publisher: String,
    pub request_key: String,
    pub body: String,
    pub audience: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub starts_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
    pub now: f64,
}
