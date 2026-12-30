mod export;
mod lean;
#[path = "../pipes.rs"]
mod pipes;
mod verify;

pub use export::export_ndjson_to_project;
pub use verify::verify_exported_project;

use super::cache::CacheConfig;
use super::diagnostics::classify_compile_failure;
use super::sandbox::{SandboxConfig, ENV_AUTH_TOKEN, ENV_RECEIPT_KEY};
use pm_domain::{DomainError, MultiMergeReceiptPayload, SignedMultiMergeReceipt};
use pm_service::verifier::multi_merge::sign_multi_merge_receipt;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use wait_timeout::ChildExt;

pub const DEFAULT_TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";
const AUDIT_MARKER: &str = "PM_MULTI_MERGE_AUDIT_OK ";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagNodeSpec {
    pub module_name: String,
    pub rel_path: String,
    pub olean_rel_path: String,
    pub deps: Vec<String>,
    pub is_audit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagSpec {
    pub format_version: u32,
    pub task_id: String,
    pub merge_version: i32,
    pub target: String,
    pub modules: Vec<DagNodeSpec>,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub toolchain: String,
    pub mathlib_rev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub lean_bin: PathBuf,
    pub base_lean_path: String,
    pub jobs: usize,
    pub lean_threads: u16,
    pub memory_mb: u32,
    pub module_timeout_secs: u64,
    pub worker_id: String,
    pub toolchain: String,
    pub baseline_manifest_sha256: String,
    pub artifact_uri: Option<String>,
    pub sandbox: SandboxConfig,
    pub cache: Option<CacheConfig>,
    pub min_free_memory_mb: u64,
}

/// One ordered search path per build, shared by the sandbox, Lean and cache.
/// A daemon resolves the configured aliases anew for the next task.
pub struct ResolvedLeanPath {
    dirs: Vec<PathBuf>,
    cacheable: bool,
}

impl VerifyOptions {
    pub fn resolve_lean_path(&self, project_dir: &Path) -> Result<ResolvedLeanPath, String> {
        let mut dirs = Vec::new();
        let mut cacheable = true;
        for entry in std::env::split_paths(&self.base_lean_path) {
            if entry.as_os_str().is_empty() {
                continue;
            }
            // Lean runs with project_dir as its working directory.
            let path = project_dir.join(entry);
            match fs::canonicalize(&path) {
                Ok(dir) if dir.is_dir() => dirs.push(dir),
                Ok(_) => {
                    return Err(format!(
                        "LEAN_PATH entry {} is not a directory",
                        path.display()
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Lake may include unbuilt packages. Preserve cold builds without
                    // passing a path that could appear after fingerprinting.
                    cacheable = false;
                    eprintln!("[pm-lake-merge] warning: ignoring missing LEAN_PATH entry {} and disabling caching", path.display());
                }
                Err(e) => {
                    return Err(format!(
                        "canonicalize LEAN_PATH entry {}: {e}",
                        path.display()
                    ))
                }
            }
        }
        Ok(ResolvedLeanPath { dirs, cacheable })
    }
}

impl ResolvedLeanPath {
    pub fn joined(&self, build_dir: Option<&Path>) -> Result<String, String> {
        std::env::join_paths(
            build_dir
                .into_iter()
                .chain(self.dirs.iter().map(PathBuf::as_path)),
        )
        .map_err(|e| format!("cannot encode resolved LEAN_PATH: {e}"))?
        .into_string()
        .map_err(|_| "resolved LEAN_PATH is not valid UTF-8".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub receipt_payload: MultiMergeReceiptPayload,
    pub modules_compiled: usize,
    #[serde(default)]
    pub modules_cached: usize,
    pub modules_total: usize,
}

#[derive(Deserialize)]
struct AuditLine {
    target: String,
    axioms: Vec<String>,
}

pub fn sign_outcome(
    outcome: &VerifyOutcome,
    receipt_key: &str,
) -> Result<SignedMultiMergeReceipt, DomainError> {
    sign_multi_merge_receipt(&outcome.receipt_payload, receipt_key)
}

pub fn resolve_lean_path_from_lake(lake_bin: &Path, lake_dir: &Path) -> Result<String, String> {
    let out = Command::new(lake_bin)
        .env_remove(ENV_AUTH_TOKEN)
        .env_remove(ENV_RECEIPT_KEY)
        .current_dir(lake_dir)
        .args(["env", "/usr/bin/printenv", "LEAN_PATH"])
        .output()
        .map_err(|e| format!("run lake env printenv LEAN_PATH: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "lake env printenv LEAN_PATH failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    if path.is_empty() {
        return Err("lake env printenv LEAN_PATH returned empty path".into());
    }
    Ok(path)
}
