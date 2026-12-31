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

mod glue;
mod leaf;
mod merge;
pub mod multi_file;
mod v4_glue;
mod v4_leaf;

use crate::mcp::skeleton::{
    check_child_statement_attributes, check_multi_file_fragment, check_scoped_fragment,
    mask_lean_comments_and_strings, validate_module_names, visible_lean_source,
};
use pm_domain::{
    ChildNodeSpec, DecompositionVerificationContext, DomainError, LeafDependencyStatement,
    LeafVerificationContext,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub use glue::assemble_glue_obligation;
pub use leaf::assemble_leaf_obligation;
pub use merge::{
    assemble_closure, assemble_task, can_promote_single_file_assembly_error, MERGED_PROOF_TOO_LARGE,
};
pub use v4_glue::assemble_v4_glue_delivery;
pub(super) use v4_leaf::assemble_frozen_leaf;
pub use v4_leaf::assemble_v4_lean_delivery;

pub(crate) use pm_domain::MAX_TASK_SOURCE_BYTES as MAX_MERGED_SOURCE_BYTES;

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

pub(super) fn normalize_lean_binder_base(raw: &str) -> String {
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
    candidate
}

fn sanitize_lean_binder(raw: &str, used: &mut BTreeSet<String>) -> String {
    let candidate = normalize_lean_binder_base(raw);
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

/// Converts a frozen child statement to the proposition type used by both a
/// standalone helper theorem and an inline `have` binding.
pub(super) fn glue_child_proposition_type(statement: &str) -> Result<String, DomainError> {
    let normalized = normalize_statement(statement, "child statement")?;
    if normalized.starts_with("theorem ") {
        let parsed = parse_theorem_statement(&normalized)
            .ok_or_else(|| DomainError::BadRequest("invalid theorem statement syntax".into()))?;
        Ok(parsed.type_expr())
    } else {
        Ok(proposition_term(&normalized))
    }
}

// Glue with hypotheses proves the entire forall. A standalone named leaf
// already has the theorem binders in scope, so specialize that same proof.
pub(super) fn specialize_glue(
    ctx: &LeafVerificationContext,
    body: &mut String,
) -> Result<(), DomainError> {
    if ctx.deps.is_empty() {
        let statement = normalize_statement(&ctx.statement, "node statement")?;
        if let Some(parsed) = parse_theorem_statement(&statement).filter(|p| !p.binders.is_empty())
        {
            *body = format!(
                "by\n  apply (show {} from\n{}\n  ) <;> assumption",
                parsed.type_expr(),
                indent_lines(body, "    ")
            );
        }
    }
    Ok(())
}

/// Masks Lean comments to spaces and normalizes CRLF so the emitted signature
/// matches `pm-executor::guard::mask_comments` verbatim.
pub(super) fn normalize_statement(raw: &str, label: &str) -> Result<String, DomainError> {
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

// Keep the authoritative statement lookup identical for v4 leaf and glue deliveries.
// In particular, a present but empty frozen_statement does not fall back to statement.
fn authoritative_v4_statement(work_spec: &Value) -> Option<&str> {
    work_spec
        .get("frozen_statement")
        .or_else(|| work_spec.get("statement"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// The optional delivery echo is checked against the normalized authoritative statement.
fn check_v4_statement(
    authoritative_raw: &str,
    fields: &serde_json::Map<String, Value>,
) -> Result<String, DomainError> {
    let authoritative_stmt = normalize_statement(authoritative_raw, "work spec statement")?;
    if let Some(claimed_raw) = fields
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
    Ok(authoritative_stmt)
}

/// Downgrades global `@[simp]` to `@[local simp]` inside isolated sub-lemma
/// blocks, matching `proofmesh/guard.py::normalize_sublemma_hygiene`.
pub fn normalize_sublemma_hygiene(code: &str) -> String {
    code.replace("@[simp]", "@[local simp]")
}

fn has_wildcard_sort(visible: &str) -> bool {
    visible.contains("Type*")
        || visible.contains("Sort*")
        || visible.contains("Type _")
        || visible.contains("Sort _")
}

fn frozen_contract_with_visibility(name: &str, expression: &str, is_private: bool) -> String {
    let vis = if is_private { "private " } else { "" };
    let visible = mask_lean_comments_and_strings(expression).unwrap_or_default();
    if has_wildcard_sort(&visible) {
        format!(
            "{vis}abbrev {name} (witness : (\n{}\n) → True := fun _ => True.intro) : Prop :=\n  (fun {{p : Prop}} (_ : p → True) => p) witness\n",
            indent_lines(expression, "  ")
        )
    } else {
        format!(
            "{vis}abbrev {name} : Prop :=\n{}\n",
            indent_lines(expression, "  ")
        )
    }
}

fn frozen_contract(name: &str, expression: &str) -> String {
    frozen_contract_with_visibility(name, expression, true)
}

pub(super) fn public_frozen_contract(name: &str, expression: &str) -> String {
    frozen_contract_with_visibility(name, expression, false)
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

/// Strict explicit import allowlist matching `pm-executor::guard::import_permitted`
/// (`DEC-05` Option A: zero unconditional `Mathlib`/`Main`/`Statements`/`Lib.*`/`New.*`
/// exemptions when omitted from `allowed`).
fn import_permitted(name: &str, allowed: &BTreeSet<String>) -> bool {
    allowed.contains(name)
        || (allowed.contains("Mathlib") && name.starts_with("Mathlib."))
        || ((allowed.contains("Main") || allowed.contains("Statements"))
            && (name.starts_with("Lib.") || name.starts_with("New.")))
        || (allowed.contains("ResearchSupport.GRH")
            && name.starts_with("ResearchSupport.GRHSource."))
}

pub(super) fn validate_imports_against_allowlist(
    effective_imports: &BTreeSet<String>,
    allowed_imports: &BTreeSet<String>,
) -> Result<(), DomainError> {
    for module in effective_imports {
        if !import_permitted(module, allowed_imports) {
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

/// Resolve both sets identically for leaf assembly and the planner's node preview.
pub(super) fn leaf_imports(
    ctx: &LeafVerificationContext,
    submitted_imports: Option<&[String]>,
) -> Result<(BTreeSet<String>, BTreeSet<String>), DomainError> {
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

    Ok((effective_imports, allowed_imports))
}

pub(super) fn spec_string_array(spec: &Value, key: &str) -> Vec<String> {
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

#[cfg(test)]
mod tests;
