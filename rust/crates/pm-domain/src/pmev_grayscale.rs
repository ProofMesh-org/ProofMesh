//! Pure domain constants and wire DTOs for the PMEV grayscale verification
//! channel (`verifier_channel = "pmev"`), 8 MiB single-file tolerance, and
//! Mode-M multi-file `lean4:dag-l2` packaging (`GRAYSCALE_CONTRACT v1`).

use crate::DomainError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Default single-file assembled Lean obligation ceiling (`2 MiB`).
pub const MAX_DEFAULT_SINGLE_FILE_BYTES: usize = 2 * 1024 * 1024;
/// PMEV grayscale single-file fragment & assembled obligation ceiling (`8 MiB`).
pub const MAX_PMEV_SINGLE_FILE_BYTES: usize = 8 * 1024 * 1024;
/// One assembled theorem signature for PMEV single-file drafts and final proofs.
pub const MAX_PMEV_SIGNATURE_BYTES: usize = 16 * 1024;
/// PMEV grayscale single-file `/v1/enqueue-lean` JSON wire ceiling (`12 MiB`).
pub const MAX_PMEV_LEAN_JSON_BYTES: usize = 12 * 1024 * 1024;
/// PMEV grayscale multi-file `/v1/enqueue-dag` JSON wire ceiling (`24 MiB`).
pub const MAX_PMEV_DAG_JSON_BYTES: usize = 24 * 1024 * 1024;
/// Maximum user-submitted modules per multi-file `modules` submission.
pub const MAX_PMEV_DAG_MODULES: usize = 64;
/// Host-reserved `PmSeal.Anchor` module allowance (`+1` -> `65` wire modules on `/v1/enqueue-dag`).
pub const MAX_PMEV_HOST_ANCHOR_MODULES: usize = 1;
/// Maximum assembled manifest modules sent over `/v1/enqueue-dag` (`64` user + `1` `PmSeal.Anchor`).
pub const MAX_PMEV_WIRE_DAG_MODULES: usize = MAX_PMEV_DAG_MODULES + MAX_PMEV_HOST_ANCHOR_MODULES;
/// Per-module raw/stripped source ceiling (`4 MiB`).
pub const MAX_PMEV_MODULE_SOURCE_BYTES: usize = 4 * 1024 * 1024;
/// Soft advisory threshold above which Host attaches a non-blocking split hint (`512 KiB`).
pub const SOFT_PMEV_MODULE_SPLIT_BYTES: usize = 512 * 1024;
/// Total pre-deduplication user module + supplemental proof source ceiling (`16 MiB`).
pub const MAX_PMEV_TOTAL_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Host-reserved `PmSeal.Anchor` source headroom (`64 KiB`).
pub const MAX_PMEV_HOST_ANCHOR_HEADROOM_BYTES: usize = 64 * 1024;
/// Total assembled wire source ceiling across user modules + `PmSeal.Anchor` (`16 MiB + 64 KiB`).
pub const MAX_PMEV_WIRE_TOTAL_SOURCE_BYTES: usize =
    MAX_PMEV_TOTAL_SOURCE_BYTES + MAX_PMEV_HOST_ANCHOR_HEADROOM_BYTES;
/// Total `role == "definitions"` module source ceiling (`2 MiB`).
pub const MAX_PMEV_DEFINITIONS_BUDGET_BYTES: usize = 2 * 1024 * 1024;

/// Default per-member in-flight PMEV large-job concurrency limit (`PROOFMESH_PMEV_MAX_MEMBER_LARGE_INFLIGHT`).
pub const DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT: i64 = 1;
/// Default cluster-wide in-flight multi-file DAG concurrency limit (`PROOFMESH_PMEV_MAX_GLOBAL_DAG_INFLIGHT`).
pub const DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT: i64 = 3;

/// Machine-readable error code returned with HTTP `429` / MCP structured error on PMEV inflight saturation.
pub const PMEV_INFLIGHT_LIMIT_CODE: &str = "PMEV_GRAYSCALE_INFLIGHT_LIMIT";
/// Machine-readable error code returned with HTTP `503` / MCP structured error when the PMEV grayscale backend is unreachable.
pub const PMEV_GRAYSCALE_UNAVAILABLE_CODE: &str = "pmev_grayscale_unavailable";
/// Machine-readable error code returned with HTTP `400` when `definitions` modules exceed `2 MiB`.
pub const DEFINITIONS_BUDGET_EXCEEDED_CODE: &str = "definitions_budget_exceeded";
/// Machine-readable error code returned with HTTP `400` when a DAG manifest or module violates Mode-M / manifest constraints.
pub const PMEV_MANIFEST_REJECTED_CODE: &str = "manifest_rejected";
/// Internal tag marking a `pmev_grayscale_unavailable` failure that occurred before any upstream commit; stripped at client boundaries.
pub const PMEV_UNCOMMITTED_MARKER: &str = "[uncommitted]";

/// `(error_code, retryable)` table shared across HTTP (`pm-router`) and MCP (`pm-service::mcp`).
pub const PMEV_STRUCTURED_ERROR_CODES: [(&str, bool); 4] = [
    (PMEV_INFLIGHT_LIMIT_CODE, true),
    (PMEV_GRAYSCALE_UNAVAILABLE_CODE, true),
    (DEFINITIONS_BUDGET_EXCEEDED_CODE, false),
    (PMEV_MANIFEST_REJECTED_CODE, false),
];

/// Builds a `DomainError::ServiceUnavailable` carrying `pmev_grayscale_unavailable` and optional
/// uncommitted marker (stripped before leaving HTTP/MCP boundaries).
pub fn format_pmev_unavailable_error(detail: &str, uncommitted: bool) -> DomainError {
    let trimmed = detail.trim();
    let msg = if trimmed.is_empty() {
        "PMEV grayscale verifier is temporarily unavailable"
    } else {
        trimmed
    };
    if uncommitted {
        DomainError::ServiceUnavailable(format!(
            "{PMEV_GRAYSCALE_UNAVAILABLE_CODE}: {PMEV_UNCOMMITTED_MARKER} {msg}"
        ))
    } else {
        DomainError::ServiceUnavailable(format!("{PMEV_GRAYSCALE_UNAVAILABLE_CODE}: {msg}"))
    }
}

/// Returns `true` if `err` represents a `pmev_grayscale_unavailable` `ServiceUnavailable`.
pub fn is_pmev_unavailable(err: &DomainError) -> bool {
    matches!(
        err,
        DomainError::ServiceUnavailable(msg) if msg.starts_with(PMEV_GRAYSCALE_UNAVAILABLE_CODE)
    )
}

/// Returns `true` if `err` represents a `pmev_grayscale_unavailable` error known not to have been committed upstream.
pub fn is_uncommitted_pmev_unavailable(err: &DomainError) -> bool {
    matches!(
        err,
        DomainError::ServiceUnavailable(msg)
            if msg.starts_with(PMEV_GRAYSCALE_UNAVAILABLE_CODE)
                && msg.contains(PMEV_UNCOMMITTED_MARKER)
    )
}

/// Cleans the suffix following a structured PMEV error code prefix for HTTP/MCP client emission.
pub fn clean_pmev_structured_detail(rest: &str) -> &str {
    let after_colon = rest.trim_start_matches(':').trim();
    after_colon
        .strip_prefix(PMEV_UNCOMMITTED_MARKER)
        .unwrap_or(after_colon)
        .trim()
}

/// Canonical `lean4:dag-l2` capability identifier on PMEV's dedicated DAG listener.
pub const PMEV_DAG_L2_CAPABILITY: &str = "lean4:dag-l2";

/// Outbound HTTP header signalling explicit PMEV grayscale routing to `pmev_gray_router.py`.
pub const VERIFIER_CHANNEL_HEADER: &str = "x-proofmesh-verifier-channel";

/// Target verification channel selected by `submit_proof` or `POST /api/verification-jobs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifierChannel {
    #[default]
    Default,
    Pmev,
}

impl VerifierChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Pmev => "pmev",
        }
    }

    pub fn parse_optional(raw: Option<&str>, has_modules: bool) -> Result<Self, DomainError> {
        match (raw, has_modules) {
            (None, false) => Ok(Self::Default),
            (None, true) => Ok(Self::Pmev),
            (Some("default"), false) => Ok(Self::Default),
            (Some("default"), true) => Err(DomainError::BadRequest(
                "multi-file `modules` verification requires verifier_channel = \"pmev\"".into(),
            )),
            (Some("pmev"), _) => Ok(Self::Pmev),
            (Some(_), _) => Err(DomainError::BadRequest(
                "verifier_channel must be \"default\" or \"pmev\"".into(),
            )),
        }
    }
}

/// User-supplied module item in `submit_proof(modules=[...])` or `POST /api/verification-jobs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmevRawModuleInput {
    #[serde(default)]
    pub module_name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    pub code: String,
    #[serde(default)]
    pub imports: Option<Vec<String>>,
    #[serde(default)]
    pub deps: Option<Vec<String>>,
    #[serde(default)]
    pub signatures: Option<Vec<String>>,
    #[serde(default)]
    pub is_root: Option<bool>,
}

/// Wire role inside PMEV `DAG_L2` manifests (`pmev_scheduler::dag_l2::Role`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PmevDagRole {
    Definitions,
    Proof,
}

impl PmevDagRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Definitions => "definitions",
            Self::Proof => "proof",
        }
    }
}

/// Deterministic `DAG_L2` manifest module entry matching `pmev_scheduler::dag_l2::Module`
/// (`#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmevDagManifestModule {
    pub module_name: String,
    pub role: PmevDagRole,
    pub source_sha256: String,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub imports: BTreeSet<String>,
    #[serde(default)]
    pub signatures: Vec<String>,
}

/// Deterministic `DAG_L2` manifest matching `pmev_scheduler::dag_l2::Manifest`
/// (`#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PmevDagManifest {
    pub schema_version: u32,
    pub root: String,
    pub modules: Vec<PmevDagManifestModule>,
}
