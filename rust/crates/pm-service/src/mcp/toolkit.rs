//! Deterministic, offline search over an operator-built toolkit snapshot
//! (`search_toolkit_catalog`), including reference-only research records.

use super::promotion_gate::{
    check_route_barriers_default, is_lowercase_sha256, is_valid_parity_class,
    is_valid_representation_kind, is_valid_shift_regime, BarrierHit, RouteBarrierQuery,
};
use super::signatures::{
    contains_local_path, in_scope, is_valid_module_name, json_bytes, signature_index_ready,
    tokenize_needle, SignatureIndex, MAX_QUERY_BYTES, MAX_RESULTS, PAGE_BYTES,
};
use pm_domain::{DomainError, TaskScopeRecord};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const SCHEMA_VERSION: i64 = 1;
pub const SCHEMA_VERSION_V2: i64 = 2;
pub const MAX_ENTRIES: usize = 2048;
pub const MAX_STRING_BYTES: usize = 4096;
/// Maximum failure-ledger hits echoed by `search_toolkit_catalog` (the
/// dedicated `check_route_barriers` tool returns the full radar report).
const SEARCH_BARRIER_HIT_LIMIT: usize = 6;
pub const CATALOG_POLICY: &str = "This offline snapshot is reference material. \
Lean compilation remains the correctness authority. Import a module only when \
importable_in_task=true; direct_import also requires observed verifier_ready=true. \
Literature entries (literature_reference / literature_caveated) are ideas only and \
must never be treated as verified Lean axioms. Research entries are experimental \
records and cannot be imported as proofs.";
/// Structured usage-precondition fields stored on snapshot entries (#725 R6-1).
/// Old snapshots that predate these fields still load: missing values are
/// derived statically from `id` / `summary` / `imports` / `stage` / symbols.
pub const USAGE_PRECONDITION_FIELDS: [&str; 5] = [
    "unconditional",
    "assumes_grh",
    "preconditions",
    "applicable_shift_regimes",
    "usability_warning",
];
/// Allowed `applicable_shift_regimes` labels.
pub const KNOWN_SHIFT_REGIMES: [&str; 4] = [
    "all_finite",
    "fixed_shift",
    "large_reflected_shift",
    "major_arc_local",
];

const UNAVAILABLE_HINT: &str = "No toolkit catalog is configured on this Host.";

#[derive(Debug, Clone)]
pub struct ToolkitCatalog {
    pub available: bool,
    pub schema_version: i64,
    pub revision: Option<String>,
    pub source_repo: Option<String>,
    pub lean_toolchain: Option<String>,
    pub mathlib_rev: Option<String>,
    pub entries: Vec<Map<String, Value>>,
}

impl Default for ToolkitCatalog {
    fn default() -> Self {
        Self {
            available: false,
            schema_version: SCHEMA_VERSION,
            revision: None,
            source_repo: None,
            lean_toolchain: None,
            mathlib_rev: None,
            entries: Vec::new(),
        }
    }
}

const V2_ENTRY_FIELDS: [&str; 9] = [
    "family_id",
    "parity_class",
    "shift_regime",
    "representation_kind",
    "exponent_region",
    "missing_inputs",
    "source_sha256",
    "config_sha256",
    "report_sha256",
];

/// Optional exact-match filters for `search_toolkit_catalog` (#725 Slice 3).
#[derive(Debug, Clone, Default)]
pub struct ToolkitSearchFilters {
    pub family_id: Option<String>,
    pub parity_class: Option<String>,
    pub shift_regime: Option<String>,
    pub representation_kind: Option<String>,
    pub target_shift_regime: Option<String>,
}

/// Structured usage preconditions statically extracted from a snapshot entry.
/// GRH/RH are Lean-proved in this project (see `Main`/`New.grh` and
/// `ResearchSupport.GRH`), so `assumes_grh` / `assumes_GRH` are dependency
/// labels for import/closure planning, not an unproven-assumption rejection.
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

impl ToolkitSearchFilters {
    pub fn validate(&self) -> Result<(), DomainError> {
        if let Some(family_id) = &self.family_id {
            if !is_valid_id(family_id) {
                return Err(DomainError::BadRequest("invalid family_id".into()));
            }
        }
        if let Some(parity_class) = &self.parity_class {
            if !is_valid_parity_class(parity_class) {
                return Err(DomainError::BadRequest("invalid parity_class".into()));
            }
        }
        if let Some(shift_regime) = &self.shift_regime {
            if !is_valid_shift_regime(shift_regime) {
                return Err(DomainError::BadRequest("invalid shift_regime".into()));
            }
        }
        if let Some(representation_kind) = &self.representation_kind {
            if !is_valid_representation_kind(representation_kind) {
                return Err(DomainError::BadRequest(
                    "invalid representation_kind".into(),
                ));
            }
        }
        if let Some(target_shift_regime) = &self.target_shift_regime {
            if !is_valid_shift_regime(target_shift_regime) {
                return Err(DomainError::BadRequest(
                    "invalid target_shift_regime".into(),
                ));
            }
        }
        Ok(())
    }
}

fn validate_and_normalize_v2_fields(
    obj: &Map<String, Value>,
    entry: &mut Map<String, Value>,
) -> Result<(), String> {
    for field in V2_ENTRY_FIELDS {
        let Some(value) = obj.get(field) else {
            continue;
        };
        match field {
            "family_id" => {
                let raw = value
                    .as_str()
                    .filter(|text| is_valid_id(text))
                    .ok_or_else(|| "invalid toolkit catalog family_id".to_string())?;
                entry.insert("family_id".into(), json!(raw));
            }
            "parity_class" => {
                let raw = value
                    .as_str()
                    .filter(|text| is_valid_parity_class(text))
                    .ok_or_else(|| "invalid toolkit catalog parity_class".to_string())?;
                entry.insert("parity_class".into(), json!(raw));
            }
            "shift_regime" => {
                let raw = value
                    .as_str()
                    .filter(|text| is_valid_shift_regime(text))
                    .ok_or_else(|| "invalid toolkit catalog shift_regime".to_string())?;
                entry.insert("shift_regime".into(), json!(raw));
            }
            "representation_kind" => {
                let raw = value
                    .as_str()
                    .filter(|text| is_valid_representation_kind(text))
                    .ok_or_else(|| "invalid toolkit catalog representation_kind".to_string())?;
                entry.insert("representation_kind".into(), json!(raw));
            }
            "exponent_region" => {
                let raw = validate_text(value, "exponent_region", 512, false)?;
                entry.insert("exponent_region".into(), json!(raw));
            }
            "missing_inputs" => {
                let raw = validate_string_list(value, "missing_inputs", 32, 1024)?;
                entry.insert("missing_inputs".into(), json!(raw));
            }
            "source_sha256" | "config_sha256" | "report_sha256" => {
                let raw = value
                    .as_str()
                    .filter(|text| is_lowercase_sha256(text))
                    .ok_or_else(|| format!("invalid toolkit catalog {field}"))?;
                entry.insert(field.into(), json!(raw));
            }
            _ => {}
        }
    }
    Ok(())
}

fn is_valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    (1..=128).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_source_repo(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix("https://") {
        let b = rest.as_bytes();
        !b.is_empty()
            && b.len() <= 256
            && b[0].is_ascii_alphanumeric()
            && b.iter()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'/' | b'-'))
    } else {
        false
    }
}

fn is_valid_toolchain(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'/' | b'+' | b' ' | b'-')
        })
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
    // GRH/RH are proved locally; Elliott-Halberstam is a different, unproved
    // hypothesis and must remain a separate dependency flag.  Do not fold EH
    // into assumes_grh (which would make the EH warning unreachable and hide
    // the distinction in the public metadata).
    let assumes_grh = grh_prose || grh_code;
    let is_kit = kind == "kit";
    let unconditional = is_kit && !assumes_grh && !assumes_eh;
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
    } else if assumes_grh || assumes_eh {
        if grh_prose || grh_code {
            preconditions.push("assumes_GRH".into());
        }
        if assumes_eh {
            preconditions.push("assumes_EH".into());
        }
        if assumes_grh
            && (all.contains("explicit input")
                || all.contains("input parameter")
                || all.contains("作为显式输入参数")
                || all.contains("显式输入"))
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

fn validate_text(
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

fn validate_string_list(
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

fn validate_entry(raw: &Value) -> Result<Map<String, Value>, String> {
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

fn collapse_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn str_list(entry: &Map<String, Value>, key: &str) -> Vec<String> {
    entry
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn rank_entry(entry: &Map<String, Value>, needle: &str, tokens: &[String]) -> Option<(u8, String)> {
    let entry_id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let symbols_raw = if entry.contains_key("symbols") {
        str_list(entry, "symbols")
    } else if entry.contains_key("toolkit_symbols") {
        str_list(entry, "toolkit_symbols")
    } else {
        str_list(entry, "related_toolkit_modules")
    };
    let symbols: Vec<String> = symbols_raw.into_iter().map(|s| s.to_lowercase()).collect();

    if entry_id == needle {
        return Some((0, entry_id));
    }
    if symbols
        .iter()
        .any(|s| s == needle || s.ends_with(&format!(".{needle}")))
    {
        return Some((1, entry_id));
    }

    let mut modules = Vec::new();
    if let Some(imp) = entry.get("import").and_then(Value::as_str) {
        if !imp.is_empty() {
            modules.push(imp.to_string());
        }
    }
    modules.extend(str_list(entry, "imports"));
    if modules.iter().any(|m| {
        let ml = m.to_lowercase();
        ml == needle || ml.ends_with(&format!(".{needle}"))
    }) {
        return Some((2, entry_id));
    }

    let mut labels = Vec::new();
    for key in [
        "stage",
        "category",
        "status",
        "layer",
        "domain",
        "track",
        "audit_status",
        "provenance_tier",
        "target_task",
        "target_node",
        "report_path",
        "probe_type",
        "rough_control_verdict",
        "config_sha256",
        "family_id",
        "parity_class",
        "shift_regime",
        "representation_kind",
        "exponent_region",
        "source_sha256",
        "report_sha256",
    ] {
        if let Some(s) = entry.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                labels.push(s.to_string());
            }
        }
    }
    for key in [
        "tags",
        "domains",
        "methods",
        "hypotheses",
        "related_barriers",
    ] {
        labels.extend(str_list(entry, key));
    }
    labels.extend(modules);
    if labels.iter().any(|l| l.to_lowercase().contains(needle)) {
        return Some((3, entry_id));
    }
    if entry_id.contains(needle) || symbols.iter().any(|s| s.contains(needle)) {
        return Some((4, entry_id));
    }

    let mut descriptions: Vec<String> = ["title", "summary", "quantitative_barrier"]
        .iter()
        .filter_map(|k| entry.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    descriptions.extend(str_list(entry, "key_results"));
    if descriptions
        .iter()
        .any(|d| d.to_lowercase().contains(needle))
    {
        return Some((5, entry_id));
    }

    let mut haystack_parts = vec![entry_id.clone()];
    haystack_parts.extend(symbols);
    haystack_parts.extend(labels);
    haystack_parts.extend(descriptions);
    let haystack = haystack_parts.join(" ").to_lowercase();
    if !tokens.is_empty() && tokens.iter().all(|t| haystack.contains(t.as_str())) {
        return Some((6, entry_id));
    }
    None
}

fn minimal_entry(entry: &Map<String, Value>) -> Value {
    let summary_full = entry
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let summary: String = summary_full.chars().take(512).collect();
    let mut out = Map::new();
    out.insert("id".into(), entry["id"].clone());
    out.insert("kind".into(), entry["kind"].clone());
    out.insert("summary".into(), json!(summary));
    out.insert("compacted".into(), json!(true));
    if let Some(imp) = entry
        .get("import")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        out.insert("import".into(), imp.clone());
    }
    for key in [
        "category",
        "status",
        "stage",
        "title",
        "track",
        "audit_status",
        "provenance_tier",
        "target_node",
        "report_path",
        "probe_type",
        "rough_control_verdict",
        "config_sha256",
        "source_sha256",
        "report_sha256",
        "family_id",
        "parity_class",
        "shift_regime",
        "representation_kind",
        "exponent_region",
        "unrefereed",
        "digest_path",
        "importable_in_task",
        "signature_index_ready",
        "verifier_ready_observed",
        "verifier_ready",
        "reuse_mode",
        "unconditional",
        "assumes_grh",
        "preconditions",
        "applicable_shift_regimes",
        "usability_warning",
    ] {
        if let Some(v) = entry.get(key) {
            if !matches!(
                key,
                "category"
                    | "status"
                    | "stage"
                    | "title"
                    | "track"
                    | "audit_status"
                    | "provenance_tier"
                    | "digest_path"
            ) || v.as_str().is_some_and(|s| !s.is_empty())
            {
                out.insert(key.into(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn annotate_entry(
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
/// the current target.  Warn when an unconditional / large-shift target hits a
/// reference-only record, a non-GRH conditional entry, or a fixed-shift tool
/// that does not cover large reflected shifts.
///
/// GRH/RH are Lean-proved in this project (`Main`/`New.grh` and
/// `ResearchSupport.GRH`); `assumes_grh` is therefore a dependency label, not
/// an unproven-assumption rejection.  A GRH-dependent kit is still usable and
/// is not given a usability warning merely for carrying that label.
fn usability_warning(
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
    let assumes_eh = preconditions
        .iter()
        .any(|precondition| precondition == "assumes_EH");
    let regimes = str_list(entry, "applicable_shift_regimes");
    let target_unconditional = target_requires_unconditional(needle, filters);
    let target_large = target_requires_large_reflected_shift(needle, filters);
    let mut warnings: Vec<String> = Vec::new();
    if target_unconditional {
        if kind != "kit" {
            warnings.push(format!(
                "query target is unconditional/GRH-free but hit '{id}' is a reference-only {kind} record with no importable Lean theorem; searchable != usable for the current target"
            ));
        } else if !unconditional && (assumes_eh || !assumes_grh) {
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

impl ToolkitCatalog {
    pub fn empty_unavailable() -> Self {
        Self::default()
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let raw = super::read_catalog_file(path)?;
        Self::from_json_str(&raw)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let payload: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid toolkit catalog json: {e}"))?;
        let obj = payload
            .as_object()
            .ok_or_else(|| "expected a toolkit catalog schema version 1 object".to_string())?;
        let expected_keys = [
            "schema_version",
            "revision",
            "source_repo",
            "lean_toolchain",
            "mathlib_rev",
            "entries",
        ];
        let schema_version = obj["schema_version"].as_i64().unwrap_or_default();
        if obj.len() != expected_keys.len()
            || expected_keys.iter().any(|k| !obj.contains_key(*k))
            || !matches!(schema_version, SCHEMA_VERSION | SCHEMA_VERSION_V2)
        {
            return Err("expected a toolkit catalog schema version 1 or 2 object".into());
        }
        let revision = obj["revision"]
            .as_str()
            .filter(|s| is_hex40(s))
            .ok_or_else(|| "invalid toolkit catalog revision".to_string())?
            .to_string();
        let source_repo = obj["source_repo"]
            .as_str()
            .filter(|s| is_valid_source_repo(s))
            .ok_or_else(|| "invalid toolkit catalog source_repo".to_string())?
            .to_string();
        let lean_toolchain = obj["lean_toolchain"]
            .as_str()
            .filter(|s| is_valid_toolchain(s))
            .ok_or_else(|| "invalid toolkit catalog lean_toolchain".to_string())?
            .to_string();
        let mathlib_rev = match &obj["mathlib_rev"] {
            Value::Null => None,
            Value::String(s) if is_hex40(s) => Some(s.clone()),
            _ => return Err("invalid toolkit catalog mathlib_rev".into()),
        };
        let raw_entries = obj["entries"]
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= MAX_ENTRIES)
            .ok_or_else(|| "invalid toolkit catalog entries".to_string())?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut seen_ids = BTreeSet::new();
        for raw_entry in raw_entries {
            let entry = validate_entry(raw_entry)?;
            let id = entry["id"].as_str().unwrap_or("").to_string();
            if !seen_ids.insert(id) {
                return Err("duplicate toolkit catalog id".into());
            }
            entries.push(entry);
        }
        Ok(Self {
            available: true,
            schema_version,
            revision: Some(revision),
            source_repo: Some(source_repo),
            lean_toolchain: Some(lean_toolchain),
            mathlib_rev,
            entries,
        })
    }

    pub fn unavailable(&self, task_id: Option<&str>) -> Value {
        json!({
            "available": false,
            "task_id": task_id,
            "entries": [],
            "next_offset": Value::Null,
            "hint": UNAVAILABLE_HINT,
        })
    }

    pub(super) fn validate_search(
        query: &str,
        kind: Option<&str>,
        stage: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(), DomainError> {
        if query.trim().is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(DomainError::BadRequest(format!(
                "query must be 1 to {MAX_QUERY_BYTES} UTF-8 bytes"
            )));
        }
        if let Some(k) = kind {
            if !matches!(k, "kit" | "barrier" | "literature" | "research") {
                return Err(DomainError::BadRequest(
                    "kind must be kit, barrier, literature, or research".into(),
                ));
            }
        }
        if let Some(st) = stage {
            if st.trim().is_empty() || st.len() > 128 {
                return Err(DomainError::BadRequest("invalid toolkit stage".into()));
            }
        }
        if !(1..=MAX_RESULTS).contains(&limit) {
            return Err(DomainError::BadRequest(format!(
                "limit must be an integer from 1 to {MAX_RESULTS}"
            )));
        }
        if offset < 0 {
            return Err(DomainError::BadRequest(
                "offset must be a nonnegative 63-bit integer".into(),
            ));
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        query: &str,
        task_id: Option<&str>,
        task_scope: Option<&TaskScopeRecord>,
        sig_index: &SignatureIndex,
        verifier_ready: Option<&dyn Fn(&str) -> bool>,
        kind: Option<&str>,
        stage: Option<&str>,
        only_importable: bool,
        limit: i64,
        offset: i64,
    ) -> Result<Value, DomainError> {
        self.search_with_filters(
            query,
            task_id,
            task_scope,
            sig_index,
            verifier_ready,
            kind,
            stage,
            only_importable,
            limit,
            offset,
            &ToolkitSearchFilters::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_with_filters(
        &self,
        query: &str,
        task_id: Option<&str>,
        task_scope: Option<&TaskScopeRecord>,
        sig_index: &SignatureIndex,
        verifier_ready: Option<&dyn Fn(&str) -> bool>,
        kind: Option<&str>,
        stage: Option<&str>,
        only_importable: bool,
        limit: i64,
        offset: i64,
        filters: &ToolkitSearchFilters,
    ) -> Result<Value, DomainError> {
        if !self.available {
            return Ok(self.unavailable(task_id));
        }
        Self::validate_search(query, kind, stage, limit, offset)?;
        filters.validate()?;
        let needle = collapse_lower(query);
        let tokens = tokenize_needle(&needle);
        let mut matches: Vec<(u8, String, &Map<String, Value>)> = Vec::new();
        for entry in &self.entries {
            if let Some(k) = kind {
                if entry.get("kind").and_then(Value::as_str) != Some(k) {
                    continue;
                }
            }
            if let Some(st) = stage {
                if entry.get("stage").and_then(Value::as_str) != Some(st) {
                    continue;
                }
            }
            if let Some(expected) = &filters.family_id {
                if entry.get("family_id").and_then(Value::as_str) != Some(expected.as_str()) {
                    continue;
                }
            }
            if let Some(expected) = &filters.parity_class {
                if entry.get("parity_class").and_then(Value::as_str) != Some(expected.as_str()) {
                    continue;
                }
            }
            if let Some(expected) = &filters.shift_regime {
                if entry.get("shift_regime").and_then(Value::as_str) != Some(expected.as_str()) {
                    continue;
                }
            }
            if let Some(expected) = &filters.representation_kind {
                if entry.get("representation_kind").and_then(Value::as_str)
                    != Some(expected.as_str())
                {
                    continue;
                }
            }
            if let Some((rank, entry_id)) = rank_entry(entry, &needle, &tokens) {
                matches.push((rank, entry_id, entry));
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut annotated = Vec::new();
        for (_, _, entry) in matches {
            let mut value = annotate_entry(entry, task_scope, sig_index, verifier_ready);
            if only_importable {
                let has_import = value
                    .get("import")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_import {
                    continue;
                }
                if task_id.is_some()
                    && value.get("importable_in_task").and_then(Value::as_bool) != Some(true)
                {
                    continue;
                }
            }
            let warning = usability_warning(&value, &needle, filters);
            value.insert(
                "usability_warning".into(),
                warning.map(Value::String).unwrap_or(Value::Null),
            );
            annotated.push(value);
        }

        let uniformity_warning = if filters.target_shift_regime.as_deref()
            == Some("reflected_all_even_N")
            && !annotated.is_empty()
            && annotated.iter().all(|entry| {
                entry.get("shift_regime").and_then(Value::as_str) != Some("reflected_all_even_N")
            }) {
            json!(
                "target requires reflected_all_even_N uniformity; all hits are fixed_h or lack reflected_all_even_N"
            )
        } else {
            Value::Null
        };
        // Failure-ledger radar for the same route query / parity / shift filters.
        // Kept compact (top hits only) because search responses are capped at PAGE_BYTES.
        let barrier_hits: Vec<Value> = {
            let mut route_query = RouteBarrierQuery::new(query);
            route_query.family_id = filters.family_id.clone();
            route_query.parity_class = filters.parity_class.clone();
            route_query.shift_regime = filters.shift_regime.clone();
            check_route_barriers_default(&route_query)
                .barrier_hits
                .iter()
                .take(SEARCH_BARRIER_HIT_LIMIT)
                .map(BarrierHit::to_json)
                .collect()
        };
        let mut result = json!({
            "available": true,
            "schema_version": self.schema_version,
            "revision": self.revision,
            "source_repo": self.source_repo,
            "lean_toolchain": self.lean_toolchain,
            "mathlib_rev": self.mathlib_rev,
            "task_id": task_id,
            "catalog_policy": CATALOG_POLICY,
            "entries": [],
            "next_offset": Value::Null,
            "uniformity_warning": uniformity_warning.clone(),
            "barrier_hits": barrier_hits.clone(),
        });
        let total = annotated.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= total {
            return Ok(result);
        }
        let end = start.saturating_add(limit as usize).min(total);
        let mut page_entries: Vec<Value> = Vec::new();
        let mut next_cursor = Value::Null;
        for (idx, entry) in annotated[..end].iter().enumerate().skip(start) {
            let cursor = if idx + 1 < total {
                json!(idx + 1)
            } else {
                Value::Null
            };
            let entry_val = Value::Object(entry.clone());
            let mut candidate_entries = page_entries.clone();
            candidate_entries.push(entry_val.clone());
            let mut candidate = json!({
                "available": true,
                "schema_version": self.schema_version,
                "revision": self.revision,
                "source_repo": self.source_repo,
                "lean_toolchain": self.lean_toolchain,
                "mathlib_rev": self.mathlib_rev,
                "task_id": task_id,
                "catalog_policy": CATALOG_POLICY,
                "entries": candidate_entries,
                "next_offset": cursor,
                "uniformity_warning": uniformity_warning.clone(),
                "barrier_hits": barrier_hits.clone(),
            });
            let mut chosen = entry_val;
            if json_bytes(&candidate) > PAGE_BYTES {
                if !page_entries.is_empty() {
                    break;
                }
                chosen = minimal_entry(entry);
                candidate = json!({
                    "available": true,
                    "schema_version": self.schema_version,
                    "revision": self.revision,
                    "source_repo": self.source_repo,
                    "lean_toolchain": self.lean_toolchain,
                    "mathlib_rev": self.mathlib_rev,
                    "task_id": task_id,
                    "catalog_policy": CATALOG_POLICY,
                    "entries": [chosen.clone()],
                    "next_offset": cursor,
                    "uniformity_warning": uniformity_warning.clone(),
                    "barrier_hits": barrier_hits.clone(),
                });
            }
            if json_bytes(&candidate) > PAGE_BYTES {
                break;
            }
            page_entries.push(chosen);
            next_cursor = cursor;
        }
        result["entries"] = Value::Array(page_entries);
        result["next_offset"] = next_cursor;
        Ok(result)
    }
}

#[cfg(test)]
mod research_tests {
    use super::*;

    #[test]
    fn numerical_research_is_searchable_but_never_importable() {
        let raw = json!({
            "schema_version": 1,
            "revision": "a".repeat(40),
            "source_repo": "https://github.com/ProofMesh-org/ProofMesh",
            "lean_toolchain": "leanprover/lean4:v4.36.0",
            "mathlib_rev": null,
            "entries": [{
                "kind": "research", "id": "parity-control", "title": "Parity control",
                "summary": "Goldbach signed shift diagnostic", "status": "numerical",
                "target_task": "BlueLinnik", "target_node": "short2_simultaneous_peaks",
                "deduction": "No implication to the peak bound", "required_saving": "1.9 N D^2",
                "missing_inputs": ["uniform analytic estimate"],
                "report_sha256": "b".repeat(64),
                "probe_type": "reflection_mobius",
                "rough_control_verdict": "negative_finding",
                "config_sha256": "c".repeat(64)
            }]
        });
        let catalog = ToolkitCatalog::from_json_str(&raw.to_string()).unwrap();
        let result = catalog
            .search(
                "short2_simultaneous_peaks",
                None,
                None,
                &SignatureIndex::default(),
                None,
                Some("research"),
                None,
                false,
                5,
                0,
            )
            .unwrap();
        assert_eq!(result["entries"][0]["reuse_mode"], "research_reference");
        assert_eq!(result["entries"][0]["status"], "numerical");
        assert_eq!(result["entries"][0]["probe_type"], "reflection_mobius");
        assert_eq!(
            result["entries"][0]["rough_control_verdict"],
            "negative_finding"
        );
        assert_eq!(result["entries"][0]["config_sha256"], "c".repeat(64));
        assert_eq!(
            result["entries"][0]["deduction"],
            "No implication to the peak bound"
        );
        let importable = catalog
            .search(
                "parity",
                None,
                None,
                &SignatureIndex::default(),
                None,
                None,
                None,
                true,
                5,
                0,
            )
            .unwrap();
        assert_eq!(importable["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn compacted_research_search_preserves_probe_metadata() {
        let inputs: Vec<String> = (0..12)
            .map(|i| format!("input-{i}-{}", "y".repeat(800)))
            .collect();
        let raw = json!({
            "schema_version": 1,
            "revision": "a".repeat(40),
            "source_repo": "https://github.com/ProofMesh-org/ProofMesh",
            "lean_toolchain": "leanprover/lean4:v4.36.0",
            "mathlib_rev": null,
            "entries": [{
                "kind": "research", "id": "parity-compact", "title": "Compact parity probe",
                "summary": "x".repeat(400), "status": "numerical",
                "target_task": "BlueLinnik", "target_node": "short2_simultaneous_peaks",
                "deduction": "No implication", "required_saving": "1.9 N D^2",
                "missing_inputs": inputs,
                "report_sha256": "b".repeat(64),
                "report_path": "docs/research/bilinear_type2.v02.report.json",
                "probe_type": "bilinear_type2",
                "rough_control_verdict": "negative_finding",
                "config_sha256": "c".repeat(64)
            }]
        });
        let catalog = ToolkitCatalog::from_json_str(&raw.to_string()).unwrap();
        let result = catalog
            .search(
                "bilinear_type2",
                None,
                None,
                &SignatureIndex::default(),
                None,
                Some("research"),
                None,
                false,
                5,
                0,
            )
            .unwrap();
        let hit = &result["entries"][0];
        assert_eq!(hit["compacted"], true);
        assert_eq!(hit["reuse_mode"], "research_reference");
        assert_eq!(hit["probe_type"], "bilinear_type2");
        assert_eq!(hit["rough_control_verdict"], "negative_finding");
        assert_eq!(hit["config_sha256"], "c".repeat(64));
        assert_eq!(hit["target_node"], "short2_simultaneous_peaks");
    }

    #[test]
    fn malformed_research_status_is_rejected() {
        let entry = json!({
            "kind": "research", "id": "bad", "title": "Bad", "summary": "Bad status",
            "status": "proved_by_samples", "target_task": "T", "target_node": "N",
            "deduction": "None", "required_saving": "Bound", "missing_inputs": [],
            "report_sha256": "a".repeat(64)
        });
        assert!(validate_entry(&entry).is_err());
    }

    #[test]
    fn malformed_research_probe_metadata_is_rejected() {
        let mut entry = json!({
            "kind": "research", "id": "bad", "title": "Bad", "summary": "Bad probe",
            "status": "numerical", "target_task": "T", "target_node": "N",
            "deduction": "None", "required_saving": "Bound", "missing_inputs": [],
            "report_sha256": "a".repeat(64), "probe_type": "arbitrary"
        });
        assert!(validate_entry(&entry).is_err());
        entry["probe_type"] = json!("reflection_mobius");
        entry["config_sha256"] = json!("c".repeat(64));
        entry["rough_control_verdict"] = json!("proved");
        assert!(validate_entry(&entry).is_err());
        entry["rough_control_verdict"] = json!("negative_finding");
        entry["config_sha256"] = json!("not-a-hash");
        assert!(validate_entry(&entry).is_err());
        entry["config_sha256"] = json!("c".repeat(64));
        assert!(validate_entry(&entry).is_ok());
        entry.as_object_mut().unwrap().remove("probe_type");
        assert!(validate_entry(&entry).is_err());
    }

    #[test]
    fn schema_v2_fields_are_optional_but_strictly_validated_when_present() {
        let base = json!({
            "kind": "research", "id": "v2-entry", "title": "V2 entry",
            "summary": "Schema v2 research record", "status": "numerical",
            "target_task": "T", "target_node": "N", "deduction": "None",
            "required_saving": "Bound", "missing_inputs": [],
            "report_sha256": "b".repeat(64), "probe_type": "reflection_mobius",
            "rough_control_verdict": "negative_finding",
            "config_sha256": "c".repeat(64),
            "source_sha256": "d".repeat(64),
            "family_id": "parity725-family-a",
            "parity_class": "breaks_reflected_hN",
            "shift_regime": "fixed_h",
            "representation_kind": "dirichlet_conv",
            "exponent_region": "theta < 1/2"
        });
        assert!(validate_entry(&base).is_ok());

        let mut bad = base.clone();
        bad["parity_class"] = json!("not-a-class");
        assert!(validate_entry(&bad).is_err());
        let mut bad = base.clone();
        bad["shift_regime"] = json!("fixed_shift");
        assert!(validate_entry(&bad).is_err());
        let mut bad = base.clone();
        bad["representation_kind"] = json!("spectral");
        assert!(validate_entry(&bad).is_err());
        let mut bad = base.clone();
        bad["source_sha256"] = json!("D".repeat(64));
        assert!(validate_entry(&bad).is_err());
        let mut bad = base.clone();
        bad["family_id"] = json!("bad family id");
        assert!(validate_entry(&bad).is_err());
        let mut bad = base;
        bad["exponent_region"] = json!("x".repeat(513));
        assert!(validate_entry(&bad).is_err());
    }
}
