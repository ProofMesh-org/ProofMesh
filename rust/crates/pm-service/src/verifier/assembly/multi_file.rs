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

use super::{
    check_multi_file_fragment, frozen_contract, import_header, indent_lines,
    is_valid_lean_declaration_name, normalize_statement, normalize_sublemma_hygiene,
    parse_theorem_statement, proposition_term, sanitize_lean_binder,
    validate_imports_against_allowlist, validate_module_names, ParsedTheorem,
};
use crate::metrics::ImportProfile;
use pm_domain::{
    DomainError, MultiMergeExportHeader, MultiMergeExportNode, MultiMergeTopologyNode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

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

pub fn node_module_name(seq: i64) -> String {
    format!("{TASK_PACKAGE_NAME}.Node_n{seq}")
}

pub fn node_rel_path(seq: i64) -> String {
    format!("{TASK_PACKAGE_NAME}/Node_n{seq}.lean")
}

/// Renders `ProofMeshTask/Shared.lean` if `shared_prelude` is non-empty.
pub fn render_shared_module(
    plan: &MultiFileTaskPlan,
) -> Result<Option<RenderedLeanFile>, DomainError> {
    if !plan.has_shared() {
        return Ok(None);
    }
    let mut source = import_header(&plan.task_imports);
    let clean = normalize_sublemma_hygiene(&plan.shared_prelude);
    source.push_str("section\nnamespace ProofMesh.Shared\n");
    source.push_str(&clean);
    if !clean.ends_with('\n') {
        source.push('\n');
    }
    source.push_str("end ProofMesh.Shared\nend\n");
    RenderedLeanFile::new(
        format!("{TASK_PACKAGE_NAME}/Shared.lean"),
        format!("{TASK_PACKAGE_NAME}.Shared"),
        source,
    )
    .map(Some)
}

/// Renders one node as an isolated module `ProofMeshTask/Node_n<seq>.lean`.
pub fn render_node_module(
    plan: &MultiFileTaskPlan,
    node: &MultiMergeExportNode,
    seq_by_id: &BTreeMap<String, i64>,
) -> Result<RenderedLeanFile, DomainError> {
    render_node_module_with_profile(plan, node, seq_by_id).map(|(file, _)| file)
}

pub(crate) fn render_node_module_with_profile(
    plan: &MultiFileTaskPlan,
    node: &MultiMergeExportNode,
    seq_by_id: &BTreeMap<String, i64>,
) -> Result<(RenderedLeanFile, ImportProfile), DomainError> {
    let body = node
        .body
        .as_deref()
        .ok_or_else(|| invalid(format!("missing verified proof for {}", node.id)))?;
    check_multi_file_fragment(body, "proof", false)?;
    check_multi_file_fragment(&node.helpers, "helpers", true)?;

    let raw_imports = if node.imports.is_empty() {
        plan.task_imports.iter().cloned().collect::<Vec<_>>()
    } else {
        node.imports.clone()
    };
    let effective_imports = validate_module_names(&raw_imports)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    check_no_reserved_package_import(&effective_imports)?;
    validate_imports_against_allowlist(&effective_imports, &plan.allowed_imports)?;

    let statement = normalize_statement(&node.statement, "statement")?;
    let parsed = if statement.starts_with("theorem ") {
        Some(parse_theorem_statement(&statement).ok_or_else(|| invalid("invalid theorem"))?)
    } else {
        None
    };
    let ty = parsed
        .as_ref()
        .map(ParsedTheorem::type_expr)
        .unwrap_or_else(|| proposition_term(&statement));

    let mut source = import_header(&effective_imports);
    if plan.has_shared() {
        source.push_str(&format!("import {TASK_PACKAGE_NAME}.Shared\n"));
    }

    let mut imported_seqs = BTreeSet::new();
    for dep_id in node.deps.iter().chain(&node.children) {
        let &dep_seq = seq_by_id
            .get(dep_id)
            .ok_or_else(|| invalid(format!("missing dependency {dep_id} for {}", node.id)))?;
        if imported_seqs.insert(dep_seq) {
            source.push_str(&format!("import {}\n", node_module_name(dep_seq)));
        }
    }

    let ns = format!("ProofMesh.Node_n{}", node.seq);
    source.push_str(&format!("\nsection\nnamespace {ns}\n"));
    if !node.helpers.trim().is_empty() {
        source.push_str(&normalize_sublemma_hygiene(&node.helpers));
        source.push('\n');
    }

    let binders = parsed
        .as_ref()
        .filter(|_| node.deps.is_empty() && !node.decomposed);
    if let Some(decl) = binders {
        source.push_str(&format!(
            "theorem {} {} : {} :=\n",
            plan.local_name, decl.binders, decl.return_type
        ));
    } else {
        source.push_str(&format!("theorem {} : {ty} :=\n", plan.local_name));
    }

    let mut used = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for id in node.deps.iter().chain(&node.children) {
        if seen.insert(id) {
            let binder = sanitize_lean_binder(id, &mut used);
            let &dep_seq = seq_by_id
                .get(id)
                .ok_or_else(|| invalid("dependency order"))?;
            let dep_decl = format!("ProofMesh.Node_n{dep_seq}.{}", plan.local_name);
            source.push_str(&format!("  let {binder} := @{dep_decl}\n"));
        }
    }
    source.push_str(&indent_lines(&normalize_sublemma_hygiene(body), "  "));
    source.push_str(&format!("\nend {ns}\nend\n"));

    let file = RenderedLeanFile::new(node_rel_path(node.seq), node_module_name(node.seq), source)?;
    Ok((file, ImportProfile::classify(&effective_imports)))
}

/// Renders `ProofMeshTask/Root.lean`, exposing the exact frozen root theorem.
pub fn render_root_module(
    plan: &MultiFileTaskPlan,
    root_seq: i64,
    root_statement: &str,
) -> Result<RenderedLeanFile, DomainError> {
    let statement = normalize_statement(root_statement, "root statement")?;
    let parsed = if statement.starts_with("theorem ") {
        Some(parse_theorem_statement(&statement).ok_or_else(|| invalid("invalid root theorem"))?)
    } else {
        None
    };
    let ty = parsed
        .as_ref()
        .map(ParsedTheorem::type_expr)
        .unwrap_or_else(|| proposition_term(&statement));
    let signature = match parsed {
        Some(decl) if !decl.binders.is_empty() => format!("theorem {} : {ty}", decl.name),
        Some(_) => statement,
        None => format!("theorem {} : {ty}", plan.target),
    };

    let mut source = import_header(&plan.task_imports);
    if plan.has_shared() {
        source.push_str(&format!("import {TASK_PACKAGE_NAME}.Shared\n"));
    }
    source.push_str(&format!("import {}\n\n", node_module_name(root_seq)));
    source.push_str("section\n");
    source.push_str(&frozen_contract(
        "proofMeshRootFrozenContract",
        &plan.root_type,
    ));
    source.push_str("end\n\n");
    source.push_str(&format!(
        "section\n{signature} :=\n  @ProofMesh.Node_n{root_seq}.{}\nend\n\nexample : proofMeshRootFrozenContract := @{}\n",
        plan.local_name, plan.target
    ));

    RenderedLeanFile::new(
        format!("{TASK_PACKAGE_NAME}/Root.lean"),
        format!("{TASK_PACKAGE_NAME}.Root"),
        source,
    )
}

/// Renders `ProofMeshTask/Audit.lean`, verifying at Lean kernel elaboration time
/// that the exported target is a real non-unsafe theorem matching the frozen
/// contract with only standard axioms `{propext, Classical.choice, Quot.sound}`.
pub fn render_audit_module(plan: &MultiFileTaskPlan) -> Result<RenderedLeanFile, DomainError> {
    let mut source = String::from("import Lean\n");
    source.push_str(&import_header(&plan.task_imports));
    if plan.has_shared() {
        source.push_str(&format!("import {TASK_PACKAGE_NAME}.Shared\n"));
    }
    source.push_str(&format!("import {TASK_PACKAGE_NAME}.Root\n\n"));
    source.push_str("section\n");
    source.push_str(&frozen_contract(
        "proofMeshAuditFrozenContract",
        &plan.root_type,
    ));
    source.push_str(&format!(
        "example : proofMeshAuditFrozenContract := @{}\nend\n\n",
        plan.target
    ));
    source.push_str(&format!(
        r#"open Lean Elab Command in
run_cmd do
  let env ← getEnv
  let target := ``{}
  let some (ConstantInfo.thmInfo _) := env.find? target
    | throwError "audit failed: target {{target}} is not a theorem"
  let axioms ← collectAxioms target
  let allowed : Array Name := #[``propext, ``Classical.choice, ``Quot.sound]
  for ax in axioms do
    unless allowed.contains ax do
      throwError "audit failed: disallowed axiom {{ax}}"
  let sorted := (axioms.map (·.toString)).qsort (· < ·)
  let quoted := sorted.toList.map (fun s => "\"" ++ s ++ "\"")
  IO.println ("PM_MULTI_MERGE_AUDIT_OK {{\"target\":\"" ++ target.toString ++ "\",\"axioms\":[" ++ String.intercalate "," quoted ++ "]}}")
"#,
        plan.target
    ));

    RenderedLeanFile::new(
        format!("{TASK_PACKAGE_NAME}/Audit.lean"),
        format!("{TASK_PACKAGE_NAME}.Audit"),
        source,
    )
}

/// Renders a standalone `lakefile.toml` for public verification / Lake builds.
pub fn render_lakefile_toml(plan: &MultiFileTaskPlan, mathlib_rev: Option<&str>) -> String {
    let mut out = format!(
        "name = \"{TASK_PACKAGE_NAME}\"\n\
         version = \"0.1.0\"\n\
         moreLeanArgs = [\"-DautoImplicit=false\"]\n\n\
         [[lean_lib]]\n\
         name = \"{TASK_PACKAGE_NAME}\"\n"
    );
    if plan
        .allowed_imports
        .iter()
        .any(|m| m == "Mathlib" || m.starts_with("Mathlib."))
    {
        if let Some(rev) = mathlib_rev.filter(|s| !s.trim().is_empty()) {
            out.push_str(&format!(
                "\n[[require]]\nname = \"mathlib\"\ngit = \"https://github.com/leanprover-community/mathlib4\"\nrev = \"{rev}\"\n"
            ));
        }
    }
    out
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
mod tests {
    use super::*;

    fn sample_header() -> MultiMergeExportHeader {
        MultiMergeExportHeader {
            format_version: MULTI_FILE_FORMAT_VERSION,
            task_id: "L-demo-mf".into(),
            merge_version: 3,
            module_name: "Conjectures.Demo.Multi".into(),
            frozen_statement: "theorem demo_root (n : Nat) : n = n".into(),
            imports: vec!["Init".into()],
            allowed_imports: vec!["Init".into(), "Mathlib".into()],
            shared_prelude: "def sharedId (x : Nat) : Nat := x".into(),
        }
    }

    #[test]
    fn multi_file_renders_isolated_modules_and_deterministic_manifest() {
        let header = sample_header();
        let plan = MultiFileTaskPlan::from_header(&header).unwrap();
        let topo = vec![
            MultiMergeTopologyNode {
                id: "root".into(),
                seq: 1,
                root: true,
                statement: header.frozen_statement.clone(),
                imports: vec![],
                deps: vec![],
                children: vec!["leaf_a".into()],
                decomposed: true,
                has_body: true,
            },
            MultiMergeTopologyNode {
                id: "leaf_a".into(),
                seq: 2,
                root: false,
                statement: "∀ n : Nat, n = n".into(),
                imports: vec!["Init".into()],
                deps: vec![],
                children: vec![],
                decomposed: false,
                has_body: true,
            },
        ];
        let validated = validate_and_order_topology(&topo, &header.frozen_statement).unwrap();
        assert_eq!(validated.order, vec![1, 0]);
        assert_eq!(validated.root_seq, 1);

        let shared = render_shared_module(&plan).unwrap().unwrap();
        assert_eq!(shared.rel_path, "ProofMeshTask/Shared.lean");
        assert!(shared.content.contains("namespace ProofMesh.Shared"));

        let leaf_node = MultiMergeExportNode {
            id: "leaf_a".into(),
            seq: 2,
            root: false,
            statement: "∀ n : Nat, n = n".into(),
            imports: vec!["Init".into()],
            deps: vec![],
            children: vec![],
            body: Some("by intro n; rfl".into()),
            helpers: "@[simp] lemma aux_rfl (k : Nat) : k = k := rfl".into(),
            decomposed: false,
        };
        let root_node = MultiMergeExportNode {
            id: "root".into(),
            seq: 1,
            root: true,
            statement: header.frozen_statement.clone(),
            imports: vec![],
            deps: vec![],
            children: vec!["leaf_a".into()],
            body: Some("by intro n; exact leaf_a n".into()),
            helpers: String::new(),
            decomposed: true,
        };

        let leaf_file = render_node_module(&plan, &leaf_node, &validated.seq_by_id).unwrap();
        assert_eq!(leaf_file.rel_path, "ProofMeshTask/Node_n2.lean");
        assert!(leaf_file.content.contains("@[local simp]"));
        assert!(leaf_file.content.contains("import ProofMeshTask.Shared"));

        let root_node_file = render_node_module(&plan, &root_node, &validated.seq_by_id).unwrap();
        assert!(root_node_file
            .content
            .contains("import ProofMeshTask.Node_n2"));
        assert!(root_node_file
            .content
            .contains("let leaf_a := @ProofMesh.Node_n2.goal"));

        let root_file =
            render_root_module(&plan, validated.root_seq, &validated.root_statement).unwrap();
        assert!(root_file
            .content
            .contains("theorem demo_root : (∀ (n : Nat), (n = n)) :="));
        assert!(root_file
            .content
            .contains("example : proofMeshRootFrozenContract := @demo_root"));

        let audit_file = render_audit_module(&plan).unwrap();
        assert!(audit_file.content.contains("collectAxioms target"));
        assert!(audit_file.content.contains("PM_MULTI_MERGE_AUDIT_OK"));

        // Order-independent manifest digest.
        let mut b1 = MultiFileManifestBuilder::new(plan.clone());
        b1.push_auxiliary(&shared);
        b1.push_node("leaf_a", 2, &leaf_file);
        b1.push_node("root", 1, &root_node_file);
        b1.push_auxiliary(&root_file);
        b1.push_auxiliary(&audit_file);
        let m1 = b1.finish();

        let mut b2 = MultiFileManifestBuilder::new(plan);
        b2.push_auxiliary(&audit_file);
        b2.push_node("root", 1, &root_node_file);
        b2.push_auxiliary(&root_file);
        b2.push_node("leaf_a", 2, &leaf_file);
        b2.push_auxiliary(&shared);
        let m2 = b2.finish();

        assert_eq!(m1.manifest_sha256, m2.manifest_sha256);
        assert_eq!(m1.node_count, 2);
        assert_eq!(m1.files.len(), 5);
    }

    #[test]
    fn topology_rejects_cycles_unreachable_and_reserved_package_import() {
        let mut bad_header = sample_header();
        bad_header.imports.push("ProofMeshTask.Evil".into());
        assert!(MultiFileTaskPlan::from_header(&bad_header).is_err());

        let cyc = vec![MultiMergeTopologyNode {
            id: "root".into(),
            seq: 1,
            root: true,
            statement: "True".into(),
            imports: vec![],
            deps: vec!["root".into()],
            children: vec![],
            decomposed: false,
            has_body: true,
        }];
        assert!(validate_and_order_topology(&cyc, "True").is_err());
    }

    #[test]
    fn multi_file_guard_allows_legacy_private_helpers_and_blocks_meta_exec() {
        let header = sample_header();
        let plan = MultiFileTaskPlan::from_header(&header).unwrap();
        let mut seq_by_id = BTreeMap::new();
        seq_by_id.insert("leaf".into(), 2);

        let private_ok = MultiMergeExportNode {
            id: "leaf".into(),
            seq: 2,
            root: false,
            statement: "True".into(),
            imports: vec!["Init".into()],
            deps: vec![],
            children: vec![],
            body: Some("by exact helper".into()),
            helpers: "private lemma helper : True := trivial".into(),
            decomposed: false,
        };
        let rendered = render_node_module(&plan, &private_ok, &seq_by_id).unwrap();
        assert!(rendered.content.contains("private lemma helper"));

        for forbidden in [
            "run_cmd pure ()",
            "run_tac pure ()",
            "run_elab pure ()",
            "def x := by_elab pure ()",
            "builtin_initialize pure ()",
            "initialize pure ()",
            "elab \"foo\" : term => pure ()",
            "macro \"foo\" : term => `(0)",
            "macro_rules | `(0) => `(0)",
            "syntax \"foo\" : term",
            "def x := IO.FS.readFile \"/etc/passwd\"",
            "def x := System.FilePath.mk \"/tmp\"",
            "def x := Lean.Meta.whnf",
            "def x := BaseIO.toIO",
            "def x := include_str \"/etc/hosts\"",
            "#eval 1 + 1",
            "#print axioms True",
            "def x := `(term| 1)",
            "def x := $(foo)",
            "import Evil",
            "unsafe def bad : Nat := 0",
            "export Nat (succ)",
            "end",
            "def proofMeshAuditFrozenContract := True",
            "lemma nul : True := trivial\0",
            "lemma bidi\u{202e} : True := trivial",
        ] {
            let mut bad = private_ok.clone();
            bad.helpers = forbidden.into();
            assert!(
                render_node_module(&plan, &bad, &seq_by_id).is_err(),
                "expected multi-file guard to reject {forbidden:?}"
            );
        }
    }
}
