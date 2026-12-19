use super::signatures::{in_scope, signature_index_ready, SignatureIndex};
use super::toolkit::{str_list, ToolkitSearchFilters};
use super::toolkit_preconditions::attach_usage_preconditions;
use pm_domain::TaskScopeRecord;
use serde_json::{json, Map, Value};

pub(super) fn annotate_entry(
    entry: &Map<String, Value>,
    task: Option<&TaskScopeRecord>,
    sig_index: &SignatureIndex,
    verifier_ready: Option<&dyn Fn(&str) -> bool>,
) -> Map<String, Value> {
    let mut out = entry.clone();
    attach_usage_preconditions(&mut out);
    if out.get("kind").and_then(Value::as_str) == Some("barrier") {
        out.insert("reuse_mode".into(), json!("barrier_warning"));
        return out;
    }
    if out.get("kind").and_then(Value::as_str) == Some("literature") {
        let caveated = out.get("unrefereed").and_then(Value::as_bool) == Some(true)
            || out.get("audit_status").and_then(Value::as_str) == Some("VERIFIED_WITH_CAVEATS")
            || out.get("provenance_tier").and_then(Value::as_str)
                == Some("HIGH_RISK_PREPRINT_OR_AI");
        let mode = if caveated {
            "literature_caveated"
        } else {
            "literature_reference"
        };
        out.insert("reuse_mode".into(), json!(mode));
        return out;
    }
    if out.get("kind").and_then(Value::as_str) == Some("research") {
        out.insert("reuse_mode".into(), json!("research_reference"));
        return out;
    }
    let Some(module) = out
        .get("import")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        out.insert("reuse_mode".into(), json!("reference_or_request_import"));
        return out;
    };
    let importable = task.is_some_and(|t| in_scope(&module, &t.allowed_imports, &t.module_name));
    let sig_ready = signature_index_ready(sig_index, &module);
    let observed = verifier_ready.is_some();
    let v_ready = verifier_ready.is_some_and(|check| check(&module));
    let reuse_mode = if importable && observed && v_ready {
        "direct_import"
    } else {
        "reference_or_request_import"
    };
    out.insert("importable_in_task".into(), json!(importable));
    out.insert("signature_index_ready".into(), json!(sig_ready));
    out.insert("verifier_ready_observed".into(), json!(observed));
    out.insert("verifier_ready".into(), json!(v_ready));
    out.insert("reuse_mode".into(), json!(reuse_mode));
    out
}

/// Whether the query / filters ask for an unconditional (GRH-free) target.
fn target_requires_unconditional(needle: &str, filters: &ToolkitSearchFilters) -> bool {
    if filters.target_shift_regime.as_deref() == Some("reflected_all_even_N") {
        return true;
    }
    [
        "unconditional",
        "no grh",
        "no-grh",
        "grh-free",
        "grh free",
        "without grh",
        "无条件",
    ]
    .iter()
    .any(|marker| needle.contains(marker))
}

/// Whether the query / filters ask for a large reflected-shift target.
fn target_requires_large_reflected_shift(needle: &str, filters: &ToolkitSearchFilters) -> bool {
    if filters.target_shift_regime.as_deref() == Some("reflected_all_even_N") {
        return true;
    }
    [
        "reflected_all_even_n",
        "large reflected shift",
        "large_reflected_shift",
        "large-reflected-shift",
        "large shift",
        "large-shift",
        "large_shift",
        "all even n",
        "all_even_n",
        "large reflected",
    ]
    .iter()
    .any(|marker| needle.contains(marker))
}

/// Per-hit usability warning (#725 R6-1): a hit is not automatically usable for
/// the current target.  Warn when an unconditional / GRH-free / large-shift
/// target hits a GRH-assuming entry, a reference-only record, or a fixed-shift
/// tool that does not cover large reflected shifts.
pub(super) fn usability_warning(
    entry: &Map<String, Value>,
    needle: &str,
    filters: &ToolkitSearchFilters,
) -> Option<String> {
    let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    let unconditional = entry
        .get("unconditional")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let assumes_grh = entry
        .get("assumes_grh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let preconditions = str_list(entry, "preconditions");
    let regimes = str_list(entry, "applicable_shift_regimes");
    let target_unconditional = target_requires_unconditional(needle, filters);
    let target_large = target_requires_large_reflected_shift(needle, filters);
    let mut warnings: Vec<String> = Vec::new();
    if target_unconditional {
        if assumes_grh {
            warnings.push(format!(
                "query target is unconditional/GRH-free but hit '{id}' assumes GRH (preconditions: {}); searchable != usable for the current target",
                preconditions.join(", ")
            ));
        } else if kind != "kit" {
            warnings.push(format!(
                "query target is unconditional/GRH-free but hit '{id}' is a reference-only {kind} record with no importable Lean theorem; searchable != usable for the current target"
            ));
        } else if !unconditional {
            warnings.push(format!(
                "query target is unconditional/GRH-free but hit '{id}' is not marked unconditional (preconditions: {}); searchable != usable for the current target",
                preconditions.join(", ")
            ));
        }
    }
    if target_large {
        let supports_large = regimes
            .iter()
            .any(|regime| regime == "large_reflected_shift");
        let shift_regime = entry.get("shift_regime").and_then(Value::as_str);
        let fixed_only =
            regimes.iter().any(|regime| regime == "fixed_shift") || shift_regime == Some("fixed_h");
        if !supports_large && fixed_only {
            let covered = if regimes.is_empty() {
                "none".to_string()
            } else {
                regimes.join(", ")
            };
            warnings.push(format!(
                "query target requires large reflected shifts (reflected_all_even_N) but hit '{id}' only covers fixed-shift regimes (applicable_shift_regimes: {covered}); do not treat the hit as applicable"
            ));
        }
    }
    if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    }
}
