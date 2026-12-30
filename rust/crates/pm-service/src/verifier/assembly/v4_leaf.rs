use super::{assemble_leaf_obligation, normalize_statement, spec_string_array, AssembledLeanLeaf};
use crate::mcp::skeleton::validate_module_names;
use pm_domain::{DomainError, LeafVerificationContext};
use serde_json::Value;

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
    assemble_frozen_leaf(work_id, work_spec, content)
}

/// Specialized manifest kinds can request separate evidence for this same
/// leaf format. Their delivery kind is never treated as a primary L1 proof.
pub(in crate::verifier) fn assemble_frozen_leaf(
    work_id: &str,
    work_spec: &Value,
    content: &str,
) -> Result<Option<AssembledLeanLeaf>, DomainError> {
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
    };

    assemble_leaf_obligation(&ctx, proof_body, helpers, submitted_imports.as_deref()).map(Some)
}
