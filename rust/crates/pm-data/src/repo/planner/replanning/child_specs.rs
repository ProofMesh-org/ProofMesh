//! Legacy-compatible JSON decoding for `replan_proposals.child_specs`.
//!
//! Historical v3 proposals persisted partial child spec objects (omitting
//! optional fields like `imports`, `depends_on`, `difficulty`,
//! `hypothesis_changes`, and `planner_guidance`), legacy identifier aliases
//! (`id` / `title`), structured `hypothesis_changes` diff objects, double-encoded
//! JSON object strings, and bare statement strings.

use pm_domain::{ChildNodeSpec, DomainError};

fn invalid_child_specs(msg: impl std::fmt::Display) -> DomainError {
    DomainError::Internal(format!("invalid proposal child_specs JSON: {msg}"))
}

fn optional_opt_string(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>, DomainError> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(invalid_child_specs(format!(
            "expected string or null for `{key}`, got {other}"
        ))),
    }
}

fn optional_string_vec(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Vec<String>, DomainError> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str().map(str::to_string).ok_or_else(|| {
                    invalid_child_specs(format!("expected string element in `{key}`"))
                })
            })
            .collect(),
        Some(other) => Err(invalid_child_specs(format!(
            "expected array or null for `{key}`, got {other}"
        ))),
    }
}

fn decode_hypothesis_changes(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<String>, DomainError> {
    match map.get("hypothesis_changes") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    serde_json::Value::String(s) => out.push(s.clone()),
                    // Legacy v3 proposals stored structured diff objects such as
                    // `{"kind":"weakened","before":"...","after":"...","generalization_reason":"..."}`.
                    serde_json::Value::Object(_) => {
                        let encoded = serde_json::to_string(item).map_err(invalid_child_specs)?;
                        out.push(encoded);
                    }
                    serde_json::Value::Null => {}
                    other => out.push(other.to_string()),
                }
            }
            Ok(out)
        }
        Some(other) => Err(invalid_child_specs(format!(
            "expected array or null for `hypothesis_changes`, got {other}"
        ))),
    }
}

fn decode_child_spec_object(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<ChildNodeSpec, DomainError> {
    // Legacy v3 proposals occasionally keyed the child identifier under `id` or `title`.
    let node_id = match optional_opt_string(map, "node_id")? {
        Some(s) if !s.is_empty() => s,
        _ => match optional_opt_string(map, "id")? {
            Some(s) if !s.is_empty() => s,
            _ => optional_opt_string(map, "title")?.unwrap_or_default(),
        },
    };
    let hole_name = optional_opt_string(map, "hole_name")?;
    let statement = optional_opt_string(map, "statement")?.unwrap_or_default();
    let imports = optional_string_vec(map, "imports")?;
    let depends_on = optional_string_vec(map, "depends_on")?;
    let difficulty = optional_opt_string(map, "difficulty")?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "normal".to_string());
    let min_tier = optional_opt_string(map, "min_tier")?;
    let preferred_tier = optional_opt_string(map, "preferred_tier")?;
    let hypothesis_changes = decode_hypothesis_changes(map)?;
    let planner_guidance = optional_opt_string(map, "planner_guidance")?.unwrap_or_default();
    Ok(ChildNodeSpec {
        node_id,
        hole_name,
        statement,
        imports,
        depends_on,
        difficulty,
        min_tier,
        preferred_tier,
        hypothesis_changes,
        planner_guidance,
    })
}

/// Decode persisted `replan_proposals.child_specs` JSON, preserving compatibility
/// with historical v3 rows (omitted optional fields, `id`/`title` aliases,
/// structured `hypothesis_changes` objects, double-encoded JSON strings, and
/// bare statement strings).
pub(crate) fn decode_proposal_child_specs(raw: &str) -> Result<Vec<ChildNodeSpec>, DomainError> {
    let parsed: serde_json::Value = serde_json::from_str(raw).map_err(invalid_child_specs)?;
    let serde_json::Value::Array(items) = parsed else {
        return Err(invalid_child_specs("expected JSON array"));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::Object(map) => {
                out.push(decode_child_spec_object(&map)?);
            }
            serde_json::Value::String(text) => {
                if text.trim_start().starts_with('{') {
                    if let Ok(serde_json::Value::Object(map)) =
                        serde_json::from_str::<serde_json::Value>(&text)
                    {
                        out.push(decode_child_spec_object(&map)?);
                        continue;
                    }
                }
                out.push(ChildNodeSpec {
                    node_id: String::new(),
                    hole_name: None,
                    statement: text,
                    imports: Vec::new(),
                    depends_on: Vec::new(),
                    difficulty: "normal".to_string(),
                    min_tier: None,
                    preferred_tier: None,
                    hypothesis_changes: Vec::new(),
                    planner_guidance: String::new(),
                });
            }
            other => {
                return Err(invalid_child_specs(format!(
                    "expected object or string entry, got {other}"
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::decode_proposal_child_specs;
    use pm_domain::DomainError;

    #[test]
    fn decode_child_specs_supports_full_v4_and_minimal_legacy_objects() {
        let raw = r#"[
            {
                "node_id": "v4_child",
                "hole_name": "h1",
                "statement": "True",
                "imports": ["Mathlib"],
                "depends_on": ["dep_1"],
                "difficulty": "hard",
                "min_tier": "A",
                "preferred_tier": "S",
                "hypothesis_changes": ["dropped unused hyp"],
                "planner_guidance": "use simp"
            },
            {
                "node_id": "legacy_minimal",
                "statement": "1 + 1 = 2",
                "min_tier": null
            }
        ]"#;
        let specs = decode_proposal_child_specs(raw).expect("decode should succeed");
        assert_eq!(specs.len(), 2);

        assert_eq!(specs[0].node_id, "v4_child");
        assert_eq!(specs[0].hole_name.as_deref(), Some("h1"));
        assert_eq!(specs[0].imports, vec!["Mathlib"]);
        assert_eq!(specs[0].depends_on, vec!["dep_1"]);
        assert_eq!(specs[0].difficulty, "hard");
        assert_eq!(specs[0].min_tier.as_deref(), Some("A"));
        assert_eq!(specs[0].preferred_tier.as_deref(), Some("S"));
        assert_eq!(specs[0].hypothesis_changes, vec!["dropped unused hyp"]);
        assert_eq!(specs[0].planner_guidance, "use simp");

        assert_eq!(specs[1].node_id, "legacy_minimal");
        assert_eq!(specs[1].statement, "1 + 1 = 2");
        assert!(specs[1].imports.is_empty());
        assert!(specs[1].depends_on.is_empty());
        assert_eq!(specs[1].difficulty, "normal");
        assert_eq!(specs[1].min_tier, None);
        assert_eq!(specs[1].preferred_tier, None);
        assert!(specs[1].hypothesis_changes.is_empty());
        assert_eq!(specs[1].planner_guidance, "");
    }

    #[test]
    fn decode_child_specs_supports_legacy_aliases_and_object_hypothesis_changes() {
        let raw = r#"[
            {
                "id": "negpell_tower_gcd_law",
                "min_tier": null,
                "statement": "∀ D : ℕ, D = D",
                "depends_on": [],
                "difficulty": "hard",
                "preferred_tier": "S"
            },
            {
                "title": "q0 = 6257",
                "rationale": "legacy extra field",
                "statement": "False",
                "hypothesis_changes": [
                    {"kind": "weakened", "before": "old", "after": "new"}
                ]
            }
        ]"#;
        let specs = decode_proposal_child_specs(raw).expect("legacy aliases should decode");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].node_id, "negpell_tower_gcd_law");
        assert_eq!(specs[0].difficulty, "hard");
        assert_eq!(specs[0].preferred_tier.as_deref(), Some("S"));

        assert_eq!(specs[1].node_id, "q0 = 6257");
        assert_eq!(specs[1].statement, "False");
        assert_eq!(specs[1].difficulty, "normal");
        assert_eq!(specs[1].hypothesis_changes.len(), 1);
        let parsed_hc: serde_json::Value =
            serde_json::from_str(&specs[1].hypothesis_changes[0]).expect("valid JSON");
        assert_eq!(parsed_hc["kind"], "weakened");
        assert_eq!(parsed_hc["after"], "new");
    }

    #[test]
    fn decode_child_specs_supports_legacy_string_and_double_encoded_entries() {
        let raw = r#"[
            "{\"node_id\":\"p411_rows\",\"statement\":\"True\",\"difficulty\":\"hard\"}",
            "∀ n : ℕ, n = n"
        ]"#;
        let specs = decode_proposal_child_specs(raw).expect("string entries should decode");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].node_id, "p411_rows");
        assert_eq!(specs[0].statement, "True");
        assert_eq!(specs[0].difficulty, "hard");

        assert_eq!(specs[1].node_id, "");
        assert_eq!(specs[1].statement, "∀ n : ℕ, n = n");
        assert_eq!(specs[1].difficulty, "normal");
    }

    #[test]
    fn decode_child_specs_rejects_non_array_and_invalid_field_types() {
        assert!(matches!(
            decode_proposal_child_specs("{}"),
            Err(DomainError::Internal(_))
        ));
        assert!(matches!(
            decode_proposal_child_specs("[123]"),
            Err(DomainError::Internal(_))
        ));
        assert!(matches!(
            decode_proposal_child_specs(r#"[{"node_id":"c1","imports":"Mathlib"}]"#),
            Err(DomainError::Internal(_))
        ));
        assert!(matches!(
            decode_proposal_child_specs(r#"[{"node_id":42,"statement":"True"}]"#),
            Err(DomainError::Internal(_))
        ));
    }
}
