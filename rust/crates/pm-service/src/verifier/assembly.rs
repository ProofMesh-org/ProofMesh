//! Pure Lean 4 leaf obligation assembly for `ProofMesh-Verifier` (#985).
//!
//! Aligns with the original `proofmesh/merger.py::obligation(...)` isolation
//! contract: deduped sorted imports, `ProofMesh.Shared` prelude,
//! `ProofMesh.Node_<id>` namespace, closed dependency checks, `ProofMeshHelpers`
//! with `proofMeshFrozenType`, and `@[simp]` -> `@[local simp]` hygiene.

use crate::mcp::skeleton::{check_scoped_fragment, validate_module_names, visible_lean_source};
use pm_domain::{DomainError, LeafVerificationContext};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Assembled Lean 4 source file, frozen theorem signature, allowed imports,
/// and SHA-256 digest bound to `Request.content_sha256`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledLeanLeaf {
    pub source: String,
    pub signature: String,
    pub allowed_imports: BTreeSet<String>,
    pub content_sha256: String,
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

/// Returns true when every effective import is compatible with the volunteer
/// `pm-draft-server` image (which pins `allowed_imports: ["Mathlib"]`).
pub fn is_mathlib_only_imports(imports: &BTreeSet<String>) -> bool {
    imports.iter().all(|name| {
        name == "Mathlib"
            || name.starts_with("Mathlib.")
            || name == "Init"
            || name.starts_with("Init.")
            || name == "Std"
            || name.starts_with("Std.")
    })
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
    if !ctx.shared_prelude.trim().is_empty() {
        check_scoped_fragment(&ctx.shared_prelude, "shared_prelude", true)?;
    }

    let base_imports: Vec<String> = match submitted_imports {
        Some(list) => list.to_vec(),
        None if !ctx.node_imports.is_empty() => ctx.node_imports.clone(),
        None => ctx.task_imports.clone(),
    };
    let mut raw_imports = base_imports;
    for dep in &ctx.deps {
        raw_imports.extend(dep.imports.iter().cloned());
    }
    let effective_imports: BTreeSet<String> =
        validate_module_names(&raw_imports)?.into_iter().collect();

    let mut allowed_imports: BTreeSet<String> = if ctx.allowed_imports.is_empty() {
        effective_imports.clone()
    } else {
        ctx.allowed_imports.iter().cloned().collect()
    };
    for base in &ctx.task_imports {
        allowed_imports.insert(base.clone());
    }
    if allowed_imports.is_empty() {
        allowed_imports.insert("Mathlib".into());
    }

    let mut source = import_header(&effective_imports);
    if !ctx.shared_prelude.trim().is_empty() {
        source.push_str("section\nnamespace ProofMesh.Shared\n");
        source.push_str(&ctx.shared_prelude);
        if !ctx.shared_prelude.ends_with('\n') {
            source.push('\n');
        }
        source.push_str("end ProofMesh.Shared\nend\n");
    }

    let ns = format!("ProofMesh.Node_{}", sanitize_node_namespace(&ctx.node_id));
    source.push_str("section\nnamespace ");
    source.push_str(&ns);
    source.push('\n');

    let mut seen_deps = BTreeSet::new();
    for dep in &ctx.deps {
        if !seen_deps.insert(dep.node_id.as_str()) {
            return Err(DomainError::BadRequest(
                "duplicate dependency hypothesis name".into(),
            ));
        }
        source.push_str("example : Prop := ");
        source.push_str(&proposition_term(&dep.statement));
        source.push('\n');
    }

    let trimmed_stmt = ctx.statement.trim();
    let (theorem_name, signature, explicit_statement_prop) =
        if ctx.deps.is_empty() && trimmed_stmt.starts_with("theorem ") {
            let name = trimmed_stmt
                .strip_prefix("theorem ")
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or("goal")
                .to_string();
            let prop = trimmed_stmt
                .split_once(':')
                .map(|(_, rhs)| rhs.trim())
                .unwrap_or(trimmed_stmt)
                .to_string();
            (name, trimmed_stmt.to_string(), prop)
        } else {
            let mut binders = String::new();
            for dep in &ctx.deps {
                binders.push_str(&format!(
                    " ({} : {})",
                    dep.node_id,
                    proposition_term(&dep.statement)
                ));
            }
            let target = if trimmed_stmt.contains('\n') || trimmed_stmt.contains(":=") {
                proposition_term(trimmed_stmt)
            } else {
                trimmed_stmt.to_string()
            };
            (
                "goal".to_string(),
                format!("theorem goal{binders} : {target}"),
                trimmed_stmt.to_string(),
            )
        };

    let has_helpers = !helpers.trim().is_empty();
    if has_helpers {
        let mut contract_parts: Vec<String> = ctx
            .deps
            .iter()
            .map(|dep| proposition_term(&dep.statement))
            .collect();
        contract_parts.push(proposition_term(&explicit_statement_prop));
        let contract = contract_parts.join(" → ");
        source.push_str(&frozen_contract("proofMeshFrozenType", &contract));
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
        source.push_str("end ProofMeshHelpers\nexample : proofMeshFrozenType := @");
        source.push_str(&theorem_name);
        source.push('\n');
    }

    source.push_str("end ");
    source.push_str(&ns);
    source.push_str("\nend\n");

    let content_sha256 = hex::encode(Sha256::digest(source.as_bytes()));
    Ok(AssembledLeanLeaf {
        source,
        signature,
        allowed_imports,
        content_sha256,
    })
}

/// Assembles a Lean 4 verification file from a v4 project delivery (`leaf_proof`
/// JSON produced by `ProofMesh-Bench-Lean4`, or a raw Lean file containing a
/// `theorem ... :=` declaration). Returns `Ok(None)` when the delivery content
/// is not an executable leaf Lean proof (e.g., planning-only decompositions).
pub fn assemble_v4_lean_delivery(
    delivery_kind: &str,
    content: &str,
) -> Result<Option<AssembledLeanLeaf>, DomainError> {
    if delivery_kind != "leaf_proof" {
        return Ok(None);
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(content) {
        let Some(frozen_statement) = map
            .get("frozen_statement")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let Some(proof_body) = map
            .get("proof_body")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(None);
        };
        let helpers = map.get("helpers").and_then(Value::as_str).unwrap_or("");
        let raw_imports: Vec<String> = map
            .get("imports")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let imports: BTreeSet<String> = validate_module_names(&raw_imports)?.into_iter().collect();
        check_scoped_fragment(proof_body, "proof_body", false)?;
        check_scoped_fragment(helpers, "helpers", true)?;

        let signature = if frozen_statement.starts_with("theorem ") {
            frozen_statement.to_string()
        } else {
            format!("theorem goal : {frozen_statement}")
        };
        let mut source = import_header(&imports);
        if !helpers.trim().is_empty() {
            source.push_str(&normalize_sublemma_hygiene(helpers));
            if !source.ends_with('\n') {
                source.push('\n');
            }
        }
        source.push_str(&signature);
        source.push_str(" :=\n");
        source.push_str(&indent_lines(&normalize_sublemma_hygiene(proof_body), "  "));
        if !source.ends_with('\n') {
            source.push('\n');
        }
        let mut allowed_imports = imports;
        if allowed_imports.is_empty() {
            allowed_imports.insert("Init".into());
        }
        let content_sha256 = hex::encode(Sha256::digest(source.as_bytes()));
        return Ok(Some(AssembledLeanLeaf {
            source,
            signature,
            allowed_imports,
            content_sha256,
        }));
    }

    // Fallback: raw Lean file containing an explicit theorem declaration.
    let sig = content
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("theorem ") && line.contains(":="))
        .and_then(|line| line.split_once(":=").map(|(lhs, _)| lhs.trim().to_string()));
    let Some(signature) = sig else {
        return Ok(None);
    };
    let mut allowed_imports = BTreeSet::new();
    for line in content.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("import ") {
            for token in rest.split_whitespace() {
                allowed_imports.insert(token.to_string());
            }
        }
    }
    let content_sha256 = hex::encode(Sha256::digest(content.as_bytes()));
    Ok(Some(AssembledLeanLeaf {
        source: content.to_string(),
        signature,
        allowed_imports,
        content_sha256,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::LeafDependencyStatement;

    #[test]
    fn assembles_isolated_leaf_with_deps_helpers_and_hygiene() {
        let ctx = LeafVerificationContext {
            node_id: "node-leaf-1".into(),
            task_id: "task-1".into(),
            node_version: 2,
            lease_epoch: 3,
            status: "LEASED".into(),
            claimed_by: Some("Ada:1".into()),
            lease_expires_at: Some(2000.0),
            statement: "2 + 2 = 4".into(),
            node_imports: vec!["Mathlib".into()],
            task_imports: vec!["Init".into()],
            allowed_imports: vec!["Init".into(), "Mathlib".into()],
            shared_prelude: "def pmShared : Nat := 4".into(),
            module_name: "Demo".into(),
            backend: "lean".into(),
            deps: vec![LeafDependencyStatement {
                node_id: "dep_a".into(),
                statement: "1 + 1 = 2".into(),
                imports: vec!["Std".into()],
            }],
        };

        let assembled = assemble_leaf_obligation(
            &ctx,
            "by exact rfl",
            "@[simp] private lemma aux : True := trivial",
            None,
        )
        .unwrap();
        assert!(assembled.source.starts_with("import Mathlib\nimport Std\n"));
        assert!(assembled.source.contains("namespace ProofMesh.Shared\n"));
        assert!(assembled
            .source
            .contains("namespace ProofMesh.Node_node_leaf_1\n"));
        assert!(assembled.source.contains("example : Prop := (1 + 1 = 2)\n"));
        assert!(assembled
            .source
            .contains("private abbrev proofMeshFrozenType : Prop :="));
        assert!(assembled.source.contains("@[local simp] private lemma aux"));
        assert!(!assembled.source.contains("@[simp]"));
        assert_eq!(
            assembled.signature,
            "theorem goal (dep_a : (1 + 1 = 2)) : 2 + 2 = 4"
        );
        assert!(assembled
            .source
            .contains("example : proofMeshFrozenType := @goal\n"));
        assert_eq!(
            assembled.content_sha256,
            hex::encode(Sha256::digest(assembled.source.as_bytes()))
        );
        assert!(is_mathlib_only_imports(&assembled.allowed_imports));
    }

    #[test]
    fn assembles_v4_leaf_proof_json_delivery() {
        let content = r#"{"frozen_statement":"theorem sample_gap_1 : (1000 : Nat) % 2 = 0","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide","source":null,"verification_status":"unverified","work_version":1}"#;
        let assembled = assemble_v4_lean_delivery("leaf_proof", content)
            .unwrap()
            .expect("leaf_proof should assemble");
        assert_eq!(
            assembled.signature,
            "theorem sample_gap_1 : (1000 : Nat) % 2 = 0"
        );
        assert!(assembled.source.contains("import Init\n"));
        assert!(assembled
            .source
            .contains("theorem sample_gap_1 : (1000 : Nat) % 2 = 0 :=\n  by decide\n"));
        assert_eq!(
            assemble_v4_lean_delivery("decomposition", content).unwrap(),
            None
        );
    }

    #[test]
    fn mathlib_only_filter_rejects_custom_extension_modules() {
        assert!(is_mathlib_only_imports(&BTreeSet::from([
            "Init".into(),
            "Mathlib.Data.Nat.Prime".into()
        ])));
        assert!(!is_mathlib_only_imports(&BTreeSet::from([
            "Mathlib".into(),
            "ResearchSupport.Defs".into()
        ])));
    }
}
