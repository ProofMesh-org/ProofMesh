//! Multi-file Lean 4 Lake project assembly and streaming manifest digest.
//!
//! Renders each verified/decomposed proof node as its own isolated Lean module
//! (`ProofMeshTask/Node_n<seq>.lean`) so tasks of arbitrary size (including
//! gigabyte-scale computational proof trees) compile incrementally in parallel
//! via `lean`/`lake` without hitting the 2 MiB single-file limit or single-file
//! 180s compile ceiling.
//!
//! Both `pm-lake-merge` (offline/online builder) and `pm-host` (`settle`
//! streaming digest verification) share this exact pure module so the settled
//! `manifest_sha256` cryptographically binds PostgreSQL's live proof graph to
//! the compiled and kernel-audited Lake project in O(1) memory per node.

mod render;

use super::{
    check_multi_file_fragment, is_valid_lean_declaration_name, normalize_statement,
    parse_theorem_statement, proposition_term, validate_imports_against_allowlist,
    validate_module_names,
};
use pm_domain::{DomainError, MultiMergeExportHeader, MultiMergeTopologyNode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) use render::render_node_module_with_profile;
pub use render::{
    node_module_name, node_rel_path, render_audit_module, render_contract_module,
    render_lakefile_toml, render_node_module, render_root_module, render_shared_module,
};

/// Root Lake library name reserved for generated multi-file task modules.
pub const TASK_PACKAGE_NAME: &str = "ProofMeshTask";

/// Canonical multi-file export format version bound into `manifest_sha256`.
pub const MULTI_FILE_FORMAT_VERSION: u32 = 1;

/// Per-module upper bound when rendering a single multi-file `.lean` module.
/// Incoming leaf/glue submissions remain capped at 2 MiB; allowing 4 MiB on
/// rendered modules leaves generous headroom for parent import/binder wrappers
/// around legacy ~2 MiB verified leaves.
pub const MAX_MULTI_FILE_MODULE_BYTES: usize = 4 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::BadRequest(message.into())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Validated task-level compilation parameters shared across all generated files.
#[derive(Debug, Clone)]
pub struct MultiFileTaskPlan {
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub frozen_statement: String,
    pub frozen_statement_sha256: String,
    pub target: String,
    pub root_type: String,
    pub local_name: String,
    pub task_imports: BTreeSet<String>,
    pub allowed_imports: BTreeSet<String>,
    pub shared_prelude: String,
}

/// One rendered `.lean` source file and its content digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedLeanFile {
    pub rel_path: String,
    pub module_name: String,
    pub content: String,
    pub sha256: String,
    pub bytes: u64,
}

impl RenderedLeanFile {
    fn new(rel_path: String, module_name: String, content: String) -> Result<Self, DomainError> {
        if content.len() > MAX_MULTI_FILE_MODULE_BYTES {
            return Err(invalid(format!(
                "rendered module {rel_path} ({} bytes) exceeds {} byte per-module limit",
                content.len(),
                MAX_MULTI_FILE_MODULE_BYTES
            )));
        }
        let sha256 = sha256_hex(content.as_bytes());
        let bytes = content.len() as u64;
        Ok(Self {
            rel_path,
            module_name,
            content,
            sha256,
            bytes,
        })
    }
}

/// Compact per-file manifest entry included in canonical `manifest_sha256`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiFileManifestEntry {
    pub rel_path: String,
    pub module_name: String,
    pub node_id: Option<String>,
    pub seq: Option<i64>,
    pub sha256: String,
    pub bytes: u64,
}

/// Finalized deterministic manifest digest covering all rendered `.lean` files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiFileManifestSummary {
    pub format_version: u32,
    pub task_id: String,
    pub merge_version: i32,
    pub module_name: String,
    pub target: String,
    pub frozen_statement_sha256: String,
    pub allowed_imports: Vec<String>,
    pub node_count: u64,
    pub total_source_bytes: u64,
    pub manifest_sha256: String,
    pub files: Vec<MultiFileManifestEntry>,
}

/// Validated graph ordering derived solely from lightweight topology rows.
#[derive(Debug, Clone)]
pub struct ValidatedTopology {
    /// Indices into the input slice in dependency-first topological order.
    pub order: Vec<usize>,
    /// `node_id -> seq` map for resolving child/dep module names.
    pub seq_by_id: BTreeMap<String, i64>,
    /// Root node's `seq`.
    pub root_seq: i64,
    /// Root node's statement (validated equal to `frozen_statement`).
    pub root_statement: String,
}

fn check_no_reserved_package_import(imports: &BTreeSet<String>) -> Result<(), DomainError> {
    for name in imports {
        let top = name.split('.').next().unwrap_or("");
        if top.eq_ignore_ascii_case(TASK_PACKAGE_NAME) {
            return Err(invalid(format!(
                "external import {name:?} collides with reserved package {TASK_PACKAGE_NAME}"
            )));
        }
    }
    Ok(())
}

impl MultiFileTaskPlan {
    pub fn from_header(header: &MultiMergeExportHeader) -> Result<Self, DomainError> {
        let task_imports = validate_module_names(&header.imports)?
            .into_iter()
            .collect::<BTreeSet<_>>();
        let mut allowed_imports = validate_module_names(&header.allowed_imports)?
            .into_iter()
            .collect::<BTreeSet<_>>();
        allowed_imports.extend(task_imports.iter().cloned());
        if allowed_imports.is_empty() {
            allowed_imports.insert("Mathlib".into());
        }
        check_no_reserved_package_import(&task_imports)?;
        check_no_reserved_package_import(&allowed_imports)?;
        validate_imports_against_allowlist(&task_imports, &allowed_imports)?;

        if !header.shared_prelude.trim().is_empty() {
            check_multi_file_fragment(&header.shared_prelude, "shared_prelude", true)?;
        }

        let frozen = normalize_statement(&header.frozen_statement, "frozen statement")?;
        let (target, root_type) = if let Some(parsed) = parse_theorem_statement(&frozen) {
            (parsed.name.to_owned(), parsed.type_expr())
        } else {
            if !is_valid_lean_declaration_name(&header.module_name) {
                return Err(invalid("invalid root module name"));
            }
            (header.module_name.clone(), proposition_term(&frozen))
        };
        let local_name = if target == "goal" {
            "pmResult".to_owned()
        } else {
            "goal".to_owned()
        };
        let frozen_statement_sha256 = sha256_hex(header.frozen_statement.as_bytes());
        Ok(Self {
            task_id: header.task_id.clone(),
            merge_version: header.merge_version,
            module_name: header.module_name.clone(),
            frozen_statement: header.frozen_statement.clone(),
            frozen_statement_sha256,
            target,
            root_type,
            local_name,
            task_imports,
            allowed_imports,
            shared_prelude: header.shared_prelude.clone(),
        })
    }

    pub fn has_shared(&self) -> bool {
        !self.shared_prelude.trim().is_empty()
    }
}

/// Validates single root, frozen statement match, acyclic DAG, full reachability,
/// terminal decomposition invariants, and unique positive `seq` values.
pub fn validate_and_order_topology(
    nodes: &[MultiMergeTopologyNode],
    frozen_statement: &str,
) -> Result<ValidatedTopology, DomainError> {
    let mut roots = nodes.iter().enumerate().filter(|(_, n)| n.root);
    let (root_idx, root) = roots.next().ok_or_else(|| invalid("missing root"))?;
    let root_stmt = normalize_statement(&root.statement, "root statement")?;
    let frozen_stmt = normalize_statement(frozen_statement, "frozen statement")?;
    if roots.next().is_some() || root_stmt != frozen_stmt {
        return Err(invalid("ambiguous or changed root statement"));
    }

    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    let mut seq_by_id: BTreeMap<String, i64> = BTreeMap::new();
    let mut seen_seqs: BTreeSet<i64> = BTreeSet::new();
    for (idx, node) in nodes.iter().enumerate() {
        if node.seq <= 0 || !seen_seqs.insert(node.seq) {
            return Err(invalid(format!(
                "invalid or duplicate node seq {} for {}",
                node.seq, node.id
            )));
        }
        if index.insert(node.id.as_str(), idx).is_some() {
            return Err(invalid(format!("duplicate node_id {}", node.id)));
        }
        if !node.has_body {
            return Err(invalid(format!("missing verified proof for {}", node.id)));
        }
        seq_by_id.insert(node.id.clone(), node.seq);
    }

    let mut order = Vec::with_capacity(nodes.len());
    let mut stack = vec![(root_idx, false)];
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    while let Some((idx, exit)) = stack.pop() {
        if done.contains(&idx) {
            continue;
        }
        let node = &nodes[idx];
        if exit {
            visiting.remove(&idx);
            done.insert(idx);
            order.push(idx);
            continue;
        }
        if !visiting.insert(idx) || node.decomposed == node.children.is_empty() {
            return Err(invalid("cycle or inconsistent decomposition"));
        }
        stack.push((idx, true));
        for dep in node.deps.iter().chain(&node.children).rev() {
            let &child_idx = index
                .get(dep.as_str())
                .ok_or_else(|| invalid("missing dependency"))?;
            stack.push((child_idx, false));
        }
    }
    if order.len() != nodes.len() {
        return Err(invalid("unreachable proof node"));
    }

    Ok(ValidatedTopology {
        order,
        seq_by_id,
        root_seq: root.seq,
        root_statement: root.statement.clone(),
    })
}

/// Streaming manifest builder that hashes every generated `.lean` file without
/// keeping full source strings in memory.
pub struct MultiFileManifestBuilder {
    plan: MultiFileTaskPlan,
    files: Vec<MultiFileManifestEntry>,
    node_count: u64,
    total_source_bytes: u64,
}

impl MultiFileManifestBuilder {
    pub fn new(plan: MultiFileTaskPlan) -> Self {
        Self {
            plan,
            files: Vec::new(),
            node_count: 0,
            total_source_bytes: 0,
        }
    }

    pub fn push_auxiliary(&mut self, file: &RenderedLeanFile) {
        self.total_source_bytes = self.total_source_bytes.saturating_add(file.bytes);
        self.files.push(MultiFileManifestEntry {
            rel_path: file.rel_path.clone(),
            module_name: file.module_name.clone(),
            node_id: None,
            seq: None,
            sha256: file.sha256.clone(),
            bytes: file.bytes,
        });
    }

    pub fn push_node(&mut self, node_id: &str, seq: i64, file: &RenderedLeanFile) {
        self.node_count = self.node_count.saturating_add(1);
        self.total_source_bytes = self.total_source_bytes.saturating_add(file.bytes);
        self.files.push(MultiFileManifestEntry {
            rel_path: file.rel_path.clone(),
            module_name: file.module_name.clone(),
            node_id: Some(node_id.to_owned()),
            seq: Some(seq),
            sha256: file.sha256.clone(),
            bytes: file.bytes,
        });
    }

    /// Finalizes the deterministic `manifest_sha256` over sorted file records.
    pub fn finish(mut self) -> MultiFileManifestSummary {
        self.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let allowed_imports: Vec<String> = self.plan.allowed_imports.iter().cloned().collect();
        let canonical = serde_json::json!({
            "allowed_imports": &allowed_imports,
            "files": &self.files,
            "format_version": MULTI_FILE_FORMAT_VERSION,
            "frozen_statement_sha256": &self.plan.frozen_statement_sha256,
            "merge_version": self.plan.merge_version,
            "module_name": &self.plan.module_name,
            "node_count": self.node_count,
            "target": &self.plan.target,
            "task_id": &self.plan.task_id,
            "total_source_bytes": self.total_source_bytes,
        });
        let encoded = serde_json::to_string(&canonical).expect("canonical manifest json");
        let manifest_sha256 = sha256_hex(encoded.as_bytes());
        MultiFileManifestSummary {
            format_version: MULTI_FILE_FORMAT_VERSION,
            task_id: self.plan.task_id,
            merge_version: self.plan.merge_version,
            module_name: self.plan.module_name,
            target: self.plan.target,
            frozen_statement_sha256: self.plan.frozen_statement_sha256,
            allowed_imports,
            node_count: self.node_count,
            total_source_bytes: self.total_source_bytes,
            manifest_sha256,
            files: self.files,
        }
    }
}

#[cfg(test)]
mod tests;
