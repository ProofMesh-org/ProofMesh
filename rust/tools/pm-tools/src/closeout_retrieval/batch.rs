//! Offline E4 index. A source-local key owns a row, never another source's health.
use super::{sha_text, MAIN_SITE_SNAPSHOT, PROOFMESH_SNAPSHOT, TOOLKIT_SNAPSHOT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Index {
    sources: BTreeMap<String, Source>,
    contents: BTreeMap<String, Value>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    revision: String,
    state: String,
    sample: bool,
    entries: BTreeMap<String, Row>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    fingerprint: String,
    provenance: BTreeMap<String, Value>,
}

impl Row {
    fn expand(&self, contents: &BTreeMap<String, Value>) -> Option<Value> {
        let mut body = contents.get(&self.fingerprint)?.clone();
        body.as_object_mut()?.extend(self.provenance.clone());
        Some(body)
    }
}

fn key(e: &Value) -> Result<String, String> {
    if let Some(id) = e["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_ascii_lowercase());
    }
    // Explicit IDs are ASCII-folded. Uppercase prefix keeps Lean names in a
    // disjoint namespace even if an ID has the same spelling.
    ["qualified_name", "decl_name"]
        .iter()
        .filter_map(|k| e[k].as_str().map(str::trim))
        .find(|s| !s.is_empty())
        .map(|s| format!("Decl:{s}"))
        .ok_or("entry needs id".into())
}
fn split_entry(e: &Value) -> (Row, Value) {
    let mut body = e.clone();
    let mut provenance = BTreeMap::new();
    // Keep location-only data outside shared content.
    if let Some(m) = body.as_object_mut() {
        for k in ["id", "line_no", "file_path"] {
            if let Some(v) = m.remove(k) {
                provenance.insert(k.to_owned(), v);
            }
        }
    }
    (
        Row {
            fingerprint: sha_text(&body.to_string()),
            provenance,
        },
        body,
    )
}

impl Index {
    pub fn snapshot(&self) -> Value {
        let mut v = json!({"schema_version":1,"sources":self.sources,"contents":self.contents,"material_class":"research_reference","direct_import":false});
        v["index_sha256"] = json!(sha_text(&v.to_string()));
        v
    }
    pub fn load(bytes: &[u8]) -> Result<Self, String> {
        let bad = "corrupt_index";
        let v: Value = serde_json::from_slice(bytes).map_err(|_| bad)?;
        let idx: Self =
            serde_json::from_value(json!({"sources":v["sources"],"contents":v["contents"]}))
                .map_err(|_| bad)?;
        if idx.snapshot() != v
            || idx.sources.iter().any(|(name, s)| {
                name.trim().is_empty()
                    || s.revision.trim().is_empty()
                    || !matches!(s.state.as_str(), "complete" | "sample" | "unavailable")
                    || (s.sample && s.state == "complete")
                    || s.entries.iter().any(|(k, row)| {
                        row.expand(&idx.contents).is_none_or(|entry| {
                            key(&entry).as_ref() != Ok(k)
                                || split_entry(&entry).0.fingerprint != row.fingerprint
                        })
                    })
            })
        {
            return Err(bad.into());
        }
        Ok(idx)
    }
    fn apply(&mut self, u: &Value) -> Result<usize, String> {
        let name = u["source"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("source required")?;
        let snapshot: Value = match u["builtin"].as_str() {
            Some("main_site") => serde_json::from_str(MAIN_SITE_SNAPSHOT).unwrap(),
            Some("proofmesh") => serde_json::from_str(PROOFMESH_SNAPSHOT).unwrap(),
            Some("toolkit") => serde_json::from_str(TOOLKIT_SNAPSHOT).unwrap(),
            Some(_) => return Err("unknown builtin".into()),
            None => u.clone(),
        };
        let revision = ["revision", "pinned_commit", "canonical_sha256"]
            .iter()
            .find_map(|k| snapshot[k].as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or("revision required")?;
        let rows = snapshot["entries"].as_array().ok_or("entries required")?;
        let sample = !u["builtin"].is_null()
            || snapshot["snapshot_kind"]
                .as_str()
                .is_some_and(|s| s.contains("subset") || s.contains("sample"))
            || snapshot["subset_entries"].is_number()
            || snapshot["sample"] == true
            || snapshot["subset"] == true
            || snapshot["original_entry_count"]
                .as_u64()
                .or(snapshot["corpus"]["declarations"].as_u64())
                .is_some_and(|n| n > rows.len() as u64);
        let src = self.sources.entry(name.into()).or_insert_with(|| Source {
            revision: revision.into(),
            state: "sample".into(),
            sample: false,
            entries: BTreeMap::new(),
        });
        src.revision = revision.into();
        src.sample |= sample || matches!(u["state"].as_str(), Some("sample" | "subset"));
        src.state = match u["state"].as_str().unwrap_or(&src.state) {
            "unavailable" | "error" | "role_denied" => "unavailable",
            "sample" | "subset" => "sample",
            "complete" | "ok" if src.sample => "sample",
            "complete" | "ok" => "complete",
            _ => return Err("unknown source state".into()),
        }
        .into();
        if src.state == "sample" {
            src.sample = true;
        }
        let mut dropped = 0;
        for e in rows {
            let k = key(e)?;
            if e["deleted"] == true || e["withdrawn"] == true {
                src.entries.remove(&k);
                continue;
            }
            let (row, body) = split_entry(e);
            if body.as_object().is_none_or(|m| m.is_empty()) {
                return Err("empty entry".into());
            }
            if src
                .entries
                .get(&k)
                .is_some_and(|r| r.expand(&self.contents).as_ref() == Some(e))
            {
                dropped += 1;
                continue;
            }
            self.contents.entry(row.fingerprint.clone()).or_insert(body);
            src.entries.insert(k, row);
        }
        Ok(dropped)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    shift_regime: String,
    quantifier_mode: String,
    proof_strength: String,
    #[serde(default)]
    allowed_assumptions: BTreeSet<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Gap {
    gap_id: String,
    query: String,
    sources: BTreeSet<String>,
    target_conditions: Target,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    schema_version: u32,
    #[serde(default)]
    updates: Vec<Value>,
    gaps: Vec<Gap>,
}

fn assess(e: &Value, t: &Target) -> (Value, Vec<&'static str>) {
    let features = [
        "title",
        "name",
        "decl_name",
        "summary",
        "tags",
        "signature_excerpt",
        "preconditions",
        "applicable_shift_regimes",
        "shift_regime",
        "quantifier_mode",
        "statement",
        "assumptions",
        "proof_strength",
        "status",
        "kind",
    ]
    .map(|k| e[k].to_string())
    .join(" ")
    .to_ascii_lowercase();
    let words: BTreeSet<_> = features
        .split(|c: char| !c.is_ascii_alphanumeric())
        .collect();
    let shift = if features.contains("fixed_h")
        || features.contains("fixed_shift")
        || features.contains("fixed shift")
        || features.contains("fixed-shift")
    {
        "fixed_shift"
    } else if features.contains("all_even_n") || features.contains("all even n") {
        "all_even_n"
    } else {
        "unknown"
    };
    let mode = if words.contains("average") || words.contains("averages") || words.contains("mean")
    {
        "average"
    } else if words.contains("pointwise") {
        "pointwise"
    } else {
        "unknown"
    };
    let mut assumptions = BTreeSet::new();
    if let Some(list) = e["assumptions"].as_array() {
        for a in list {
            assumptions.insert(a.as_str().unwrap_or("unknown").to_ascii_uppercase());
        }
    } else if let Some(a) = e["assumptions"].as_str() {
        if !a.is_empty() && a != "unconditional" {
            assumptions.insert(a.to_ascii_uppercase());
        }
    } else if !e["assumptions"].is_null() {
        assumptions.insert("UNKNOWN".into());
    }
    for a in ["grh", "rh", "eh"] {
        if e[format!("assumes_{a}")] == true || words.contains(a) {
            assumptions.insert(a.to_ascii_uppercase());
        }
    }
    let strength = if words.contains("conjectural") || words.contains("conjecture") {
        "conjectural"
    } else if !assumptions.is_empty()
        || words.contains("conditional")
        || e["unconditional"] == false
    {
        "conditional"
    } else if e["unconditional"] == true
        || e["proof_strength"] == "proven_unconditional"
        || e["status"] == "proven_unconditional"
    {
        "proven_unconditional"
    } else {
        "unknown"
    };
    let mut reasons = vec![];
    if shift != t.shift_regime {
        reasons.push(
            if shift == "fixed_shift" && t.shift_regime == "all_even_n" {
                "fixed_shift_vs_all_range"
            } else {
                "shift_mismatch"
            },
        );
    }
    if mode != t.quantifier_mode {
        reasons.push(if mode == "average" && t.quantifier_mode == "pointwise" {
            "average_vs_pointwise"
        } else {
            "quantifier_mismatch"
        });
    }
    if strength == "unknown"
        || words.contains("barrier")
        || e["status"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("false"))
    {
        reasons.push("unverified_statement");
    }
    if strength == "conjectural"
        || strength == "conditional" && t.proof_strength == "proven_unconditional"
    {
        reasons.push("conditional_vs_proven");
    }
    if strength == "conditional" && assumptions.is_empty() && t.proof_strength == "conditional" {
        reasons.push("unspecified_assumptions");
    }
    if !assumptions.is_subset(&t.allowed_assumptions) {
        reasons.push("assumption_not_allowed");
    }
    (
        json!({"shift_regime":shift,"quantifier_mode":mode,"proof_strength":strength,"assumptions":assumptions}),
        reasons,
    )
}

pub fn retrieve(
    index: Result<Index, String>,
    batch: Batch,
) -> Result<(Value, Option<Value>), String> {
    if batch.schema_version != 1 || batch.gaps.is_empty() {
        return Err("invalid batch".into());
    }
    let mut index = index.ok();
    let mut dropped = 0;
    let mut aliases = 0;
    if let Some(idx) = &mut index {
        for u in batch.updates {
            dropped += idx.apply(&u)?;
        }
        let live: BTreeSet<_> = idx
            .sources
            .values()
            .flat_map(|s| s.entries.values().map(|r| &r.fingerprint))
            .collect();
        idx.contents.retain(|fp, _| live.contains(fp));
        aliases = idx.sources.values().map(|s| s.entries.len()).sum::<usize>() - live.len();
    }
    let snapshot = index.as_ref().map(Index::snapshot);
    let mut results = vec![];
    let mut ids = BTreeSet::new();
    let mut counts = BTreeMap::new();
    for mut gap in batch.gaps {
        gap.target_conditions.allowed_assumptions = gap
            .target_conditions
            .allowed_assumptions
            .into_iter()
            .map(|a| a.trim().to_ascii_uppercase())
            .collect();
        let t = &gap.target_conditions;
        if gap.gap_id.trim().is_empty()
            || !ids.insert(gap.gap_id.clone())
            || gap.query.trim().is_empty()
            || gap.sources.is_empty()
            || !matches!(t.shift_regime.as_str(), "fixed_shift" | "all_even_n")
            || !matches!(t.quantifier_mode.as_str(), "average" | "pointwise")
            || !matches!(
                t.proof_strength.as_str(),
                "conditional" | "proven_unconditional"
            )
        {
            return Err("invalid gap".into());
        }
        let mut hits = vec![];
        let mut seen = BTreeSet::new();
        let mut states = BTreeMap::new();
        let mut matched = 0;
        let mut duplicates = 0;
        for name in &gap.sources {
            let Some(idx) = &index else {
                states.insert(name, "corrupt_index");
                continue;
            };
            let Some(src) = idx.sources.get(name) else {
                states.insert(name, "unavailable");
                continue;
            };
            states.insert(name, &src.state);
            if src.state == "unavailable" {
                continue;
            }
            for (id, row) in &src.entries {
                let entry = row.expand(&idx.contents).ok_or("corrupt_index")?;
                let hay = entry
                    .as_object()
                    .unwrap()
                    .values()
                    .map(super::searchable)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !gap
                    .query
                    .split_whitespace()
                    .any(|w| hay.contains(&w.to_ascii_lowercase()))
                {
                    continue;
                }
                if !seen.insert(&row.fingerprint) {
                    duplicates += 1;
                    continue;
                }
                let (actual, reasons) = assess(&entry, t);
                matched += usize::from(reasons.is_empty());
                let title = ["title", "name", "qualified_name"]
                    .iter()
                    .find_map(|k| entry[k].as_str())
                    .unwrap_or(id);
                hits.push(json!({"stable_ref":format!("{name}:{id}"),"revision":src.revision,
                    "title":title,"fingerprint":row.fingerprint,
                    "actual_conditions":actual,"reason_codes":reasons,"condition_match":reasons.is_empty(),
                    "material_class":"research_reference","direct_import":false}));
            }
        }
        let status = if index.is_none() {
            "corrupt_index"
        } else if states.values().any(|s| *s == "unavailable") {
            "unavailable"
        } else if states.values().any(|s| *s == "sample") {
            "sample_corpus"
        } else if hits.is_empty() {
            "genuine_zero_hit"
        } else if matched == 0 {
            "mismatch_only"
        } else {
            "matched"
        };
        *counts.entry(status).or_insert(0usize) += 1;
        let mut result = json!(gap);
        result["hits"] = json!(hits);
        result["source_states"] = json!(states);
        result["coverage_status"] = json!(status);
        result["matched_count"] = json!(matched);
        result["duplicate_hits_dropped"] = json!(duplicates);
        result["gap_suggestion_status"] = json!(if matches!(
            status,
            "matched" | "mismatch_only" | "genuine_zero_hit"
        ) {
            "manual_review_only"
        } else {
            "blocked"
        });
        results.push(result);
    }
    Ok((
        json!({"schema_version":1,"index_sha256":snapshot.as_ref().map(|s|&s["index_sha256"]),
        "gaps":results,"summary":{"gap_count":results.len(),"coverage_counts":counts,"dedup_dropped_count":dropped+aliases,"duplicate_updates":dropped,"shared_content_aliases":aliases,
        "retention":"last update per source/key; first matching source/key per fingerprint in lexical order",
        "scope":"listed sources only"},"material_class":"research_reference","direct_import":false,
        "direct_import_allowed":false,"missing_tool_conclusion_allowed":false}),
        snapshot,
    ))
}
