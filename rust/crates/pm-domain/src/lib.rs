//! Shared domain models, DTOs, and error types for ProofMesh Rust Host.
//!
//! This crate is strictly I/O-free and framework-free: no HTTP, SQL, or async runtime dependencies.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// ProofMesh Host compatibility version.
pub const HOST_VERSION: &str = "4.8.0";

/// Canonical Points proof target key.
///
/// The legacy form is retained for ordinary identifiers. A task or node ID
/// containing a colon uses the byte-length framed form required by the Points
/// service so the two tuple elements cannot be confused on the wire.
pub fn points_proof_target_key(task_id: &str, node_id: &str) -> String {
    if task_id.contains(':') || node_id.contains(':') {
        format!("node2:{}:{}{}", task_id.len(), task_id, node_id)
    } else {
        format!("node:{task_id}:{node_id}")
    }
}

/// Canonical Points decomposition target key.
pub fn points_decomposition_target_key(task_id: &str, node_id: &str) -> String {
    if task_id.contains(':') || node_id.contains(':') {
        format!("decomp2:{}:{}{}", task_id.len(), task_id, node_id)
    } else {
        format!("decomp:{task_id}:{node_id}")
    }
}

/// Recommended minimum `proofmesh-client` version for upgrade reminders.
pub const RECOMMENDED_CLIENT_VERSION: &str = "4.2.3";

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
    #[error("{0}")]
    TooManyRequests(String),
    #[error("{0}")]
    ServiceUnavailable(String),
    #[error("{0}")]
    Internal(String),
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

/// Host runtime metadata returned by `GET /api/runtime`.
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
mod compute_permit;
pub mod error_boundary;
pub mod event_stream;
mod external_verifier;
mod metrics;
pub mod multi_merge;
mod planner;
pub mod pmev_grayscale;
pub mod projects;
mod proof;
mod queue;
mod records;
pub mod reflector;
mod replan_budget;
pub mod runtime_meta;
pub use account::*;
pub use checkpoint::*;
pub use compute_permit::*;
pub use error_boundary::*;
pub use external_verifier::*;
pub use metrics::*;
pub use multi_merge::*;
pub use planner::*;
pub use pmev_grayscale::*;
pub use projects::is_valid_protocol_identifier;
pub use proof::*;
pub use queue::*;
pub use records::*;
pub use replan_budget::*;
pub use runtime_meta::*;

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

mod task_tree;
pub use task_tree::{TaskTreeQuery, TreePageQuery};

mod catalog;
pub use catalog::{CatalogQuery, CatalogSort};
mod workbench;
pub use workbench::{
    MissingPrerequisite, ModuleSolvability, SolvabilityFailureHistory, TaskCatalogueEntry,
    TaskNoteQuery, TaskQuery, TaskSolvability, NOTE_KINDS,
};

mod telemetry;
pub use telemetry::*;

mod contribution;
pub use contribution::*;
