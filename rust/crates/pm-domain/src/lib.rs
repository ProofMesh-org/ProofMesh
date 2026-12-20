//! Shared domain models, DTOs, and error types for ProofMesh Rust Host.
//!
//! This crate is strictly I/O-free and framework-free: no HTTP, SQL, or async runtime dependencies.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// ProofMesh Host compatibility version aligned with `proofmesh/__init__.py`.
pub const HOST_VERSION: &str = "3.3.0";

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

/// Invisible characters that `char::is_control()` (Unicode `Cc`) does not cover but
/// that enable text spoofing in untrusted planner/peer free text: Unicode bidi
/// controls (embeddings, overrides, isolates), zero-width and joiner characters,
/// soft hyphen, the byte-order mark, and the Unicode tag block. The text cleaners
/// strip these in addition to `Cc`; see #410. Targeted at the realistic vectors —
/// pm-domain stays dependency-free, so this is not an exhaustive `Cf` filter.
pub(crate) fn is_unsafe_invisible_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD              // SOFT HYPHEN
        | 0x061C            // ARABIC LETTER MARK
        | 0x180E            // MONGOLIAN VOWEL SEPARATOR
        | 0x200B..=0x200F   // ZWSP, ZWNJ, ZWJ, LRM, RLM
        | 0x202A..=0x202E   // LRE, RLE, PDF, LRO, RLO
        | 0x2060..=0x2064   // WORD JOINER + invisible operators
        | 0x2066..=0x2069   // LRI, RLI, FSI, PDI
        | 0xFEFF            // BOM / ZWNBSP
        | 0xE0000..=0xE007F // Unicode tag block
    )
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
    fn cleaners_strip_bidi_and_zero_width_but_keep_nl_tab() {
        let nl = char::from_u32(0x0A).unwrap();
        let tab = char::from_u32(0x09).unwrap();
        let rlo = char::from_u32(0x202E).unwrap();
        let zwsp = char::from_u32(0x200B).unwrap();
        let soft_hyphen = char::from_u32(0x00AD).unwrap();
        let tag = char::from_u32(0xE0041).unwrap();
        let dirty = format!(
            "ab{}cd{}{}ef{}gh{}ij{}kl",
            rlo, zwsp, soft_hyphen, nl, tab, tag
        );
        let expected = format!("abcdef{}gh{}ijkl", nl, tab);
        assert_eq!(crate::clean_planner_text(&dirty), expected);
        assert_eq!(crate::clean_peer_text(&dirty), expected);
    }
}

mod account;
pub mod assembly;
pub mod checkpoint;
pub mod error_boundary;
pub mod event_stream;
pub mod focus_selection;
pub mod gateway_catalogue;
pub mod goldbach_gap;
pub mod goldbach_outbox;
pub mod goldbach_policy;
pub mod goldbach_receipt;
pub mod goldbach_retry;
pub mod goldbach_sources;
pub mod goldbach_sync;
mod hardware;
mod metrics;
pub mod patrol;
mod planner;
pub mod projects;
mod proof;
mod queue;
mod records;
pub mod runtime_meta;
pub mod submission_identity;
mod verifier;
pub use account::*;
pub use checkpoint::*;
pub use error_boundary::*;
pub use hardware::*;
pub use metrics::*;
pub use planner::*;
pub use proof::*;
pub use queue::*;
pub use records::*;
pub use runtime_meta::*;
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
    TaskNoteQuery, TaskQuery, TaskSolvability, NOTE_KINDS,
};

mod telemetry;
pub use telemetry::*;

mod contribution;
pub use contribution::*;
mod capacity;
pub use capacity::*;
