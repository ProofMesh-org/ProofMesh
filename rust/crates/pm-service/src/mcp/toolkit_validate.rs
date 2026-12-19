use super::signatures::{contains_local_path, is_valid_module_name};
use super::toolkit::{
    is_valid_id, validate_and_normalize_v2_fields, KNOWN_SHIFT_REGIMES, MAX_STRING_BYTES,
    V2_ENTRY_FIELDS,
};
use super::toolkit_preconditions::attach_usage_preconditions;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub(super) fn validate_text(
    val: &Value,
    field: &str,
    maximum: usize,
    allow_local_path: bool,
) -> Result<String, String> {
    let s = val
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= maximum)
        .ok_or_else(|| format!("invalid toolkit catalog {field}"))?;
    if !allow_local_path && contains_local_path(s) {
        return Err(format!("toolkit catalog {field} contains a local path"));
    }
    Ok(s.trim().to_string())
}

fn validate_relative_path(val: &Value, field: &str) -> Result<String, String> {
    let s = validate_text(val, field, 1024, false)?;
    let normalized = s.replace('\\', "/");
    if normalized.starts_with('/') || normalized.split('/').any(|p| p == "..") {
        return Err(format!("invalid toolkit catalog {field}"));
    }
    Ok(normalized)
}

pub(super) fn validate_string_list(
    val: &Value,
    field: &str,
    maximum_items: usize,
    item_bytes: usize,
) -> Result<Vec<String>, String> {
    let arr = val
        .as_array()
        .filter(|a| a.len() <= maximum_items)
        .ok_or_else(|| format!("invalid toolkit catalog {field}"))?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for item in arr {
        let s = item
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= item_bytes && !contains_local_path(s))
            .ok_or_else(|| format!("invalid toolkit catalog {field}"))?
            .trim()
            .to_string();
        if !seen.insert(s.clone()) {
            return Err(format!("duplicate toolkit catalog {field}"));
        }
        out.push(s);
    }
    Ok(out)
}

pub(super) fn validate_entry(raw: &Value) -> Result<Map<String, Value>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "toolkit catalog entry must be an object".to_string())?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| matches!(*k, "kit" | "barrier" | "literature" | "research"))
        .ok_or_else(|| {
            "toolkit catalog kind must be kit, barrier, literature, or research".to_string()
        })?;
    let (required, allowed): (&[&str], &[&str]) = match kind {
        "kit" => (
            &["id", "kind", "stage", "summary"],
            &[
                "id",
                "kind",
                "stage",
                "summary",
                "source_kind",
                "layer",
                "domain",
                "pure_mathlib",
                "symbols",
                "import",
                "imports",
                "axioms_ok",
                "doc_path",
                "path",
                "references",
                "checked_signature",
                "unconditional",
                "assumes_grh",
                "preconditions",
                "applicable_shift_regimes",
                "usability_warning",
            ],
        ),
        "barrier" => (
            &["id", "kind", "category", "status", "title", "summary"],
            &[
                "id",
                "kind",
                "category",
                "status",
                "title",
                "summary",
                "quantitative_barrier",
                "tags",
                "toolkit_symbols",
            ],
        ),
        "research" => (
            &[
                "id",
                "kind",
                "title",
                "summary",
                "status",
                "target_task",
                "target_node",
                "deduction",
                "required_saving",
                "missing_inputs",
                "report_sha256",
            ],
            &[
                "id",
                "kind",
                "title",
                "summary",
                "status",
                "target_task",
                "target_node",
                "deduction",
                "required_saving",
                "missing_inputs",
                "report_sha256",
                "report_path",
                "tags",
                "probe_type",
                "rough_control_verdict",
                "config_sha256",
            ],
        ),
        _ => (
            &["id", "kind", "title", "summary"],
            &[
                "id",
                "kind",
                "title",
                "summary",
                "track",
                "year",
                "domains",
                "methods",
                "hypotheses",
                "related_barriers",
                "related_toolkit_modules",
                "audit_status",
                "provenance_tier",
                "unrefereed",
                "key_results",
                "digest_path",
                "tags",
            ],
        ),
    };
    if required.iter().any(|k| !obj.contains_key(*k))
        || obj
            .keys()
            .any(|k| !allowed.contains(&k.as_str()) && !V2_ENTRY_FIELDS.contains(&k.as_str()))
    {
        return Err(format!("invalid {kind} fields"));
    }

    // Keep validated scalar flags (notably unrefereed) for ranking and compact replies.
    let mut entry = obj.clone();
    let id = obj["id"]
        .as_str()
        .filter(|s| is_valid_id(s))
        .ok_or_else(|| "invalid toolkit catalog id".to_string())?;
    entry.insert("id".into(), json!(id));
    entry.insert(
        "summary".into(),
        json!(validate_text(
            &obj["summary"],
            "summary",
            MAX_STRING_BYTES,
            false
        )?),
    );
    validate_and_normalize_v2_fields(obj, &mut entry)?;

    if kind == "kit" {
        for field in ["source_kind", "layer", "domain"] {
            if let Some(val) = obj.get(field) {
                if val.as_str().is_some_and(contains_local_path) {
                    entry.remove(field);
                } else {
                    entry.insert(
                        field.into(),
                        json!(validate_text(val, field, MAX_STRING_BYTES, false)?),
                    );
                }
            }
        }
        for field in ["doc_path", "path"] {
            if let Some(val) = obj.get(field) {
                entry.insert(field.into(), json!(validate_relative_path(val, field)?));
            }
        }
        entry.insert(
            "stage".into(),
            json!(validate_text(&obj["stage"], "stage", 128, false)?),
        );
        if let Some(val) = obj.get("symbols") {
            entry.insert(
                "symbols".into(),
                // Large kits (e.g. DIZeroFrequencyKit) export over 128 names.
                json!(validate_string_list(val, "symbols", 256, 1024)?),
            );
        }
        if let Some(val) = obj.get("references") {
            entry.insert(
                "references".into(),
                json!(validate_string_list(val, "references", 32, 1024)?),
            );
        }
        if let Some(val) = obj.get("checked_signature") {
            entry.insert(
                "checked_signature".into(),
                json!(validate_text(
                    val,
                    "checked_signature",
                    MAX_STRING_BYTES,
                    false
                )?),
            );
        }
        if let Some(val) = obj.get("import") {
            let imp = val
                .as_str()
                .filter(|s| is_valid_module_name(s))
                .ok_or_else(|| "invalid toolkit catalog import".to_string())?;
            entry.insert("import".into(), json!(imp));
        }
        if let Some(val) = obj.get("imports") {
            let imps = validate_string_list(val, "imports", 64, 256)?;
            if imps.iter().any(|m| !is_valid_module_name(m)) {
                return Err("invalid toolkit catalog imports".into());
            }
            entry.insert("imports".into(), json!(imps));
        }
        for field in ["pure_mathlib", "axioms_ok"] {
            if let Some(val) = obj.get(field) {
                if !val.is_boolean() {
                    return Err(format!("toolkit catalog {field} must be boolean"));
                }
            }
        }
    } else if kind == "barrier" {
        for field in ["category", "status"] {
            entry.insert(
                field.into(),
                json!(validate_text(&obj[field], field, 128, false)?),
            );
        }
        entry.insert(
            "title".into(),
            json!(validate_text(&obj["title"], "title", 512, false)?),
        );
        if let Some(val) = obj.get("quantitative_barrier") {
            if val.as_str().is_some_and(contains_local_path) {
                entry.remove("quantitative_barrier");
            } else {
                entry.insert(
                    "quantitative_barrier".into(),
                    json!(validate_text(
                        val,
                        "quantitative_barrier",
                        MAX_STRING_BYTES,
                        false
                    )?),
                );
            }
        }
        for field in ["tags", "toolkit_symbols"] {
            if let Some(val) = obj.get(field) {
                entry.insert(
                    field.into(),
                    json!(validate_string_list(val, field, 32, 1024)?),
                );
            }
        }
    } else if kind == "research" {
        let probe_fields = ["probe_type", "rough_control_verdict", "config_sha256"];
        if probe_fields.iter().any(|field| obj.contains_key(*field))
            && !probe_fields.iter().all(|field| obj.contains_key(*field))
        {
            return Err("research probe metadata must be complete".into());
        }
        for field in [
            "title",
            "target_task",
            "target_node",
            "deduction",
            "required_saving",
        ] {
            entry.insert(
                field.into(),
                json!(validate_text(&obj[field], field, MAX_STRING_BYTES, false)?),
            );
        }
        let status = validate_text(&obj["status"], "status", 128, false)?;
        if status != "numerical" && status != "conditional" && status != "lean_checked_reduction" {
            return Err("invalid research status".into());
        }
        entry.insert("status".into(), json!(status));
        let digest = obj["report_sha256"]
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| "invalid research report_sha256".to_string())?;
        entry.insert("report_sha256".into(), json!(digest));
        if let Some(value) = obj.get("probe_type") {
            let probe = value
                .as_str()
                .filter(|s| {
                    matches!(
                        *s,
                        "reflection_mobius" | "bilinear_type2" | "short_interval_entropy"
                    )
                })
                .ok_or_else(|| "invalid research probe_type".to_string())?;
            entry.insert("probe_type".into(), json!(probe));
        }
        if let Some(value) = obj.get("rough_control_verdict") {
            let verdict = value
                .as_str()
                .filter(|s| matches!(*s, "negative_finding" | "candidate_positive"))
                .ok_or_else(|| "invalid research rough_control_verdict".to_string())?;
            entry.insert("rough_control_verdict".into(), json!(verdict));
        }
        if let Some(value) = obj.get("config_sha256") {
            let hash = value
                .as_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| "invalid research config_sha256".to_string())?;
            entry.insert("config_sha256".into(), json!(hash));
        }
        entry.insert(
            "missing_inputs".into(),
            json!(validate_string_list(
                &obj["missing_inputs"],
                "missing_inputs",
                32,
                1024
            )?),
        );
        if let Some(val) = obj.get("report_path") {
            entry.insert(
                "report_path".into(),
                json!(validate_relative_path(val, "report_path")?),
            );
        }
        if let Some(val) = obj.get("tags") {
            entry.insert(
                "tags".into(),
                json!(validate_string_list(val, "tags", 32, 256)?),
            );
        }
    } else {
        entry.insert(
            "title".into(),
            json!(validate_text(&obj["title"], "title", 512, false)?),
        );
        for field in ["track", "audit_status", "provenance_tier"] {
            if let Some(val) = obj.get(field) {
                entry.insert(field.into(), json!(validate_text(val, field, 128, false)?));
            }
        }
        if let Some(val) = obj.get("year") {
            let year = val
                .as_i64()
                .filter(|y| (1700..=2100).contains(y))
                .ok_or_else(|| "invalid toolkit catalog year".to_string())?;
            entry.insert("year".into(), json!(year));
        }
        if let Some(val) = obj.get("unrefereed") {
            if !val.is_boolean() {
                return Err("toolkit catalog unrefereed must be boolean".into());
            }
        }
        if let Some(val) = obj.get("digest_path") {
            entry.insert(
                "digest_path".into(),
                json!(validate_relative_path(val, "digest_path")?),
            );
        }
        for field in [
            "domains",
            "methods",
            "hypotheses",
            "related_barriers",
            "related_toolkit_modules",
            "tags",
        ] {
            if let Some(val) = obj.get(field) {
                entry.insert(
                    field.into(),
                    json!(validate_string_list(val, field, 32, 256)?),
                );
            }
        }
        if let Some(val) = obj.get("key_results") {
            entry.insert(
                "key_results".into(),
                json!(validate_string_list(val, "key_results", 16, 1024)?),
            );
        }
    }
    // #725 R6-1 structured usage preconditions.  Optional on the wire so old
    // snapshots keep loading; validated strictly when present and derived
    // statically for every entry that predates the fields.
    for field in ["unconditional", "assumes_grh"] {
        if let Some(val) = obj.get(field) {
            if !val.is_boolean() {
                return Err(format!("toolkit catalog {field} must be boolean"));
            }
            entry.insert(field.into(), val.clone());
        }
    }
    if let Some(val) = obj.get("preconditions") {
        entry.insert(
            "preconditions".into(),
            json!(validate_string_list(val, "preconditions", 24, 128)?),
        );
    }
    if let Some(val) = obj.get("applicable_shift_regimes") {
        let regimes = validate_string_list(val, "applicable_shift_regimes", 8, 64)?;
        if regimes
            .iter()
            .any(|regime| !KNOWN_SHIFT_REGIMES.contains(&regime.as_str()))
        {
            return Err("invalid toolkit catalog applicable_shift_regimes".into());
        }
        entry.insert("applicable_shift_regimes".into(), json!(regimes));
    }
    if let Some(val) = obj.get("usability_warning") {
        match val {
            Value::Null => {
                entry.insert("usability_warning".into(), Value::Null);
            }
            _ => {
                entry.insert(
                    "usability_warning".into(),
                    json!(validate_text(val, "usability_warning", 1024, false)?),
                );
            }
        }
    }
    attach_usage_preconditions(&mut entry);
    Ok(entry)
}
