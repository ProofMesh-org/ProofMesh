//! Shared domain models, DTOs, and error types for ProofMesh Rust Host.
//!
//! This crate is strictly I/O-free and framework-free: no HTTP, SQL, or async runtime dependencies.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// ProofMesh Host compatibility version aligned with `proofmesh/__init__.py`.
pub const HOST_VERSION: &str = "2.14.0";

/// Service identifier exposed by `/api/health` and `/api/runtime`.
pub const SERVICE_NAME: &str = "ProofMesh";

/// Domain-level error taxonomy shared across data, service, and router layers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    UnprocessableEntity(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    ServiceUnavailable(String),
    #[error("{0}")]
    Internal(String),
}

/// Honest liveness/readiness payload for `GET /api/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub ok: bool,
    pub service: String,
    pub version: String,
    pub component: String,
    pub db_wired: bool,
}

impl HealthStatus {
    pub fn skeleton() -> Self {
        Self {
            ok: true,
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            component: "pm-host".to_string(),
            db_wired: false,
        }
    }
}

/// Public endpoint directory returned inside `GET /api/runtime`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeEndpoints {
    pub runtime: String,
    pub health: String,
    pub live: String,
    pub leaderboard: String,
    pub tasks: String,
    pub dispatch_queue: String,
    pub models_tiers: String,
    pub site_notices: String,
    pub notices: String,
    pub toolkit_search: String,
    pub invites_redeem: String,
    pub me_agents: String,
    pub verifiers: String,
    pub verification_jobs: String,
    pub admin_overview: String,
    pub mcp: String,
    pub metrics: String,
    pub auth_github_session: String,
    pub auth_github_start: String,
    pub auth_github_callback: String,
    pub auth_github_account: String,
    pub auth_github_logout: String,
    pub auth_github_device_start: String,
    pub auth_github_device_poll: String,
    pub auth_github_device_activate: String,
}

impl Default for RuntimeEndpoints {
    fn default() -> Self {
        Self {
            runtime: "/api/runtime".to_string(),
            health: "/api/health".to_string(),
            live: "/api/cluster/live".to_string(),
            leaderboard: "/api/leaderboard".to_string(),
            tasks: "/api/tasks".to_string(),
            dispatch_queue: "/api/dispatch/queue".to_string(),
            models_tiers: "/api/models/tiers".to_string(),
            site_notices: "/api/site-notices".to_string(),
            notices: "/api/notices".to_string(),
            toolkit_search: "/api/toolkit/search".to_string(),
            invites_redeem: "/api/invites/redeem".to_string(),
            me_agents: "/api/me/agents".to_string(),
            verifiers: "/api/verifiers".to_string(),
            verification_jobs: "/api/verification-jobs".to_string(),
            admin_overview: "/api/admin/overview".to_string(),
            mcp: "/mcp".to_string(),
            metrics: "/metrics".to_string(),
            auth_github_session: "/auth/github/session".to_string(),
            auth_github_start: "/auth/github/start".to_string(),
            auth_github_callback: "/auth/github/callback".to_string(),
            auth_github_account: "/auth/github/account".to_string(),
            auth_github_logout: "/auth/github/logout".to_string(),
            auth_github_device_start: "/auth/github/device/start".to_string(),
            auth_github_device_poll: "/auth/github/device/poll".to_string(),
            auth_github_device_activate: "/auth/github/device/activate".to_string(),
        }
    }
}

/// Host runtime metadata matching `proofmesh/server.py::_runtime_payload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub service: String,
    pub version: String,
    pub api_mode: String,
    pub database_backend: String,
    pub backend: String,
    pub verifier_mode: String,
    pub metacognition: bool,
    pub public_dashboard: bool,
    pub auth_required: bool,
    pub github_login: bool,
    pub client_artifacts_hosted: bool,
    pub endpoints: RuntimeEndpoints,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_health_serializes_expected_fields() {
        let value = serde_json::to_value(HealthStatus::skeleton()).expect("serialize health");
        assert_eq!(value["ok"], true);
        assert_eq!(value["service"], "ProofMesh");
        assert_eq!(value["version"], HOST_VERSION);
        assert_eq!(value["component"], "pm-host");
        assert_eq!(value["db_wired"], false);
    }

    #[test]
    fn domain_error_displays_inner_message() {
        let err = DomainError::Conflict("lease epoch mismatch".to_string());
        assert_eq!(err.to_string(), "lease epoch mismatch");
    }

    #[test]
    fn runtime_endpoint_directory_matches_python_payload() {
        let endpoints = serde_json::to_value(RuntimeEndpoints::default()).unwrap();
        let object = endpoints.as_object().unwrap();
        assert_eq!(object.len(), 25);
        for key in [
            "runtime",
            "health",
            "live",
            "leaderboard",
            "tasks",
            "dispatch_queue",
            "models_tiers",
            "site_notices",
            "notices",
            "toolkit_search",
            "invites_redeem",
            "me_agents",
            "verifiers",
            "verification_jobs",
            "admin_overview",
            "mcp",
            "metrics",
            "auth_github_session",
            "auth_github_start",
            "auth_github_callback",
            "auth_github_account",
            "auth_github_logout",
            "auth_github_device_start",
            "auth_github_device_poll",
            "auth_github_device_activate",
        ] {
            assert!(
                object[key].as_str().unwrap().starts_with('/'),
                "missing endpoint {key}"
            );
        }
    }
}

mod proof;
mod queue;
mod records;
mod verifier;
pub use proof::*;
pub use queue::*;
pub use records::*;
pub use verifier::*;

#[cfg(test)]
mod record_tests {
    use super::*;
    #[test]
    fn snapshot_round_trips() {
        let snapshot = ClusterLiveRaw {
            tasks: vec![TaskSummaryRecord {
                tags: vec!["algebra".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_str::<ClusterLiveRaw>(&json).unwrap(),
            snapshot
        );
    }
}

mod workbench;
pub use workbench::{TaskCatalogueEntry, TaskQuery, TaskSolvability};

mod telemetry;
pub use telemetry::*;

mod contribution;
pub use contribution::*;
mod capacity;
pub use capacity::*;
