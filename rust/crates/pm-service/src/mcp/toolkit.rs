//! Deterministic, offline search over an operator-built toolkit snapshot
//! (`search_toolkit_catalog`), including reference-only research records.

use super::signatures::{
    json_bytes, signature_index_ready, tokenize_needle, SignatureIndex, MAX_QUERY_BYTES,
    MAX_RESULTS, PAGE_BYTES,
};
use super::toolkit_annotate::{annotate_entry, usability_warning};
pub use super::toolkit_preconditions::{
    attach_usage_preconditions, derive_usage_preconditions, UsagePreconditions,
};
use super::toolkit_validate::{validate_entry, validate_string_list, validate_text};
use pm_domain::{DomainError, TaskScopeRecord};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const PARITY_CLASSES: [&str; 5] = [
    "parity_blind",
    "breaks_fixed_shift",
    "breaks_reflected_hN",
    "level_of_dist_gt_half",
    "harman_type_ii",
];

pub const SHIFT_REGIMES: [&str; 4] = ["fixed_h", "averaged_h", "sparse_N", "reflected_all_even_N"];

pub const REPRESENTATION_KINDS: [&str; 6] = [
    "dirichlet_conv",
    "fourier",
    "ramanujan_sum",
    "bilinear_matrix",
    "divisor_slice",
    "spectral_trace",
];

pub fn is_valid_parity_class(value: &str) -> bool {
    PARITY_CLASSES.contains(&value)
}

pub fn is_valid_shift_regime(value: &str) -> bool {
    SHIFT_REGIMES.contains(&value)
}

pub fn is_valid_representation_kind(value: &str) -> bool {
    REPRESENTATION_KINDS.contains(&value)
}

pub fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub const SCHEMA_VERSION: i64 = 1;
pub const SCHEMA_VERSION_V2: i64 = 2;
pub const MAX_ENTRIES: usize = 2048;
pub const MAX_STRING_BYTES: usize = 4096;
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

pub(super) fn validate_and_normalize_v2_fields(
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

pub(super) fn is_valid_id(id: &str) -> bool {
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

fn collapse_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn str_list(entry: &Map<String, Value>, key: &str) -> Vec<String> {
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
