//! MCP argument decoders, credential checks, and decomposition spec parsers.

use super::McpSession;
use crate::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, validate_module_names,
};
use pm_domain::{clean_planner_text, ChildNodeSpec, DomainError};
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be a non-empty string")))
}

pub(super) fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(super) fn optional_present_str<'a>(
    args: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a string"))),
    }
}

pub(super) fn optional_nonempty_str<'a>(
    args: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be a non-empty string"
        ))),
    }
}

pub(super) fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a boolean"))),
    }
}

pub(super) fn optional_positive_f64(args: &Value, key: &str) -> Result<Option<f64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| {
                    DomainError::BadRequest(format!("{key} must be a positive finite number"))
                })?;
            Ok(Some(v))
        }
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be a positive finite number"
        ))),
    }
}

pub(super) fn reject_embedded_credentials(val: &Value) -> Result<(), DomainError> {
    match val {
        Value::String(s) => {
            if pm_domain::contains_proofmesh_secret(s) || crate::live::scrub(s, &[]) != *s {
                return Err(DomainError::BadRequest(
                    "submitted text contains a ProofMesh credential".into(),
                ));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                reject_embedded_credentials(item)?;
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                reject_embedded_credentials(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn validate_task_id(task_id: &str) -> Result<&str, DomainError> {
    if task_id.trim().is_empty()
        || task_id.len() > 512
        || task_id.bytes().any(|b| b.is_ascii_control())
    {
        return Err(DomainError::BadRequest(
            "task_id must be 1-512 printable characters".into(),
        ));
    }
    Ok(task_id)
}

/// Compiler observations are reported by lease-holding workers and land in
/// `negative_cache` (a failure-guidance cache) before being fed back into
/// agent context. Strip Cc control characters plus bidi/zero-width/tag
/// spoofing characters (#410, #473) and bound the stored size; an oversized
/// value is rejected instead of silently truncated, and the fields stay
/// optional.
pub(super) const MAX_COMPILER_OBSERVATION_BYTES: usize = 4096;

pub(super) fn sanitize_compiler_observation(
    args: &Value,
    field: &str,
) -> Result<String, DomainError> {
    let raw = optional_str(args, field).unwrap_or("");
    let cleaned = clean_planner_text(raw);
    if cleaned.len() > MAX_COMPILER_OBSERVATION_BYTES {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {MAX_COMPILER_OBSERVATION_BYTES} bytes"
        )));
    }
    Ok(cleaned)
}

pub(super) fn optional_i32(args: &Value, key: &str) -> Result<Option<i32>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

pub(super) const MAX_TOKEN_COUNT: i64 = 1_i64 << 62;

/// Validate reported token usage aligned with `proofmesh/service.py::validate_token_usage`.
pub fn validate_token_usage(
    tokens_used: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
) -> Result<(i64, i64, i64), DomainError> {
    for value in [tokens_used, input_tokens, output_tokens]
        .into_iter()
        .flatten()
    {
        if !(0..=MAX_TOKEN_COUNT).contains(&value) {
            return Err(DomainError::BadRequest(
                "token counts must be integers from 0 to 2**62".into(),
            ));
        }
    }
    let inp = input_tokens.unwrap_or(0);
    let outp = output_tokens.unwrap_or(0);
    let subtotal = inp
        .checked_add(outp)
        .ok_or_else(|| DomainError::BadRequest("token counts overflow".into()))?;
    if let Some(total) = tokens_used {
        if total < subtotal {
            return Err(DomainError::BadRequest(
                "tokens_used must cover input_tokens + output_tokens".into(),
            ));
        }
        return Ok((inp, outp, total));
    }
    Ok((inp, outp, subtotal))
}

pub(super) fn validate_submission_id_str(submission_id: &str) -> Result<(), DomainError> {
    if submission_id.is_empty()
        || submission_id.len() > 96
        || !submission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(DomainError::BadRequest(
            "submission_id must be 1-96 ASCII letters, digits, dots, underscores, or hyphens"
                .into(),
        ));
    }
    Ok(())
}

/// Enforce paired `(lease_epoch, submission_id)` validation matching
/// `proofmesh/service.py::lease_submission` and `proofmesh/submissions.py`.
pub(super) fn validate_paired_submission(
    lease_epoch: Option<i32>,
    submission_id: Option<&str>,
    required: bool,
) -> Result<(), DomainError> {
    if !required && lease_epoch.is_none() && submission_id.is_none() {
        return Ok(());
    }
    let Some(epoch) = lease_epoch else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    let Some(sub_id) = submission_id else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    if epoch < 1 {
        return Err(DomainError::BadRequest(
            "lease_epoch must be the positive integer returned by claim".into(),
        ));
    }
    validate_submission_id_str(sub_id)
}

pub(super) fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

pub(super) fn resolve_agent_id(
    session: &McpSession,
    args: &Value,
) -> Result<String, (i64, String)> {
    if let Some(ref inst_agent) = session.auth.agent_id {
        if let Some(supplied) = args.get("agent_id") {
            let Some(supplied_str) = supplied.as_str() else {
                return Err((-32602, "agent_id must be a string".into()));
            };
            if supplied_str != inst_agent {
                return Err((
                    -32003,
                    "agent_id does not match this Prover instance".into(),
                ));
            }
        }
        return Ok(inst_agent.clone());
    }

    let agent = match args.get("agent_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.as_str(),
        Some(_) => return Err((-32602, "agent_id must be a string".into())),
        None => match session.auth.member_id.as_deref() {
            Some(m) => m,
            None => return Err((-32602, "agent_id is required".into())),
        },
    };
    if let Some(ref member_id) = session.auth.member_id {
        let prefix = format!("{member_id}:");
        if agent != member_id && !agent.starts_with(&prefix) {
            return Err((
                -32003,
                "agent_id does not belong to authenticated member".into(),
            ));
        }
    }
    Ok(agent.to_string())
}

pub(super) fn canonical_member_from_agent(agent: &str) -> String {
    agent.split(':').next().unwrap_or(agent).trim().to_string()
}

pub(super) fn optional_str_list(args: &Value, key: &str) -> Result<Vec<String>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        DomainError::BadRequest(format!("{key} must contain non-empty strings"))
                    })
            })
            .collect(),
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be an array of strings"
        ))),
    }
}

pub(super) fn parse_optional_child_specs(args: &Value) -> Result<Vec<ChildNodeSpec>, DomainError> {
    match args.get("child_specs") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(_) => parse_child_specs(args),
    }
}

pub(super) fn parse_child_specs(args: &Value) -> Result<Vec<ChildNodeSpec>, DomainError> {
    let Some(items) = args.get("child_specs").and_then(Value::as_array) else {
        return Err(DomainError::BadRequest(
            "child_specs must be an array".into(),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(DomainError::BadRequest(
                "each child_spec must be an object".into(),
            ));
        };
        let node_id = obj
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.node_id is required".into()))?;
        pm_domain::validate_entity_id("child_spec.node_id", node_id)?;
        let statement = obj
            .get("statement")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("child_spec.statement is required".into()))?;
        check_scoped_fragment(statement, "child_spec.statement", false)?;
        check_child_statement_attributes(statement, "child_spec.statement")?;
        let difficulty = obj
            .get("difficulty")
            .and_then(Value::as_str)
            .unwrap_or("normal");
        if !matches!(difficulty, "hard" | "normal" | "chore") {
            return Err(DomainError::BadRequest(
                "child_spec.difficulty must be hard, normal, or chore".into(),
            ));
        }
        let min_tier = match obj.get("min_tier") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if matches!(s.as_str(), "S" | "A" | "B" | "C") => {
                Some(s.clone())
            }
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "child_spec.min_tier must be S, A, B, or C".into(),
                ))
            }
        };
        let preferred_tier = match obj.get("preferred_tier") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if matches!(s.as_str(), "S" | "A" | "B" | "C") => {
                Some(s.clone())
            }
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "child_spec.preferred_tier must be S, A, B, or C".into(),
                ))
            }
        };
        let item_val = Value::Object(obj.clone());
        let imports = validate_module_names(&optional_str_list(&item_val, "imports")?)?;
        let mut seen_deps = BTreeSet::new();
        let depends_on: Vec<String> = optional_str_list(&item_val, "depends_on")?
            .into_iter()
            .filter(|d| seen_deps.insert(d.clone()))
            .collect();
        if depends_on.len() > 32 {
            return Err(DomainError::BadRequest(
                "child_spec.depends_on supports at most 32 entries".into(),
            ));
        }
        let hypothesis_changes = optional_str_list(&item_val, "hypothesis_changes")?;
        if hypothesis_changes.len() > 8 || hypothesis_changes.iter().any(|h| h.len() > 512) {
            return Err(DomainError::BadRequest(
                "child_spec.hypothesis_changes supports at most 8 entries (<= 512 bytes each)"
                    .into(),
            ));
        }
        let raw_guidance = match obj.get("planner_guidance") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "child_spec.planner_guidance must be a string".into(),
                ))
            }
        };
        if raw_guidance.len() > 4096 {
            return Err(DomainError::BadRequest(
                "child_spec.planner_guidance must be at most 4096 bytes".into(),
            ));
        }
        out.push(ChildNodeSpec {
            node_id: node_id.to_string(),
            hole_name: None,
            statement: statement.to_string(),
            imports,
            depends_on,
            difficulty: difficulty.to_string(),
            min_tier,
            preferred_tier,
            hypothesis_changes,
            planner_guidance: clean_planner_text(raw_guidance),
        });
    }
    Ok(out)
}

/// Resolve the optional `keep_child_id` of a refinement request.
///
/// The retained child must be one of the children created by this request and
/// never a `shared_child_ids` entry. Skeleton-only retained-lease options are
/// rejected explicitly instead of being silently ignored in refinement mode.
pub(super) fn parse_refinement_keep_child_id(
    args: &Value,
    children: &[ChildNodeSpec],
    shared_child_ids: &[String],
) -> Result<Option<String>, DomainError> {
    if args.get("keep_hole").is_some_and(|v| !v.is_null()) {
        return Err(DomainError::BadRequest(
            "keep_hole is only valid for decompose_node(mode=\"skeleton\")".into(),
        ));
    }
    if let Some(value) = args.get("keep_fallback").filter(|v| !v.is_null()) {
        let fallback = value
            .as_str()
            .ok_or_else(|| DomainError::BadRequest("keep_fallback must be a string".into()))?;
        if fallback != "rollback" {
            return Err(DomainError::BadRequest(
                "keep_fallback is only supported with keep_hole in decompose_node(mode=\"skeleton\")"
                    .into(),
            ));
        }
    }
    let Some(keep_child_id) = optional_nonempty_str(args, "keep_child_id")? else {
        return Ok(None);
    };
    if shared_child_ids
        .iter()
        .any(|id| id.as_str() == keep_child_id)
    {
        return Err(DomainError::BadRequest(
            "keep_child_id must name a child in child_specs, not shared_child_ids".into(),
        ));
    }
    if !children.iter().any(|c| c.node_id.as_str() == keep_child_id) {
        return Err(DomainError::BadRequest(
            "keep_child_id must name a child in child_specs".into(),
        ));
    }
    Ok(Some(keep_child_id.to_string()))
}
