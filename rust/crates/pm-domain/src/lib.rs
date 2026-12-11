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
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("self-check instance retired")]
    SelfcheckRetired,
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
    pub tasks: String,
    pub verifiers: String,
    pub mcp: String,
}

impl Default for RuntimeEndpoints {
    fn default() -> Self {
        Self {
            runtime: "/api/runtime".to_string(),
            health: "/api/health".to_string(),
            live: "/api/cluster/live".to_string(),
            tasks: "/api/tasks".to_string(),
            verifiers: "/api/verifiers".to_string(),
            mcp: "/mcp".to_string(),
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
    pub public_dashboard: bool,
    pub auth_required: bool,
    pub github_login: bool,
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
}

mod account;
pub mod checkpoint;
mod metrics;
mod planner;
mod proof;
mod queue;
mod records;
mod verifier;
pub use account::*;
pub use checkpoint::*;
pub use metrics::*;
pub use planner::*;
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
pub use workbench::{
    MissingPrerequisite, ModuleSolvability, SolvabilityFailureHistory, TaskCatalogueEntry,
    TaskQuery, TaskSolvability,
};

mod telemetry;
pub use telemetry::*;

mod contribution;
pub use contribution::*;
mod capacity;
pub use capacity::*;
