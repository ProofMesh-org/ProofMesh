//! Pure Lean 4 leaf obligation assembly for `ProofMesh-Verifier` (#985).
//!
//! Enforces strict compatibility with `pm-executor`'s import header guard,
//! `scope::resolve` layout rules, frozen signature matcher, and `pm-draft-server`
//! Mathlib-only constraints:
//! - Server-side allowlists only (never grants prover- or author-supplied imports).
//! - v4 `leaf_proof` deliveries anchor both frozen statement and import allowlist
//!   to authoritative `pm_work_items.spec` (never author-submitted `content`).
//! - `ProofMesh.Node_<id>` namespaces always declare `theorem goal`; named
//!   root theorems without dependencies emit inside bare `section ... end` with
//!   `proofMeshRootFrozenContract` so `pm-executor::scope::resolve` accepts them.
//! - Rejects `private` / `mutual` / `protected` / `export` / non-local `instance`
//!   in helpers and normalizes `@[simp]` -> `@[local simp]` across all fragments.

use crate::mcp::skeleton::{check_scoped_fragment, validate_module_names, visible_lean_source};
use pm_domain::{
    ChildNodeSpec, DecompositionVerificationContext, DomainError, LeafDependencyStatement,
    LeafVerificationContext,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Assembled Lean 4 source file, frozen theorem signature, effective imports,
/// server-authorized allowed imports, and SHA-256 digest bound to
/// `Request.content_sha256`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledLeanLeaf {
    pub source: String,
    pub signature: String,
    pub effective_imports: BTreeSet<String>,
    pub allowed_imports: BTreeSet<String>,
    pub content_sha256: String,
}

/// Parsed `theorem <name> <binders> : <return_type>` declaration.
struct ParsedTheorem<'a> {
    name: &'a str,
    binders: &'a str,
    return_type: &'a str,
}

fn indent_lines(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn proposition_term(statement: &str) -> String {
    if statement.contains('\n') || statement.contains(":=") {
        format!("(\n{}\n)", indent_lines(statement, "  "))
    } else {
        format!("({statement})")
    }
}

fn sanitize_node_namespace(node_id: &str) -> String {
    let mut out = String::with_capacity(node_id.len());
    for ch in node_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('n');
    }
    out
}

fn is_lean_reserved_binder(name: &str) -> bool {
    matches!(
        name,
        "theorem"
            | "lemma"
            | "def"
            | "abbrev"
            | "axiom"
            | "example"
            | "section"
            | "namespace"
            | "end"
            | "open"
            | "import"
            | "where"
            | "by"
            | "fun"
            | "let"
            | "have"
            | "match"
            | "with"
            | "in"
            | "if"
            | "then"
            | "else"
            | "forall"
            | "Prop"
            | "Type"
            | "Sort"
            | "private"
            | "protected"
            | "mutual"
            | "instance"
            | "local"
            | "scoped"
            | "noncomputable"
            | "goal"
    )
}

fn sanitize_lean_binder(raw: &str, used: &mut BTreeSet<String>) -> String {
    let mut candidate = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            candidate.push(ch);
        } else {
            candidate.push('_');
        }
    }
    if candidate.is_empty()
        || !candidate
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || is_lean_reserved_binder(&candidate)
    {
        candidate = format!("dep_{candidate}");
    }
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let mut suffix = 2usize;
    loop {
        let next = format!("{candidate}_{suffix}");
        if used.insert(next.clone()) {
            return next;
        }
        suffix += 1;
    }
}

fn is_valid_lean_declaration_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\''))
        })
}

/// Depth-aware parser for `theorem <name> [binders...] : <return_type>`,
/// matching `pm-executor::verification::frozen_type_expr`.
fn parse_theorem_statement(stmt: &str) -> Option<ParsedTheorem<'_>> {
    let rest = stmt.strip_prefix("theorem ")?;
    let name = rest.split_whitespace().next()?;
    if !is_valid_lean_declaration_name(name) {
        return None;
    }
    let after_name = rest.strip_prefix(name)?.trim_start();
    let mut depth = 0usize;
    let mut colon_pos = None;
    for (idx, ch) in after_name.char_indices() {
        match ch {
            '(' | '[' | '{' | '⦃' => depth += 1,
            ')' | ']' | '}' | '⦄' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && !after_name[idx..].starts_with(":=") => {
                colon_pos = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let idx = colon_pos?;
    let binders = after_name[..idx].trim();
    let return_type = after_name[idx + 1..].trim();
    if return_type.is_empty() {
        return None;
    }
    Some(ParsedTheorem {
        name,
        binders,
        return_type,
    })
}

impl ParsedTheorem<'_> {
    fn type_expr(&self) -> String {
        if self.binders.is_empty() {
            proposition_term(self.return_type)
        } else {
            format!(
                "(∀ {}, {})",
                self.binders,
                proposition_term(self.return_type)
            )
        }
    }
}

/// Masks Lean comments to spaces and normalizes CRLF so the emitted signature
/// matches `pm-executor::guard::mask_comments` verbatim.
fn normalize_statement(raw: &str, label: &str) -> Result<String, DomainError> {
    let lf = raw.replace("\r\n", "\n");
    let visible = visible_lean_source(&lf)
        .map_err(|_| DomainError::BadRequest(format!("{label} has unbalanced Lean comments")))?;
    let trimmed = visible.trim();
    if trimmed.is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{label} must not be empty"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Downgrades global `@[simp]` to `@[local simp]` inside isolated sub-lemma
/// blocks, matching `proofmesh/guard.py::normalize_sublemma_hygiene`.
pub fn normalize_sublemma_hygiene(code: &str) -> String {
    code.replace("@[simp]", "@[local simp]")
}

/// Mirrors `pm-executor/src/scope.rs` fragment restrictions up front so
/// unsupported helper modifiers return `400 BadRequest` instead of causing
/// repeated `EnvFault`/`InfraFault` retries on the external worker.
fn check_executor_safe_fragment(code: &str, label: &str) -> Result<(), DomainError> {
    if code.trim().is_empty() {
        return Ok(());
    }
    let visible = visible_lean_source(code)
        .map_err(|_| DomainError::BadRequest(format!("{label} has unbalanced Lean comments")))?;
    for line in visible.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = trimmed
            .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '.'))
            .filter(|s| !s.is_empty())
            .collect();
        let allowed_instance_head =
            if tokens.first() == Some(&"local") && tokens.get(1) == Some(&"instance") {
                Some(1)
            } else if matches!(
                (tokens.first(), tokens.get(1), tokens.get(2)),
                (Some(&"local"), Some(&"noncomputable"), Some(&"instance"))
                    | (Some(&"noncomputable"), Some(&"local"), Some(&"instance"))
            ) {
                Some(2)
            } else {
                None
            };
        for (idx, &word) in tokens.iter().enumerate() {
            match word {
                "private" | "mutual" | "protected" | "export" => {
                    return Err(DomainError::BadRequest(format!(
                        "{label} cannot use `{word}` under external Lean verification"
                    )));
                }
                "scoped" if !(idx > 0 && tokens[idx - 1] == "open") => {
                    return Err(DomainError::BadRequest(format!(
                        "{label} only allows `open scoped`, not standalone `scoped`"
                    )));
                }
                "instance" if allowed_instance_head != Some(idx) => {
                    return Err(DomainError::BadRequest(format!(
                        "{label} only allows `local instance`, not global `instance`"
                    )));
                }
                w if w.starts_with("proofMeshExecutorExpectedType") => {
                    return Err(DomainError::BadRequest(format!(
                        "{label} uses reserved executor identifier `{w}`"
                    )));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn has_wildcard_sort(visible: &str) -> bool {
    visible.contains("Type*")
        || visible.contains("Sort*")
        || visible.contains("Type _")
        || visible.contains("Sort _")
}

fn frozen_contract(name: &str, expression: &str) -> String {
    let visible = visible_lean_source(expression).unwrap_or_default();
    if has_wildcard_sort(&visible) {
        format!(
            "private abbrev {name} (witness : (\n{}\n) → True := fun _ => True.intro) : Prop :=\n  (fun {{p : Prop}} (_ : p → True) => p) witness\n",
            indent_lines(expression, "  ")
        )
    } else {
        format!(
            "private abbrev {name} : Prop :=\n{}\n",
            indent_lines(expression, "  ")
        )
    }
}

fn import_header(imports: &BTreeSet<String>) -> String {
    let mut out = String::new();
    for module in imports {
        out.push_str("import ");
        out.push_str(module);
        out.push('\n');
    }
    out
}

/// Matches `pm-executor::guard::base_import`.
fn is_executor_base_import(name: &str) -> bool {
    matches!(name, "Mathlib" | "Main" | "Statements")
        || ["Mathlib.", "Lib.", "New."]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn validate_imports_against_allowlist(
    effective_imports: &BTreeSet<String>,
    allowed_imports: &BTreeSet<String>,
) -> Result<(), DomainError> {
    for module in effective_imports {
        let listed = allowed_imports.contains(module)
            || (allowed_imports.contains("ResearchSupport.GRH")
                && module.starts_with("ResearchSupport.GRHSource."));
        if !is_executor_base_import(module) && !listed {
            return Err(DomainError::BadRequest(format!(
                "import {module} is not allowed"
            )));
        }
    }
    Ok(())
}

/// Returns true when every effective import is compatible with the volunteer
/// `pm-draft-server` image, which pins `allowed_imports: ["Mathlib"]`.
/// Note: `pm-executor::guard::base_import` does NOT include `Init` or `Std`,
/// so explicit `import Init` / `import Std` must NOT route to `pm-draft-server`.
pub fn is_mathlib_only_imports(imports: &BTreeSet<String>) -> bool {
    imports
        .iter()
        .all(|name| name == "Mathlib" || name.starts_with("Mathlib."))
}

/// Assembles a standalone Lean 4 leaf verification file for an MCP
/// `submit_proof` / `verify_draft` request.
pub fn assemble_leaf_obligation(
    ctx: &LeafVerificationContext,
    proof_body: &str,
    helpers: &str,
    submitted_imports: Option<&[String]>,
) -> Result<AssembledLeanLeaf, DomainError> {
    check_scoped_fragment(proof_body, "proof_body", false)?;
    check_scoped_fragment(helpers, "helpers", true)?;
    check_executor_safe_fragment(helpers, "helpers")?;
    if !ctx.shared_prelude.trim().is_empty() {
        check_scoped_fragment(&ctx.shared_prelude, "shared_prelude", true)?;
        check_executor_safe_fragment(&ctx.shared_prelude, "shared_prelude")?;
    }

    // Build authoritative server-side allowlist strictly from DB state
    // (never trusting prover-submitted `submitted_imports`).
    let mut raw_allowed = Vec::new();
    raw_allowed.extend(ctx.allowed_imports.iter().cloned());
    raw_allowed.extend(ctx.task_imports.iter().cloned());
    raw_allowed.extend(ctx.node_imports.iter().cloned());
    for dep in &ctx.deps {
        raw_allowed.extend(dep.imports.iter().cloned());
    }
    let mut allowed_imports: BTreeSet<String> =
        validate_module_names(&raw_allowed)?.into_iter().collect();
    if allowed_imports.is_empty() {
        allowed_imports.insert("Mathlib".into());
    }

    let base_imports: Vec<String> = match submitted_imports {
        Some(list) => list.to_vec(),
        None if !ctx.node_imports.is_empty() => ctx.node_imports.clone(),
        None => ctx.task_imports.clone(),
    };
    let mut raw_effective = base_imports;
    for dep in &ctx.deps {
        raw_effective.extend(dep.imports.iter().cloned());
    }
    let effective_imports: BTreeSet<String> =
        validate_module_names(&raw_effective)?.into_iter().collect();
    validate_imports_against_allowlist(&effective_imports, &allowed_imports)?;

    let mut source = import_header(&effective_imports);
    if !ctx.shared_prelude.trim().is_empty() {
        let clean_prelude = normalize_sublemma_hygiene(&ctx.shared_prelude);
        source.push_str("section\nnamespace ProofMesh.Shared\n");
        source.push_str(&clean_prelude);
        if !clean_prelude.ends_with('\n') {
            source.push('\n');
        }
        source.push_str("end ProofMesh.Shared\nend\n");
    }

    let normalized_stmt = normalize_statement(&ctx.statement, "node statement")?;
    let parsed_theorem =
        if normalized_stmt.starts_with("theorem ") {
            Some(parse_theorem_statement(&normalized_stmt).ok_or_else(|| {
                DomainError::BadRequest("invalid theorem statement syntax".into())
            })?)
        } else {
            None
        };

    // `pm-executor::scope::resolve` accepts `theorem goal` inside
    // `namespace ProofMesh.Node_*` and accepts any named `theorem <name>`
    // inside a bare `section ... end` (without namespace).
    let use_root_section =
        ctx.deps.is_empty() && parsed_theorem.as_ref().is_some_and(|t| t.name != "goal");

    let ns = format!("ProofMesh.Node_{}", sanitize_node_namespace(&ctx.node_id));
    if use_root_section {
        source.push_str("section\n");
    } else {
        source.push_str("section\nnamespace ");
        source.push_str(&ns);
        source.push('\n');
    }

    let mut seen_dep_ids = BTreeSet::new();
    let mut used_binders = BTreeSet::new();
    let mut dep_entries: Vec<(String, String)> = Vec::with_capacity(ctx.deps.len());
    for dep in &ctx.deps {
        if !seen_dep_ids.insert(dep.node_id.as_str()) {
            return Err(DomainError::BadRequest(
                "duplicate dependency hypothesis name".into(),
            ));
        }
        let dep_stmt = normalize_statement(&dep.statement, "dependency statement")?;
        let dep_type = if dep_stmt.starts_with("theorem ") {
            parse_theorem_statement(&dep_stmt)
                .ok_or_else(|| {
                    DomainError::BadRequest("invalid dependency theorem statement".into())
                })?
                .type_expr()
        } else {
            proposition_term(&dep_stmt)
        };
        let binder = sanitize_lean_binder(&dep.node_id, &mut used_binders);
        source.push_str("example : Prop := ");
        source.push_str(&dep_type);
        source.push('\n');
        dep_entries.push((binder, dep_type));
    }

    let (theorem_name, signature, explicit_prop_type) = if use_root_section {
        let parsed = parsed_theorem.as_ref().expect("checked above");
        (
            parsed.name.to_owned(),
            normalized_stmt.clone(),
            parsed.type_expr(),
        )
    } else if ctx.deps.is_empty() {
        if let Some(parsed) = &parsed_theorem {
            // `theorem goal ...` inside `ProofMesh.Node_*`
            (
                parsed.name.to_owned(),
                normalized_stmt.clone(),
                parsed.type_expr(),
            )
        } else {
            let target = if normalized_stmt.contains('\n') || normalized_stmt.contains(":=") {
                proposition_term(&normalized_stmt)
            } else {
                normalized_stmt.clone()
            };
            (
                "goal".to_owned(),
                format!("theorem goal : {target}"),
                proposition_term(&normalized_stmt),
            )
        }
    } else {
        let mut binders = String::new();
        for (binder, dep_type) in &dep_entries {
            binders.push_str(&format!(" ({binder} : {dep_type})"));
        }
        let target_type = match &parsed_theorem {
            Some(parsed) => parsed.type_expr(),
            None if normalized_stmt.contains('\n') || normalized_stmt.contains(":=") => {
                proposition_term(&normalized_stmt)
            }
            None => normalized_stmt.clone(),
        };
        let prop_term = match &parsed_theorem {
            Some(parsed) => parsed.type_expr(),
            None => proposition_term(&normalized_stmt),
        };
        (
            "goal".to_owned(),
            format!("theorem goal{binders} : {target_type}"),
            prop_term,
        )
    };

    let has_helpers = !helpers.trim().is_empty();
    let contract_name = if use_root_section {
        "proofMeshRootFrozenContract"
    } else {
        "proofMeshFrozenType"
    };
    if has_helpers {
        let mut contract_parts: Vec<String> = dep_entries.into_iter().map(|(_, ty)| ty).collect();
        contract_parts.push(explicit_prop_type);
        let contract = contract_parts.join(" → ");
        source.push_str(&frozen_contract(contract_name, &contract));
        source.push_str("section ProofMeshHelpers\n");
        let clean_helpers = normalize_sublemma_hygiene(helpers);
        source.push_str(&clean_helpers);
        if !clean_helpers.ends_with('\n') {
            source.push('\n');
        }
    }

    source.push_str(&signature);
    source.push_str(" :=\n");
    let clean_body = normalize_sublemma_hygiene(proof_body);
    source.push_str(&indent_lines(&clean_body, "  "));
    if !source.ends_with('\n') {
        source.push('\n');
    }

    if has_helpers {
        source.push_str("end ProofMeshHelpers\nexample : ");
        source.push_str(contract_name);
        source.push_str(" := @");
        source.push_str(&theorem_name);
        source.push('\n');
    }

    if use_root_section {
        source.push_str("end\n");
    } else {
        source.push_str("end ");
        source.push_str(&ns);
        source.push_str("\nend\n");
    }

    let content_sha256 = hex::encode(Sha256::digest(source.as_bytes()));
    Ok(AssembledLeanLeaf {
        source,
        signature,
        effective_imports,
        allowed_imports,
        content_sha256,
    })
}

fn is_valid_glue_child_binder(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !is_lean_reserved_binder(name)
}

/// Assembles a standalone Lean 4 decomposition glue verification file for an
/// MCP `submit_skeleton` / `submit_refinement` (`decompose_node`) request.
///
/// Binds parent `depends_on` prerequisites, referenced `shared_child_ids`,
/// and newly proposed `children` as `Prop` hypotheses before the parent
/// theorem statement so the trusted external verifier checks that the glue
/// proves the parent strictly from those hypotheses without `sorry`.
pub fn assemble_glue_obligation(
    ctx: &DecompositionVerificationContext,
    children: &[ChildNodeSpec],
    glue_proof: &str,
    glue_helpers: &str,
    submitted_imports: Option<&[String]>,
) -> Result<AssembledLeanLeaf, DomainError> {
    if children.is_empty() && ctx.shared_children.is_empty() {
        return Err(DomainError::BadRequest(
            "decomposition requires at least one child or shared child".into(),
        ));
    }

    // Build authoritative server-side allowlist strictly from DB state
    // (never expanding it from caller-submitted `submitted_imports` or
    // `children[*].imports`).
    let mut raw_allowed = Vec::new();
    raw_allowed.extend(ctx.leaf.allowed_imports.iter().cloned());
    raw_allowed.extend(ctx.leaf.task_imports.iter().cloned());
    raw_allowed.extend(ctx.leaf.node_imports.iter().cloned());
    for dep in &ctx.leaf.deps {
        raw_allowed.extend(dep.imports.iter().cloned());
    }
    for shared in &ctx.shared_children {
        raw_allowed.extend(shared.imports.iter().cloned());
    }
    let mut allowed_imports: BTreeSet<String> =
        validate_module_names(&raw_allowed)?.into_iter().collect();
    if allowed_imports.is_empty() {
        allowed_imports.insert("Mathlib".into());
    }

    // Inherit parent/task imports, then union explicit caller imports and
    // child/shared/dependency imports, validating everything against the
    // server-side allowlist.
    let mut raw_effective: Vec<String> = if !ctx.leaf.node_imports.is_empty() {
        ctx.leaf.node_imports.clone()
    } else {
        ctx.leaf.task_imports.clone()
    };
    if let Some(extra) = submitted_imports {
        raw_effective.extend(extra.iter().cloned());
    }
    for dep in &ctx.leaf.deps {
        raw_effective.extend(dep.imports.iter().cloned());
    }
    for shared in &ctx.shared_children {
        raw_effective.extend(shared.imports.iter().cloned());
    }

    let mut glue_deps: Vec<LeafDependencyStatement> =
        Vec::with_capacity(ctx.leaf.deps.len() + ctx.shared_children.len() + children.len());
    let mut seen_existing = BTreeSet::new();
    for dep in &ctx.leaf.deps {
        if seen_existing.insert(dep.node_id.clone()) {
            glue_deps.push(dep.clone());
        }
    }
    // A node may legally be both a parent prerequisite and a shared child; bind
    // it once in first-seen order without duplicating the Lean binder.
    for shared in &ctx.shared_children {
        if seen_existing.insert(shared.node_id.clone()) {
            glue_deps.push(shared.clone());
        }
    }

    let mut seen_children = BTreeSet::new();
    for child in children {
        if !is_valid_glue_child_binder(&child.node_id) {
            return Err(DomainError::BadRequest(format!(
                "child node_id {:?} must be a non-reserved Lean identifier (ASCII letters, digits, underscore)",
                child.node_id
            )));
        }
        if child.node_id == ctx.leaf.node_id
            || seen_existing.contains(&child.node_id)
            || !seen_children.insert(child.node_id.clone())
        {
            return Err(DomainError::Conflict("duplicate or shadowed child".into()));
        }
        check_scoped_fragment(&child.statement, "child statement", false)?;
        let child_imports: BTreeSet<String> =
            validate_module_names(&child.imports)?.into_iter().collect();
        validate_imports_against_allowlist(&child_imports, &allowed_imports)?;
        raw_effective.extend(child_imports);
        glue_deps.push(LeafDependencyStatement {
            node_id: child.node_id.clone(),
            statement: child.statement.clone(),
            // Keep child imports empty here so `assemble_leaf_obligation`
            // derives `allowed_imports` strictly from DB state.
            imports: Vec::new(),
        });
    }

    let effective_imports: BTreeSet<String> =
        validate_module_names(&raw_effective)?.into_iter().collect();
    validate_imports_against_allowlist(&effective_imports, &allowed_imports)?;
    let effective_list: Vec<String> = effective_imports.iter().cloned().collect();

    let mut glue_ctx = ctx.leaf.clone();
    glue_ctx.deps = glue_deps;
    assemble_leaf_obligation(&glue_ctx, glue_proof, glue_helpers, Some(&effective_list))
}

fn spec_string_array(spec: &Value, key: &str) -> Vec<String> {
    spec.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Assembles a Lean 4 verification file from a v4 project `leaf_proof` delivery,
/// strictly anchoring BOTH the frozen theorem statement and the import allowlist
/// to authoritative `pm_work_items.spec` (NEVER trusting author-submitted
/// `frozen_statement` or author-expanded `allowed_imports`).
///
/// Returns `Ok(None)` when the delivery is not an executable `leaf_proof` or
/// the work item's `spec` does not declare a frozen Lean statement.
pub fn assemble_v4_lean_delivery(
    work_id: &str,
    delivery_kind: &str,
    work_spec: &Value,
    content: &str,
) -> Result<Option<AssembledLeanLeaf>, DomainError> {
    if delivery_kind != "leaf_proof" {
        return Ok(None);
    }
    let Some(authoritative_raw) = work_spec
        .get("frozen_statement")
        .or_else(|| work_spec.get("statement"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let Value::Object(map) = serde_json::from_str::<Value>(content).map_err(|_| {
        DomainError::BadRequest("v4 leaf_proof delivery must be a JSON object".into())
    })?
    else {
        return Ok(None);
    };

    let authoritative_stmt = normalize_statement(authoritative_raw, "work spec statement")?;

    // If the delivery echoes `frozen_statement`, require exact match against
    // the authoritative work spec (reject forged statements fail-closed).
    if let Some(claimed_raw) = map
        .get("frozen_statement")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let claimed = normalize_statement(claimed_raw, "delivery frozen_statement")?;
        if claimed != authoritative_stmt {
            return Err(DomainError::BadRequest(
                "delivery frozen_statement does not match work spec".into(),
            ));
        }
    }

    let Some(proof_body) = map
        .get("proof_body")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(None);
    };
    let helpers = map.get("helpers").and_then(Value::as_str).unwrap_or("");

    // Authoritative allowlist comes ONLY from `work_spec` (never author `content`).
    let mut raw_allowed = spec_string_array(work_spec, "allowed_imports");
    raw_allowed.extend(spec_string_array(work_spec, "imports"));
    let allowed_imports = validate_module_names(&raw_allowed)?;

    let submitted_imports: Option<Vec<String>> =
        map.get("imports").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    let spec_imports = spec_string_array(work_spec, "imports");
    let shared_prelude = work_spec
        .get("shared_prelude")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let ctx = LeafVerificationContext {
        node_id: work_id.to_owned(),
        task_id: String::new(),
        node_version: 1,
        lease_epoch: 1,
        status: "LEASED".into(),
        claimed_by: None,
        lease_expires_at: None,
        max_verify_attempts: None,
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: authoritative_stmt,
        node_imports: spec_imports.clone(),
        task_imports: spec_imports,
        allowed_imports,
        shared_prelude,
        module_name: String::new(),
        backend: "lean".into(),
        deps: vec![],
    };

    assemble_leaf_obligation(&ctx, proof_body, helpers, submitted_imports.as_deref()).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::LeafDependencyStatement;
    use serde_json::json;

    #[test]
    fn assembles_isolated_leaf_with_deps_helpers_sanitized_binders_and_hygiene() {
        let ctx = LeafVerificationContext {
            node_id: "node-leaf-1".into(),
            task_id: "task-1".into(),
            node_version: 2,
            lease_epoch: 3,
            status: "LEASED".into(),
            claimed_by: Some("Ada:1".into()),
            lease_expires_at: Some(2000.0),
            max_verify_attempts: None,
            verify_attempts_used: 0,
            session_deadline_at: None,
            statement: "2 + 2 = 4".into(),
            node_imports: vec!["Mathlib".into()],
            task_imports: vec!["Init".into()],
            allowed_imports: vec!["Init".into(), "Mathlib".into()],
            shared_prelude: "@[simp] lemma pmShared : 4 = 4 := rfl".into(),
            module_name: "Demo".into(),
            backend: "lean".into(),
            deps: vec![LeafDependencyStatement {
                node_id: "dep-leaf:1".into(),
                statement: "1 + 1 = 2".into(),
                imports: vec!["Std".into()],
            }],
        };

        let assembled = assemble_leaf_obligation(
            &ctx,
            "by exact rfl",
            "@[simp] lemma aux : True := trivial",
            None,
        )
        .unwrap();
        assert!(assembled.source.starts_with("import Mathlib\nimport Std\n"));
        assert!(assembled.allowed_imports.contains("Std"));
        assert!(assembled.source.contains("namespace ProofMesh.Shared\n"));
        assert!(assembled
            .source
            .contains("@[local simp] lemma pmShared : 4 = 4 := rfl"));
        assert!(assembled
            .source
            .contains("namespace ProofMesh.Node_node_leaf_1\n"));
        assert!(assembled.source.contains("example : Prop := (1 + 1 = 2)\n"));
        assert!(assembled
            .source
            .contains("private abbrev proofMeshFrozenType : Prop :="));
        assert!(assembled.source.contains("@[local simp] lemma aux"));
        assert!(!assembled.source.contains("@[simp]"));
        assert_eq!(
            assembled.signature,
            "theorem goal (dep_leaf_1 : (1 + 1 = 2)) : 2 + 2 = 4"
        );
        assert!(assembled
            .source
            .contains("example : proofMeshFrozenType := @goal\n"));
        assert_eq!(
            assembled.content_sha256,
            hex::encode(Sha256::digest(assembled.source.as_bytes()))
        );
    }

    #[test]
    fn rejects_unapproved_submitted_imports_and_executor_unsafe_helper_modifiers() {
        let ctx = LeafVerificationContext {
            node_id: "n-1".into(),
            task_id: "t-1".into(),
            statement: "True".into(),
            node_imports: vec!["Mathlib".into()],
            task_imports: vec!["Mathlib".into()],
            allowed_imports: vec![],
            backend: "lean".into(),
            ..Default::default()
        };

        // Prover cannot inject unapproved imports when task.allowed_imports is empty.
        assert!(assemble_leaf_obligation(
            &ctx,
            "by trivial",
            "",
            Some(&["CustomSecret.Mod".into()]),
        )
        .is_err());

        // `private`, `mutual`, `protected`, global `instance` rejected before dispatch.
        for bad_helper in [
            "private lemma aux : True := trivial",
            "mutual\ndef a : Nat := 0\nend",
            "protected lemma aux : True := trivial",
            "instance : Inhabited Unit := ⟨()⟩",
        ] {
            assert!(
                assemble_leaf_obligation(&ctx, "by trivial", bad_helper, None).is_err(),
                "expected rejection for helper: {bad_helper}"
            );
        }
        // `local instance` and `open scoped` inside ProofMeshHelpers are permitted.
        assert!(assemble_leaf_obligation(
            &ctx,
            "by trivial",
            "open scoped BigOperators\nlocal instance : Inhabited Unit := ⟨()⟩",
            None,
        )
        .is_ok());
    }

    #[test]
    fn named_root_theorem_with_binders_uses_root_section_and_valid_contract() {
        let ctx = LeafVerificationContext {
            node_id: "root-1".into(),
            task_id: "t-1".into(),
            statement: "theorem sample_gap_1 (n : Nat) (h : n = n) : n + 0 = n".into(),
            node_imports: vec!["Mathlib".into()],
            task_imports: vec!["Mathlib".into()],
            backend: "lean".into(),
            ..Default::default()
        };
        let assembled =
            assemble_leaf_obligation(&ctx, "by simp", "lemma h1 : True := trivial", None).unwrap();
        assert!(!assembled.source.contains("namespace ProofMesh.Node_"));
        assert!(assembled
            .source
            .contains("private abbrev proofMeshRootFrozenContract : Prop :=\n  (∀ (n : Nat) (h : n = n), (n + 0 = n))"));
        assert_eq!(
            assembled.signature,
            "theorem sample_gap_1 (n : Nat) (h : n = n) : n + 0 = n"
        );
        assert!(assembled
            .source
            .contains("example : proofMeshRootFrozenContract := @sample_gap_1\n"));
    }

    #[test]
    fn v4_leaf_proof_anchors_statement_and_imports_to_work_spec() {
        let spec = json!({
            "frozen_statement": "theorem sample_gap_1 : (1000 : Nat) % 2 = 0",
            "imports": ["Init"],
            "allowed_imports": ["Init"]
        });
        let valid = r#"{"frozen_statement":"theorem sample_gap_1 : (1000 : Nat) % 2 = 0","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide"}"#;
        let assembled = assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, valid)
            .unwrap()
            .expect("valid leaf_proof should assemble");
        assert_eq!(
            assembled.signature,
            "theorem sample_gap_1 : (1000 : Nat) % 2 = 0"
        );
        assert!(assembled.allowed_imports.contains("Init"));
        assert!(!assembled.source.contains("namespace ProofMesh.Node_"));

        // Author forging an easier theorem statement MUST be rejected.
        let forged_stmt = r#"{"frozen_statement":"theorem fake : True","imports":["Init"],"kind":"leaf_proof","proof_body":"by trivial"}"#;
        assert!(assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, forged_stmt).is_err());

        // Author smuggling an unapproved import MUST be rejected.
        let forged_imp = r#"{"frozen_statement":"theorem sample_gap_1 : (1000 : Nat) % 2 = 0","imports":["Init","EvilMod"],"kind":"leaf_proof","proof_body":"by decide"}"#;
        assert!(assemble_v4_lean_delivery("w-1", "leaf_proof", &spec, forged_imp).is_err());

        // Work spec without a frozen statement fails closed to None.
        assert_eq!(
            assemble_v4_lean_delivery("w-1", "leaf_proof", &json!({}), valid).unwrap(),
            None
        );

        // Non-leaf delivery kinds skip cleanly.
        assert_eq!(
            assemble_v4_lean_delivery("w-1", "decomposition", &spec, valid).unwrap(),
            None
        );
    }

    #[test]
    fn mathlib_only_filter_matches_pm_draft_server_allowlist() {
        assert!(is_mathlib_only_imports(&BTreeSet::new()));
        assert!(is_mathlib_only_imports(&BTreeSet::from([
            "Mathlib".into(),
            "Mathlib.Data.Nat.Prime".into()
        ])));
        // `pm-draft-server` pins `allowed_imports: ["Mathlib"]`; `Init` and `Std`
        // are NOT in `pm-executor::guard::base_import` and must NOT route there.
        assert!(!is_mathlib_only_imports(&BTreeSet::from(["Init".into()])));
        assert!(!is_mathlib_only_imports(&BTreeSet::from(["Std".into()])));
        assert!(!is_mathlib_only_imports(&BTreeSet::from([
            "Mathlib".into(),
            "ResearchSupport.Defs".into()
        ])));
    }

    #[test]
    fn assembles_glue_obligation_with_deps_shared_children_and_holes() {
        let ctx = DecompositionVerificationContext {
            leaf: LeafVerificationContext {
                node_id: "root_node".into(),
                task_id: "task-1".into(),
                statement: "theorem target (n : Nat) : n + 0 = n".into(),
                node_imports: vec!["Mathlib".into()],
                task_imports: vec!["Mathlib".into()],
                allowed_imports: vec!["Mathlib".into()],
                backend: "lean".into(),
                deps: vec![LeafDependencyStatement {
                    node_id: "dep_a".into(),
                    statement: "True".into(),
                    imports: vec![],
                }],
                ..Default::default()
            },
            shared_children: vec![
                // Duplicate of parent dep_a must be bound only once.
                LeafDependencyStatement {
                    node_id: "dep_a".into(),
                    statement: "True".into(),
                    imports: vec![],
                },
                LeafDependencyStatement {
                    node_id: "shared_b".into(),
                    statement: "∀ n : Nat, n + 0 = n".into(),
                    imports: vec![],
                },
            ],
        };
        let children = vec![ChildNodeSpec {
            node_id: "micro_1234567890abcdef_1".into(),
            statement: "∀ n : Nat, n = n".into(),
            imports: vec![],
            ..Default::default()
        }];
        let assembled = assemble_glue_obligation(
            &ctx,
            &children,
            "by\n  have _ := micro_1234567890abcdef_1\n  exact shared_b",
            "",
            None,
        )
        .unwrap();
        assert!(assembled.source.starts_with("import Mathlib\n"));
        assert!(assembled.effective_imports.contains("Mathlib"));
        assert_eq!(
            assembled.signature,
            "theorem goal (dep_a : (True)) (shared_b : (∀ n : Nat, n + 0 = n)) (micro_1234567890abcdef_1 : (∀ n : Nat, n = n)) : (∀ (n : Nat), (n + 0 = n))"
        );

        // Reject invalid Lean identifier in child_specs.
        let bad_id = vec![ChildNodeSpec {
            node_id: "bad-child".into(),
            statement: "True".into(),
            ..Default::default()
        }];
        assert!(assemble_glue_obligation(&ctx, &bad_id, "by trivial", "", None).is_err());

        // Reject shadowed child colliding with existing dep.
        let shadowed = vec![ChildNodeSpec {
            node_id: "dep_a".into(),
            statement: "True".into(),
            ..Default::default()
        }];
        assert!(assemble_glue_obligation(&ctx, &shadowed, "by trivial", "", None).is_err());

        // Reject unapproved child import (never expands allowlist).
        let evil_child = vec![ChildNodeSpec {
            node_id: "child_ok".into(),
            statement: "True".into(),
            imports: vec!["Secret.Backdoor".into()],
            ..Default::default()
        }];
        assert!(assemble_glue_obligation(&ctx, &evil_child, "by trivial", "", None).is_err());
    }
}
