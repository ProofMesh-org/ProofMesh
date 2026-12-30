use super::{optional_nonempty_str, optional_str_list};
use crate::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, validate_module_names,
};
use pm_domain::{clean_planner_text, ChildNodeSpec, DomainError};
use serde_json::Value;
use std::collections::BTreeSet;

pub(in crate::mcp) fn parse_optional_child_specs(
    args: &Value,
) -> Result<Vec<ChildNodeSpec>, DomainError> {
    match args.get("child_specs") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(_) => parse_child_specs(args),
    }
}

pub(in crate::mcp) fn parse_child_specs(args: &Value) -> Result<Vec<ChildNodeSpec>, DomainError> {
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
pub(in crate::mcp) fn parse_refinement_keep_child_id(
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
