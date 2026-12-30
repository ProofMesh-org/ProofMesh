//! Advisory leaf imports. Token recognition cannot prove elaboration (in particular,
//! simp sets and instances depend on imports). Only an explicitly requested draft
//! may try Init, and that draft still goes through normal assembly and verification.
use super::assembly::{
    assemble_leaf_obligation_for_channel, glue_child_proposition_type, leaf_imports,
    validate_imports_against_allowlist, AssembledLeanLeaf,
};
use super::McpProofDispatchInput;
use crate::mcp::skeleton::{
    mask_lean_comments_and_strings, validate_module_names, visible_token_texts,
};
use pm_domain::{
    DomainError, LeafDependencyStatement, LeafVerificationContext, NodeSummaryRecord, TaskRecord,
};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Serialize)]
pub(crate) struct ImportHint {
    broad_mathlib_root: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_imports: Option<Vec<String>>,
    hint: &'static str,
}

impl ImportHint {
    fn narrowed() -> Self {
        Self {
            broad_mathlib_root: false,
            suggested_imports: Some(vec![]),
            hint: "Draft used implicit Init only. Check the result before passing imports: [] on a new submission. No automatic retry.",
        }
    }
}

const PRIME: &str = "Mathlib.Data.Nat.Prime.Basic";

// Positive vocabulary only. In particular, a qualified identifier is a single
// token, and neither unknown syntax nor lexer errors are evidence for Init.
fn scan(fragment: &str, required: &mut BTreeSet<&'static str>) -> Option<()> {
    let masked = mask_lean_comments_and_strings(fragment).ok()?;
    for token in visible_token_texts(&masked) {
        let module = match token {
            "Nat.Prime" | "Nat.prime_two" => PRIME,
            "ring" => "Mathlib.Tactic.Ring",
            "linarith" => "Mathlib.Tactic.Linarith",
            "norm_num" => "Mathlib.Tactic.NormNum",
            "by" | "exact" | "trivial" | "rfl" | "simp" | "only" | "omega" | "decide" | "intro"
            | "intros" | "apply" | "rw" | "fun" | "True" | "True.intro" | "False" | "Nat"
            | "Int" | "String" | "Bool" | "true" | "false" | "Nat.add_comm" | "Nat.add_zero"
            | "Nat.zero_add" | "Nat.succ" | "(" | ")" | "[" | "]" | "{" | "}" | ":" | "," | "="
            | "+" | "-" | "*" | "<" | ">" | "≤" | "≥" | ";" | "∀" | "→" | "∧" | "∨" | "↔" | "≠"
            | "\"" | "'" | "a" | "b" | "c" | "h" | "i" | "j" | "k" | "m" | "n" | "x" | "y"
            | "z" => continue,
            _ if token.bytes().all(|b| b.is_ascii_digit()) => continue,
            _ => return None,
        };
        required.insert(module);
    }
    Some(())
}

fn candidate(
    effective: &BTreeSet<String>,
    allowed: &BTreeSet<String>,
    ctx: &LeafVerificationContext,
    helpers: &str,
    proof_body: &str,
) -> Option<Vec<String>> {
    let mut required = BTreeSet::new();
    let mut remaining = 32 * 1024_usize;
    // Match the assembler's theorem parser. A declaration name is not a
    // reference. Analyze all binders and the return type, including dependencies.
    for statement in
        std::iter::once(&ctx.statement).chain(ctx.deps.iter().map(|dep| &dep.statement))
    {
        remaining = remaining.checked_sub(statement.len())?;
        scan(&glue_child_proposition_type(statement).ok()?, &mut required)?;
    }
    // Bound additional tokenization. Scan separately so a line comment at the
    // end of one fragment cannot hide the next fragment.
    for fragment in [ctx.shared_prelude.as_str(), helpers, proof_body] {
        remaining = remaining.checked_sub(fragment.len())?;
        scan(fragment, &mut required)?;
    }
    let mut proposed = effective.clone();
    proposed.remove("Mathlib");
    for module in required {
        // Permission alone isn't evidence that the module is in the task.
        if !proposed.contains(module)
            && !ctx
                .task_imports
                .iter()
                .chain(&ctx.node_imports)
                .any(|m| m == module)
        {
            return None;
        }
        proposed.insert(module.to_owned());
    }
    if proposed.len() > 8 || proposed.iter().any(|m| m.len() > 256) {
        return None;
    }
    validate_imports_against_allowlist(&proposed, allowed).ok()?;
    validate_module_names(&proposed.into_iter().collect::<Vec<_>>()).ok()
}

/// The context supplies the statement, prelude, dependency statements/imports
/// and actual task/node modules separately from server permissions.
fn analyze_effective_imports(
    effective_imports: &BTreeSet<String>,
    allowed_imports: &BTreeSet<String>,
    ctx: &LeafVerificationContext,
    helpers: &str,
    proof_body: &str,
) -> Option<ImportHint> {
    if !effective_imports.contains("Mathlib") {
        return None;
    }
    let dependency_root = ctx
        .deps
        .iter()
        .any(|dep| dep.imports.iter().any(|m| m == "Mathlib"));
    let suggested_imports = if dependency_root {
        None
    } else {
        candidate(effective_imports, allowed_imports, ctx, helpers, proof_body)
    };
    let hint = if dependency_root {
        "A dependency requires the Mathlib root. Submission imports cannot remove it. Review the dependency first."
    } else if suggested_imports.is_some() {
        "The Mathlib root can add ~3–4s per cold check. Try suggested_imports as imports in a draft first. [] uses implicit Init."
    } else {
        "The Mathlib root can add ~3–4s per cold check. Test precise Mathlib.* imports in a draft if you know the required modules."
    };
    Some(ImportHint {
        broad_mathlib_root: true,
        suggested_imports,
        hint,
    })
}

pub(super) fn assemble_with_hint(
    ctx: &LeafVerificationContext,
    input: &McpProofDispatchInput,
    auto_narrow_init: bool,
) -> Result<(AssembledLeanLeaf, Option<ImportHint>), DomainError> {
    // Always validate the original request first, including the server allowlist.
    let assembled = assemble_leaf_obligation_for_channel(
        ctx,
        &input.proof_body,
        &input.helpers,
        input.imports.as_deref(),
        input.verifier_channel,
    )?;
    let hint = analyze_effective_imports(
        &assembled.effective_imports,
        &assembled.allowed_imports,
        ctx,
        &input.helpers,
        &input.proof_body,
    );
    if auto_narrow_init
        && input.operation == "verify_draft"
        && input.imports.is_none()
        && ctx.deps.is_empty()
        && ctx.shared_prelude.trim().is_empty()
        && input.helpers.trim().is_empty()
        && hint.as_ref().and_then(|h| h.suggested_imports.as_deref()) == Some(&[])
    {
        let narrow = assemble_leaf_obligation_for_channel(
            ctx,
            &input.proof_body,
            &input.helpers,
            Some(&[]),
            input.verifier_channel,
        )?;
        return Ok((narrow, Some(ImportHint::narrowed())));
    }
    Ok((assembled, hint))
}

pub(crate) fn node_hint(
    task: &TaskRecord,
    node: &NodeSummaryRecord,
    nodes: &[NodeSummaryRecord],
) -> Option<ImportHint> {
    if task.backend != "lean"
        || node.has_active_shared_children
        || nodes.iter().any(|child| {
            child.status != "PRUNED" && child.parent_node_id.as_ref() == Some(&node.node_id)
        })
    {
        return None;
    }
    let deps = node
        .depends_on
        .iter()
        .map(|id| {
            let dep = nodes.iter().find(|n| &n.node_id == id)?;
            Some(LeafDependencyStatement {
                node_id: id.clone(),
                imports: dep.imports.clone(),
                statement: dep.statement.clone(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let ctx = LeafVerificationContext {
        statement: node.statement.clone(),
        shared_prelude: task.shared_prelude.clone(),
        task_imports: task.imports.clone(),
        node_imports: node.imports.clone(),
        allowed_imports: task.allowed_imports.clone(),
        deps,
        ..Default::default()
    };
    let (effective, allowed) = leaf_imports(&ctx, None).ok()?;
    analyze_effective_imports(&effective, &allowed, &ctx, "", "")
}

#[cfg(test)]
mod tests;
