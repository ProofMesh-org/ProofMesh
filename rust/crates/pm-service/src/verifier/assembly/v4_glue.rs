//! v4 `decomposition` (`lean4:l1-glue`) assembly submodule (`C-032`).
//!
//! Strictly anchors BOTH the parent theorem statement and the import allowlist
//! to authoritative `pm_work_items.spec` (never trusting author-submitted
//! `frozen_statement` or author-expanded `allowed_imports`).

use super::{assemble_glue_obligation, normalize_statement, spec_string_array, AssembledLeanLeaf};
use crate::mcp::skeleton::validate_module_names;
use pm_domain::{
    ChildNodeSpec, DecompositionVerificationContext, DomainError, LeafVerificationContext,
};
use serde_json::Value;

fn parse_string_list(
    value: Option<&Value>,
    label: &str,
) -> Result<Option<Vec<String>>, DomainError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let Some(items) = raw.as_array() else {
        return Err(DomainError::BadRequest(format!(
            "{label} must be an array of strings"
        )));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(DomainError::BadRequest(format!(
                "{label} entries must be strings"
            )));
        };
        out.push(s.to_owned());
    }
    Ok(Some(out))
}

fn parse_children(raw: &Value) -> Result<Vec<ChildNodeSpec>, DomainError> {
    let Some(items) = raw.as_array() else {
        return Err(DomainError::BadRequest(
            "v4 decomposition children must be a JSON array".into(),
        ));
    };
    if items.is_empty() || items.len() > 64 {
        return Err(DomainError::BadRequest(
            "v4 decomposition requires 1..=64 children".into(),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(DomainError::BadRequest(
                "v4 decomposition child entry must be a JSON object".into(),
            ));
        };
        let Some(node_id) = obj
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(DomainError::BadRequest(
                "v4 decomposition child requires non-empty node_id".into(),
            ));
        };
        let Some(statement) = obj
            .get("statement")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(DomainError::BadRequest(
                "v4 decomposition child requires non-empty statement".into(),
            ));
        };
        let imports = parse_string_list(obj.get("imports"), "child imports")?.unwrap_or_default();
        out.push(ChildNodeSpec {
            node_id: node_id.to_owned(),
            statement: statement.to_owned(),
            imports,
            ..Default::default()
        });
    }
    Ok(out)
}

/// Resolve the planning draft's `glue` as `glue_proof` without rewriting the
/// delivery bytes. Compare before filtering so an invalid field cannot be
/// silently replaced by the other spelling.
fn delivery_glue_proof(
    fields: &serde_json::Map<String, Value>,
) -> Result<Option<&str>, DomainError> {
    let proof = match (fields.get("glue_proof"), fields.get("glue")) {
        (Some(proof), Some(glue)) if proof != glue => {
            return Err(DomainError::BadRequest(
                "v4 decomposition glue_proof and glue must match".into(),
            ));
        }
        (Some(proof), _) | (None, Some(proof)) => proof,
        (None, None) => return Ok(None),
    };
    Ok(proof.as_str().filter(|s| !s.trim().is_empty()))
}

/// Assemble a Lean 4 glue obligation for a v4 project `decomposition` delivery
/// (`lean4:l1-glue`), anchoring parent `frozen_statement`/`statement` and
/// `allowed_imports`/`imports` strictly from `work_spec`.
///
/// Returns `Ok(None)` when `delivery_kind != "decomposition"` or `work_spec`
/// lacks an authoritative parent theorem statement or required glue fields.
pub fn assemble_v4_glue_delivery(
    work_id: &str,
    delivery_kind: &str,
    work_spec: &Value,
    content: &str,
) -> Result<Option<AssembledLeanLeaf>, DomainError> {
    if delivery_kind != "decomposition" {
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
        DomainError::BadRequest("v4 decomposition delivery must be a JSON object".into())
    })?
    else {
        return Ok(None);
    };

    let authoritative_stmt = normalize_statement(authoritative_raw, "work spec statement")?;

    // Reject forged parent statements fail-closed if echoed in delivery content.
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

    let Some(glue_proof) = delivery_glue_proof(&map)? else {
        return Ok(None);
    };
    let Some(raw_children) = map.get("children") else {
        return Ok(None);
    };
    let children = parse_children(raw_children)?;
    let glue_helpers = map
        .get("glue_helpers")
        .and_then(Value::as_str)
        .unwrap_or("");

    // Authoritative allowlist comes strictly from `work_spec` (never author `content`).
    let mut raw_allowed = spec_string_array(work_spec, "allowed_imports");
    raw_allowed.extend(spec_string_array(work_spec, "imports"));
    let allowed_imports = validate_module_names(&raw_allowed)?;
    let spec_imports = spec_string_array(work_spec, "imports");
    let submitted_imports = parse_string_list(map.get("imports"), "delivery imports")?;
    let shared_prelude = work_spec
        .get("shared_prelude")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let ctx = DecompositionVerificationContext {
        leaf: LeafVerificationContext {
            node_id: work_id.to_owned(),
            task_id: String::new(),
            node_version: 1,
            lease_epoch: 1,
            status: "LEASED".into(),
            claimed_by: None,
            lease_expires_at: None,
            model_id: String::new(),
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
        },
        shared_children: vec![],
    };

    assemble_glue_obligation(
        &ctx,
        &children,
        glue_proof,
        glue_helpers,
        submitted_imports.as_deref(),
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_matching_glue_fields_and_rejects_conflicts_before_filtering() {
        let spec = json!({"statement": "True", "imports": ["Init"]});
        let assemble = |content: &Value| {
            assemble_v4_glue_delivery("w-1", "decomposition", &spec, &content.to_string())
        };
        let mut content = json!({
            "children": [{"node_id": "c1", "statement": "True"}],
            "glue_proof": "by exact c1"
        });
        let canonical = assemble(&content).unwrap().unwrap();
        content["glue"] = json!("by exact c1");
        assert_eq!(assemble(&content).unwrap().unwrap(), canonical);
        for key in ["glue", "glue_proof"] {
            for value in [
                json!("by trivial"),
                json!("by exact c1 "),
                json!(""),
                Value::Null,
            ] {
                let mut conflict = content.clone();
                conflict[key] = value;
                assert!(matches!(
                    assemble(&conflict),
                    Err(DomainError::BadRequest(_))
                ));
            }
        }
        content.as_object_mut().unwrap().remove("glue_proof");
        assert_eq!(assemble(&content).unwrap().unwrap(), canonical);
        for invalid in [json!("  "), json!([]), Value::Null] {
            content["glue"] = invalid;
            assert!(assemble(&content).unwrap().is_none());
        }
    }

    #[test]
    fn planning_glue_still_requires_work_statement_children_and_allowed_imports() {
        let spec = json!({"statement": "True", "imports": ["Init"]});
        let assemble = |spec: &Value, content: &Value| {
            assemble_v4_glue_delivery("w-1", "decomposition", spec, &content.to_string())
        };
        let mut content = json!({"glue": "by exact c1", "frozen_statement": "True"});
        assert!(assemble(&spec, &content).unwrap().is_none());
        content["children"] = json!([]);
        assert!(matches!(
            assemble(&spec, &content),
            Err(DomainError::BadRequest(_))
        ));
        content["children"] = json!([{"node_id": "c1", "statement": "True"}]);
        assert!(assemble(&json!({}), &content).unwrap().is_none());
        content["imports"] = json!(["Mathlib"]);
        content["allowed_imports"] = json!(["Mathlib"]);
        assert!(matches!(
            assemble(&spec, &content),
            Err(DomainError::BadRequest(_))
        ));
    }

    #[test]
    fn assembles_valid_v4_decomposition_glue_and_anchors_work_spec() {
        let spec = json!({
            "frozen_statement": "theorem goal_parent : 2 + 2 ≤ 6",
            "imports": ["Init"],
            "allowed_imports": ["Init"],
        });
        let content = json!({
            "children": [
                {"node_id": "lowerStep", "statement": "2 + 2 ≤ 4"},
                {"node_id": "upperStep", "statement": "4 ≤ 6"}
            ],
            "glue_proof": "by exact Nat.le_trans lowerStep upperStep",
            "glue_helpers": "",
            "allowed_imports": ["Mathlib"]
        })
        .to_string();

        let assembled = assemble_v4_glue_delivery("w-1", "decomposition", &spec, &content)
            .expect("valid glue")
            .expect("assembled");
        assert!(assembled.source.contains("import Init\n"));
        assert!(!assembled.source.contains("Mathlib"));
        assert!(!assembled.allowed_imports.contains("Mathlib"));
        assert!(assembled.signature.contains("lowerStep"));
        assert!(assembled.signature.contains("upperStep"));
    }

    #[test]
    fn rejects_forged_statement_and_unallowed_imports_and_skips_wrong_kind() {
        let spec = json!({
            "frozen_statement": "theorem goal_parent : True",
            "imports": ["Init"],
            "allowed_imports": ["Init"],
        });
        let valid_content = json!({
            "children": [{"node_id": "c1", "statement": "True"}],
            "glue_proof": "by exact c1"
        })
        .to_string();

        // Wrong delivery kind returns Ok(None).
        assert!(
            assemble_v4_glue_delivery("w-1", "leaf_proof", &spec, &valid_content)
                .unwrap()
                .is_none()
        );
        // Missing work_spec statement returns Ok(None).
        assert!(
            assemble_v4_glue_delivery("w-1", "decomposition", &json!({}), &valid_content)
                .unwrap()
                .is_none()
        );

        // Forged frozen_statement in content is rejected fail-closed.
        let forged_stmt = json!({
            "frozen_statement": "theorem forged : False",
            "children": [{"node_id": "c1", "statement": "True"}],
            "glue_proof": "by exact c1"
        })
        .to_string();
        assert!(matches!(
            assemble_v4_glue_delivery("w-1", "decomposition", &spec, &forged_stmt),
            Err(DomainError::BadRequest(_))
        ));

        // Unallowed import in delivery content is rejected fail-closed.
        let forged_import = json!({
            "children": [{"node_id": "c1", "statement": "True", "imports": ["Mathlib"]}],
            "glue_proof": "by exact c1"
        })
        .to_string();
        assert!(matches!(
            assemble_v4_glue_delivery("w-1", "decomposition", &spec, &forged_import),
            Err(DomainError::BadRequest(_))
        ));
    }
}
