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
/// PMEV grayscale single-file `/v1/enqueue-lean` JSON wire ceiling (`12 MiB`).
pub const MAX_PMEV_LEAN_JSON_BYTES: usize = 12 * 1024 * 1024;
/// PMEV grayscale multi-file `/v1/enqueue-dag` JSON wire ceiling (`24 MiB`).
pub const MAX_PMEV_DAG_JSON_BYTES: usize = 24 * 1024 * 1024;
/// Maximum user-submitted modules per multi-file `modules` submission.
pub const MAX_PMEV_DAG_MODULES: usize = 64;
/// Per-module raw/stripped source ceiling (`4 MiB`).
pub const MAX_PMEV_MODULE_SOURCE_BYTES: usize = 4 * 1024 * 1024;
/// Soft advisory threshold above which Host attaches a non-blocking split hint (`512 KiB`).
pub const SOFT_PMEV_MODULE_SPLIT_BYTES: usize = 512 * 1024;
/// Total pre-deduplication user module source ceiling (`16 MiB`).
pub const MAX_PMEV_TOTAL_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Total `role == "definitions"` module source ceiling (`2 MiB`).
pub const MAX_PMEV_DEFINITIONS_BUDGET_BYTES: usize = 2 * 1024 * 1024;

/// Default per-member in-flight PMEV large-job concurrency limit (`PROOFMESH_PMEV_MAX_MEMBER_LARGE_INFLIGHT`).
pub const DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT: i64 = 1;
/// Default cluster-wide in-flight multi-file DAG concurrency limit (`PROOFMESH_PMEV_MAX_GLOBAL_DAG_INFLIGHT`).
pub const DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT: i64 = 3;

/// Machine-readable error code returned with HTTP `429` / MCP structured error on PMEV inflight saturation.
pub const PMEV_INFLIGHT_LIMIT_CODE: &str = "PMEV_GRAYSCALE_INFLIGHT_LIMIT";
/// Machine-readable error code returned with HTTP `400` when `definitions` modules exceed `2 MiB`.
pub const DEFINITIONS_BUDGET_EXCEEDED_CODE: &str = "definitions_budget_exceeded";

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

    pub fn parse_optional(
        raw: Option<&str>,
        has_modules: bool,
    ) -> Result<Self, DomainError> {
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
