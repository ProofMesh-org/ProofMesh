//! GitHub Web OAuth flows & sessions.

use super::CanonicalRole;
use serde::{Deserialize, Serialize};

pub const GITHUB_SESSION_COOKIE: &str = "__Host-proofmesh_session";
pub const GITHUB_WEB_TOKEN_PREFIX: &str = "pm_web_";
pub const GITHUB_FLOW_TTL_SECS: f64 = 600.0;
pub const GITHUB_SESSION_TTL_SECS: f64 = 8.0 * 3600.0;

/// Persistent GitHub CLI Device Flow record stored in `github_device_flows` (`C-021`).
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDeviceFlowRecord {
    pub device_code: String,
    pub roles: Vec<String>,
    pub expires_at: f64,
    pub next_poll_at: f64,
    pub poll_interval: u64,
}

pub fn empty_github_work() -> serde_json::Value {
    serde_json::json!({"active":{"total":0,"nodes":[]},"solved":{"total":0,"nodes":[]}})
}

pub enum GitHubManagement {
    List,
    Search {
        query: String,
        offset: i64,
        uid: Option<i64>,
    },
    Membership {
        uid: i64,
        roles: Option<Vec<String>>,
        expected_roles: Option<Vec<String>>,
    },
}

/// Account snapshot returned by `POST /auth/github/account`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAccountRead {
    pub work: serde_json::Value,
    pub verifier_history: Vec<serde_json::Value>,
    pub verifier_mode: String,
    pub github_id: i64,
    pub login: String,
    pub member_id: Option<String>,
    pub tier: Option<CanonicalRole>,
    pub roles: Vec<String>,
    pub pending: Option<String>,
    pub devices: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<serde_json::Value>,
}

/// Build the `__Host-proofmesh_session` Set-Cookie header value.
pub fn format_github_web_cookie(value: &str, max_age_secs: i64) -> String {
    format!(
        "{GITHUB_SESSION_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}"
    )
}
