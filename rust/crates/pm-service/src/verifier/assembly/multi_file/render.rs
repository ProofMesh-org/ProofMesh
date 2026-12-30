use super::super::{
    check_multi_file_fragment, import_header, indent_lines, normalize_statement,
    normalize_sublemma_hygiene, parse_theorem_statement, proposition_term, public_frozen_contract,
    sanitize_lean_binder, validate_imports_against_allowlist, validate_module_names, ParsedTheorem,
};
use super::{
    check_no_reserved_package_import, invalid, MultiFileTaskPlan, RenderedLeanFile,
    TASK_PACKAGE_NAME,
};
use crate::metrics::ImportProfile;
use pm_domain::{DomainError, MultiMergeExportNode};
use std::collections::{BTreeMap, BTreeSet};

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

/// Renders `ProofMeshTask/Contract.lean` in total isolation from every
/// prover-authored `Node_n*` module. Imports ONLY `plan.task_imports` (and
/// `ProofMeshTask.Shared` when present) so no downstream node can alter the
/// elaboration of the frozen root proposition via typeclass instances,
/// notations, coercions, or namespace shadowing.
pub fn render_contract_module(plan: &MultiFileTaskPlan) -> Result<RenderedLeanFile, DomainError> {
    let mut source = import_header(&plan.task_imports);
    if plan.has_shared() {
        source.push_str(&format!("import {TASK_PACKAGE_NAME}.Shared\n"));
    }
    source.push_str("\nsection\nnamespace ProofMesh.Contract\n");
    source.push_str(&public_frozen_contract(
        "proofMeshFrozenContract",
        &plan.root_type,
    ));
    source.push_str("end ProofMesh.Contract\nend\n");

    RenderedLeanFile::new(
        format!("{TASK_PACKAGE_NAME}/Contract.lean"),
        format!("{TASK_PACKAGE_NAME}.Contract"),
        source,
    )
}

/// Renders `ProofMeshTask/Root.lean`, exposing the exact frozen root theorem
/// and checking it against the isolated `ProofMeshTask.Contract` definition.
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
    source.push_str(&format!("import {TASK_PACKAGE_NAME}.Contract\n"));
    source.push_str(&format!("import {}\n\n", node_module_name(root_seq)));
    source.push_str(&format!(
        "section\n{signature} :=\n  @ProofMesh.Node_n{root_seq}.{}\nend\n\nexample : _root_.ProofMesh.Contract.proofMeshFrozenContract := @_root_.{}\n",
        plan.local_name, plan.target
    ));

    RenderedLeanFile::new(
        format!("{TASK_PACKAGE_NAME}/Root.lean"),
        format!("{TASK_PACKAGE_NAME}.Root"),
        source,
    )
}

/// Renders `ProofMeshTask/Audit.lean`, verifying at Lean kernel elaboration time
/// that the exported target is a real non-unsafe theorem directly matching the
/// isolated `ProofMeshTask.Contract` proposition (with no coercion wrapper) and
/// only standard axioms `{propext, Classical.choice, Quot.sound}`.
pub fn render_audit_module(plan: &MultiFileTaskPlan) -> Result<RenderedLeanFile, DomainError> {
    let mut source = String::from("import Lean\n");
    source.push_str(&import_header(&plan.task_imports));
    if plan.has_shared() {
        source.push_str(&format!("import {TASK_PACKAGE_NAME}.Shared\n"));
    }
    source.push_str(&format!("import {TASK_PACKAGE_NAME}.Contract\n"));
    source.push_str(&format!("import {TASK_PACKAGE_NAME}.Root\n\n"));
    source.push_str(&format!(
        "section\nnamespace ProofMesh.Audit\ntheorem proofMeshAuditCheckedTarget :\n    _root_.ProofMesh.Contract.proofMeshFrozenContract :=\n  @_root_.{}\nend ProofMesh.Audit\nend\n\n",
        plan.target
    ));
    source.push_str(&format!(
        r#"open Lean Elab Command in
run_cmd do
  let env ← getEnv
  let target := ``_root_.{}
  let some (ConstantInfo.thmInfo _) := env.find? target
    | throwError "audit failed: target {{target}} is not a theorem"
  let contract := ``_root_.ProofMesh.Contract.proofMeshFrozenContract
  let some (ConstantInfo.defnInfo _) := env.find? contract
    | throwError "audit failed: missing frozen contract {{contract}}"
  let checked := ``_root_.ProofMesh.Audit.proofMeshAuditCheckedTarget
  let some (ConstantInfo.thmInfo checkedInfo) := env.find? checked
    | throwError "audit failed: missing checked target {{checked}}"
  match checkedInfo.type.consumeMData.getAppFn with
  | Expr.const typeFn _ =>
    if typeFn != contract then
      throwError "audit failed: checked target type does not match frozen contract {{contract}}"
  | _ =>
    throwError "audit failed: checked target type is not frozen contract {{contract}}"
  match checkedInfo.value.consumeMData with
  | Expr.const fnName _ =>
    if fnName != target then
      throwError "audit failed: contract check did not directly reference {{target}}"
  | _ =>
    throwError "audit failed: contract check proof term is not a direct reference to {{target}}"
  let targetAxioms ← collectAxioms target
  let checkedAxioms ← collectAxioms checked
  let mut axioms : Array Name := #[]
  for ax in targetAxioms ++ checkedAxioms do
    if !axioms.contains ax then
      axioms := axioms.push ax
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
