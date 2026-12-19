use super::toolkit::str_list;
use serde_json::{json, Map, Value};

/// Structured usage preconditions statically extracted from a snapshot entry.
///
/// `preconditions` labels currently emitted:
/// * `finite_sum_unconditional` -- unconditional finite-sum / finite-identity statement;
/// * `unconditional_statement` -- unconditional but not phrased as a finite sum;
/// * `requires_inner_bound_input` -- an inner bound must be supplied (wrapper theorem);
/// * `requires_ap_error_input` -- arithmetic-progression error terms are inputs;
/// * `requires_nonnegative_weight` -- lower-bound lemmas require nonnegative weights;
/// * `requires_tail_bound_input` -- a non-reduced tail bound is an input;
/// * `requires_good_role_error_input` -- good-role / base error budgets are inputs;
/// * `requires_grh_input` -- GRH is consumed as an explicit input parameter;
/// * `assumes_GRH` / `assumes_EH` -- the entry assumes GRH/RH or Elliott-Halberstam;
/// * `reference_only` -- barrier / literature / research record, not an importable kit;
/// * `numerical_or_experimental` -- research record only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsagePreconditions {
    pub unconditional: bool,
    pub assumes_grh: bool,
    pub preconditions: Vec<String>,
    pub applicable_shift_regimes: Vec<String>,
}

/// Split an entry into human-readable prose and identifier/code text.
fn entry_text_fields(entry: &Map<String, Value>) -> (String, String) {
    let mut prose: Vec<String> = Vec::new();
    for key in ["title", "summary", "stage", "category", "track", "status"] {
        if let Some(value) = entry.get(key).and_then(Value::as_str) {
            prose.push(value.to_string());
        }
    }
    for key in [
        "tags",
        "missing_inputs",
        "hypotheses",
        "domains",
        "methods",
        "key_results",
    ] {
        prose.extend(str_list(entry, key));
    }
    let mut code: Vec<String> = Vec::new();
    for key in ["id", "import", "path", "family_id"] {
        if let Some(value) = entry.get(key).and_then(Value::as_str) {
            code.push(value.to_string());
        }
    }
    for key in [
        "imports",
        "symbols",
        "toolkit_symbols",
        "related_toolkit_modules",
        "related_barriers",
        "doc_path",
        "references",
    ] {
        code.extend(str_list(entry, key));
    }
    (
        prose.join(" ").to_lowercase(),
        code.join(" ").to_lowercase(),
    )
}

/// Whether a hypothesis token at `index` is introduced by a negation ("no GRH",
/// "without GRH", "does not assume ...", "不假设 ...").
fn negated_before(text: &str, index: usize) -> bool {
    let mut start = index.saturating_sub(24);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let window = &text[start..index];
    [
        "no ",
        "not ",
        "without ",
        "no-",
        "does not assume",
        "doesn't assume",
        "not assume",
        "free of",
        "independent of",
        "不假设",
        "无需",
        "没有",
        "不含",
        "不依赖",
    ]
    .iter()
    .any(|marker| window.contains(marker))
}

/// Whether a hypothesis token is followed by a "free"/"independent" suffix
/// ("GRH-free", "RH free", "GRH-independent").
fn hypothesis_free_suffix(text: &str, end: usize) -> bool {
    let mut limit = (end + 16).min(text.len());
    while limit > end && !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let window = &text[end..limit];
    window.starts_with("-free")
        || window.starts_with(" free")
        || window.starts_with("-independent")
        || window.starts_with(" independent")
        || window.starts_with("-agnostic")
}

/// True when `tokens` occurs at least once without a preceding negation or a
/// following "free"/"independent" suffix.  ASCII tokens are matched on word
/// boundaries so "rh" never matches inside "grh" or "rhs".
fn any_unnegated(haystack: &str, tokens: &[&str], ascii_word_boundary: bool) -> bool {
    for token in tokens {
        let mut start = 0usize;
        while let Some(offset) = haystack[start..].find(token) {
            let index = start + offset;
            let boundary_ok = if ascii_word_boundary {
                let bytes = haystack.as_bytes();
                let before = index.checked_sub(1).map(|i| bytes[i]);
                let after = bytes.get(index + token.len()).copied();
                before.map(|b| !b.is_ascii_alphanumeric()).unwrap_or(true)
                    && after.map(|b| !b.is_ascii_alphanumeric()).unwrap_or(true)
            } else {
                true
            };
            if boundary_ok
                && !negated_before(haystack, index)
                && !hypothesis_free_suffix(haystack, index + token.len())
            {
                return true;
            }
            start = index + 1;
        }
    }
    false
}

/// Elliott-Halberstam assumption detection.  Mentions next to
/// "obstruction"/"barrier"/"fails" are obstruction theorems, not assumptions.
fn any_eh_assumption(prose: &str) -> bool {
    for token in [
        "elliott-halberstam",
        "elliott halberstam",
        "elliott_halberstam",
        "eh conjecture",
        "under eh",
        "assuming eh",
        "assuming the eh",
        "eh 猜想",
        "eh猜想",
    ] {
        let mut start = 0usize;
        while let Some(offset) = prose[start..].find(token) {
            let index = start + offset;
            if !negated_before(prose, index) {
                let mut end = index + token.len();
                while end < prose.len() && !prose.is_char_boundary(end) {
                    end += 1;
                }
                let mut limit = (end + 40).min(prose.len());
                while limit > end && !prose.is_char_boundary(limit) {
                    limit -= 1;
                }
                let window = &prose[index..limit];
                if !window.contains("obstruction")
                    && !window.contains("obstruct")
                    && !window.contains("barrier")
                    && !window.contains("fails")
                {
                    return true;
                }
            }
            start = index + 1;
        }
    }
    false
}

/// Hypothesis evidence in identifier / import / symbol / path text.  A code
/// item that names an obstruction, barrier, wall, failed attempt or
/// counterexample ("...grh_barrier", "...elliottHalberstamObstruction",
/// "docs/attempts/...-ell-halberstam-wall.md") is not a tool assumption.
fn code_hypothesis_flags(entry: &Map<String, Value>) -> (bool, bool) {
    let mut items: Vec<String> = Vec::new();
    for key in ["id", "import", "path", "family_id", "doc_path"] {
        if let Some(value) = entry.get(key).and_then(Value::as_str) {
            items.push(value.to_lowercase());
        }
    }
    for key in [
        "imports",
        "symbols",
        "toolkit_symbols",
        "related_toolkit_modules",
        "related_barriers",
        "references",
    ] {
        items.extend(str_list(entry, key).into_iter().map(|v| v.to_lowercase()));
    }
    let mut grh = false;
    let mut eh = false;
    for item in items {
        if [
            "obstruct",
            "barrier",
            "wall",
            "attempt",
            "failed",
            "fails",
            "counterexample",
        ]
        .iter()
        .any(|marker| item.contains(marker))
        {
            continue;
        }
        if item.contains("grh") || item.contains("riemann") {
            grh = true;
        }
        if item.contains("elliott") || item.contains("halberstam") {
            eh = true;
        }
    }
    (grh, eh)
}

/// Statically derive structured usage preconditions from a snapshot entry
/// (`id` / `summary` / `imports` / `stage` / symbols / v2 metadata).
pub fn derive_usage_preconditions(entry: &Map<String, Value>) -> UsagePreconditions {
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    let (prose, code) = entry_text_fields(entry);
    let grh_prose = any_unnegated(
        &prose,
        &[
            "grh",
            "generalized riemann hypothesis",
            "generalised riemann hypothesis",
            "riemann hypothesis",
        ],
        true,
    ) || any_unnegated(&prose, &["rh"], true)
        || any_unnegated(&prose, &["黎曼假设", "广义黎曼", "黎曼猜想"], false);
    let (grh_code, eh_code) = code_hypothesis_flags(entry);
    let eh_prose = any_eh_assumption(&prose);
    let assumes_eh = eh_prose || eh_code;
    let assumes_grh = grh_prose || grh_code || assumes_eh;
    let is_kit = kind == "kit";
    let unconditional = is_kit && !assumes_grh;
    let all = format!("{prose} {code}");
    let finite_style = all.contains("finite")
        || all.contains("finset")
        || all.contains("有限")
        || all.contains("sum");

    let mut preconditions: Vec<String> = Vec::new();
    if !is_kit {
        preconditions.push("reference_only".into());
        if kind == "research" {
            preconditions.push("numerical_or_experimental".into());
        }
    } else if assumes_grh {
        if grh_prose || grh_code {
            preconditions.push("assumes_GRH".into());
        }
        if assumes_eh {
            preconditions.push("assumes_EH".into());
        }
        if all.contains("explicit input")
            || all.contains("input parameter")
            || all.contains("作为显式输入参数")
            || all.contains("显式输入")
        {
            preconditions.push("requires_grh_input".into());
        }
    } else if finite_style {
        preconditions.push("finite_sum_unconditional".into());
    } else {
        preconditions.push("unconditional_statement".into());
    }
    if is_kit {
        if all.contains("inner_bound") || all.contains("inner-bound") || all.contains("inner bound")
        {
            preconditions.push("requires_inner_bound_input".into());
        }
        if all.contains("ap_error")
            || all.contains("ap error")
            || all.contains("arithmetic-progression error")
            || all.contains("arithmetic progression error")
            || all.contains("supplied main term")
        {
            preconditions.push("requires_ap_error_input".into());
        }
        let nonnegative_weight_text = prose.contains("nonnegative weight")
            || prose.contains("non-negative weight")
            || prose.contains("nonneg weight")
            || prose.contains("weights are nonnegative")
            || prose.contains("weights nonnegative")
            || prose.contains("weight is nonnegative")
            || prose.contains("weight nonnegative")
            || prose.contains("nonnegative discarded")
            || prose.contains("non-negative discarded")
            || prose.contains("nonnegative remainder")
            || prose.contains("nonnegative sieve")
            || prose.contains("non-negative sieve");
        let nonnegative_weight_symbol = str_list(entry, "symbols").iter().any(|symbol| {
            let lower = symbol.to_lowercase();
            lower.contains("nonneg")
                && (lower.contains("weight")
                    || lower.contains("sieve")
                    || lower.contains("discard")
                    || lower.contains("mass"))
        });
        if nonnegative_weight_text || nonnegative_weight_symbol {
            preconditions.push("requires_nonnegative_weight".into());
        }
        if all.contains("tail bound") || all.contains("tail-bound") || all.contains("tail_bound") {
            preconditions.push("requires_tail_bound_input".into());
        }
        if all.contains("good-role") || all.contains("base error") || all.contains("base_error") {
            preconditions.push("requires_good_role_error_input".into());
        }
    }

    let shift_regime = entry.get("shift_regime").and_then(Value::as_str);
    let stage = entry.get("stage").and_then(Value::as_str);
    let mut regimes: Vec<&str> = Vec::new();
    if is_kit && unconditional && finite_style {
        regimes.push("all_finite");
    }
    let fixed_text = prose.contains("fixed shift")
        || prose.contains("fixed-shift")
        || prose.contains("fixed h")
        || prose.contains("fixed_h")
        || prose.contains("reflection")
        || prose.contains("reflected")
        || shift_regime == Some("fixed_h")
        || shift_regime == Some("fixed_shift");
    if fixed_text && !regimes.contains(&"fixed_shift") {
        regimes.push("fixed_shift");
    }
    let large_text = all.contains("large reflected")
        || all.contains("large shift")
        || all.contains("large-shift")
        || all.contains("large_shift")
        || all.contains("large-reflected")
        || all.contains("all even n")
        || all.contains("all_even_n")
        || all.contains("arbitrary shift")
        || shift_regime == Some("reflected_all_even_N")
        || shift_regime == Some("large_reflected_shift");
    if large_text && !regimes.contains(&"large_reflected_shift") {
        regimes.push("large_reflected_shift");
    }
    let major_text = all.contains("major arc")
        || all.contains("major-arc")
        || all.contains("major_arc")
        || all.contains("主弧")
        || all.contains("local model")
        || all.contains("siegel-walfisz")
        || all.contains("siegel walfisz")
        || all.contains("siegel_walfisz")
        || stage == Some("major-arcs");
    if major_text && !regimes.contains(&"major_arc_local") {
        regimes.push("major_arc_local");
    }
    if is_kit && unconditional && regimes.is_empty() {
        regimes.push("all_finite");
    }
    UsagePreconditions {
        unconditional,
        assumes_grh,
        preconditions,
        applicable_shift_regimes: regimes.into_iter().map(str::to_string).collect(),
    }
}

/// Insert the structured usage-precondition fields into an entry map if they
/// are missing.  Existing (already validated) values are preserved; the
/// query-time `usability_warning` starts as null.
pub fn attach_usage_preconditions(entry: &mut Map<String, Value>) {
    let metadata = derive_usage_preconditions(entry);
    entry
        .entry("unconditional".to_string())
        .or_insert_with(|| json!(metadata.unconditional));
    entry
        .entry("assumes_grh".to_string())
        .or_insert_with(|| json!(metadata.assumes_grh));
    entry
        .entry("preconditions".to_string())
        .or_insert_with(|| json!(metadata.preconditions));
    entry
        .entry("applicable_shift_regimes".to_string())
        .or_insert_with(|| json!(metadata.applicable_shift_regimes));
    entry
        .entry("usability_warning".to_string())
        .or_insert(Value::Null);
}
