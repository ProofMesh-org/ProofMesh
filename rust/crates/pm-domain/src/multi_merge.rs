//! Domain models for automatic multi-file Lean 4 Lake task merges.
//!
//! Tasks exceeding the 2 MiB single-file verifier source limit automatically
//! transition to `multi_file` mode, where each verified/decomposed node is
//! rendered as an independent Lean module and verified via incremental DAG
//! `lake`/`lean` compilation + kernel axiom/contract audit.

use serde::{Deserialize, Serialize};

/// Task merge mode stored on `tasks.merge_mode`.
pub const MERGE_MODE_SINGLE_FILE: &str = "single_file";
pub const MERGE_MODE_MULTI_FILE: &str = "multi_file";

/// Signing domain prefix for multi-file Lake merge HMAC-SHA256 receipts.
pub const MULTI_MERGE_SIGNING_DOMAIN: &[u8] = b"pm-multi-merge-v1\n";

/// Standard Lean 4 axioms permitted for a passed multi-file kernel audit.
pub const STANDARD_LEAN_AXIOMS: &[&str] = &["Classical.choice", "Quot.sound", "propext"];

/// Summary of one `multi_file` task awaiting whole-task Lake verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiMergePendingTask {
    pub task_id: String,
    pub module_name: String,
    pub merge_version: i32,
    pub status: String,
    pub node_count: i64,
    pub estimated_bytes: i64,
}

/// Lightweight graph metadata for one non-PRUNED node (excludes proof body/helpers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiMergeTopologyNode {
    pub id: String,
    pub seq: i64,
    pub root: bool,
    pub statement: String,
    pub imports: Vec<String>,
    pub deps: Vec<String>,
    pub children: Vec<String>,
    pub decomposed: bool,
    pub has_body: bool,
}

/// Streaming export header (first NDJSON line of `/internal/multi-merge/tasks/{id}/export`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiMergeExportHeader {
    pub format_version: u32,
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub allowed_imports: Vec<String>,
    pub shared_prelude: String,
}

/// Streaming export node (subsequent NDJSON lines ordered by `seq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiMergeExportNode {
    pub id: String,
    pub seq: i64,
    pub root: bool,
    pub statement: String,
    pub imports: Vec<String>,
    pub deps: Vec<String>,
    pub children: Vec<String>,
    pub body: Option<String>,
    pub helpers: String,
    pub decomposed: bool,
}

/// One NDJSON frame streamed from Host to `pm-lake-merge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MultiMergeExportFrame {
    Header(MultiMergeExportHeader),
    Node(MultiMergeExportNode),
}

/// Canonical receipt payload signed by the trusted multi-file Lake builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiMergeReceiptPayload {
    pub schema_version: u8,
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub frozen_statement_sha256: String,
    pub manifest_sha256: String,
    pub node_count: u64,
    pub total_source_bytes: u64,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default)]
    pub axioms: Vec<String>,
    pub toolchain: String,
    pub baseline_manifest_sha256: String,
    pub worker_id: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_uri: Option<String>,
}

/// HMAC-SHA256 signed multi-file merge receipt submitted to `POST /internal/multi-merge/tasks/{id}/settle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedMultiMergeReceipt {
    /// Canonical sorted-key compact JSON encoding of [`MultiMergeReceiptPayload`].
    pub payload: String,
    /// Lowercase hex HMAC-SHA256 over `MULTI_MERGE_SIGNING_DOMAIN || payload`.
    pub mac: String,
}

/// Settlement response returned by Host after applying a verified multi-file receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiMergeSettleResponse {
    pub ok: bool,
    pub applied: bool,
    pub task_id: String,
    pub merge_version: i32,
    pub status: String,
    pub manifest_sha256: String,
}

/// Compact summary persisted in `tasks.merged_manifest_json` upon passing multi-file audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMergedManifest {
    pub format_version: u32,
    pub merge_mode: String,
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub frozen_statement_sha256: String,
    pub manifest_sha256: String,
    pub node_count: u64,
    pub total_source_bytes: u64,
    pub axioms: Vec<String>,
    pub toolchain: String,
    pub baseline_manifest_sha256: String,
    pub worker_id: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_uri: Option<String>,
    pub receipt: SignedMultiMergeReceipt,
}

/// Checks whether a sorted axiom list contains only Lean 4's three standard axioms.
pub fn are_standard_lean_axioms(axioms: &[String]) -> bool {
    axioms
        .iter()
        .all(|ax| STANDARD_LEAN_AXIOMS.contains(&ax.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_axioms_validator_rejects_sorry_and_compiler_trust() {
        assert!(are_standard_lean_axioms(&[]));
        assert!(are_standard_lean_axioms(&[
            "Classical.choice".into(),
            "Quot.sound".into(),
            "propext".into(),
        ]));
        assert!(!are_standard_lean_axioms(&["sorryAx".into()]));
        assert!(!are_standard_lean_axioms(&["Lean.ofReduceBool".into()]));
        assert!(!are_standard_lean_axioms(&["Lean.trustCompiler".into()]));
        assert!(!are_standard_lean_axioms(&["Custom.myAxiom".into()]));
    }
}
