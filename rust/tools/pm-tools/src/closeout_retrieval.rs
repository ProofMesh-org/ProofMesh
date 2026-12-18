//! Small fixed real-source snapshots and a shared retrieval receipt for A3.
//! Every hit is a research reference; no entry can be direct-imported here.

pub mod batch;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const MAIN_SITE_SNAPSHOT: &str =
    include_str!("../../../../contracts/closeout/main_site_snapshot.json");
pub const PROOFMESH_SNAPSHOT: &str =
    include_str!("../../../../contracts/closeout/proofmesh_snapshot.json");
pub const TOOLKIT_SNAPSHOT: &str =
    include_str!("../../../../contracts/closeout/toolkit_snapshot.json");

fn sha_text(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn searchable(value: &Value) -> String {
    value.to_string().to_ascii_lowercase()
}

pub fn snapshot_meta() -> Value {
    let main: Value = serde_json::from_str(MAIN_SITE_SNAPSHOT).unwrap_or(Value::Null);
    let pm: Value = serde_json::from_str(PROOFMESH_SNAPSHOT).unwrap_or(Value::Null);
    let tk: Value = serde_json::from_str(TOOLKIT_SNAPSHOT).unwrap_or(Value::Null);
    json!({
        "main_site": {
            "sha256": sha_text(MAIN_SITE_SNAPSHOT),
            "license": main["license"],
            "source_repo": main["source_repo"],
            "pinned_commit": main["pinned_commit"],
            "pinned_path": main["pinned_path"],
            "subset_entries": main["entries"].as_array().map_or(0, Vec::len),
            "original_entry_count": main["original_entry_count"],
        },
        "proofmesh": {
            "sha256": sha_text(PROOFMESH_SNAPSHOT),
            "license": pm["license"],
            "generator": pm["generator"],
            "generator_version": pm["generator_version"],
            "canonical_sha256": pm["canonical_sha256"],
            "subset_entries": pm["entries"].as_array().map_or(0, Vec::len),
            "original_files_scanned": pm["corpus"]["files_scanned"],
        },
        "toolkit": {
            "sha256": sha_text(TOOLKIT_SNAPSHOT),
            "license": tk["license"],
            "source_repo": tk["source_repo"],
            "revision": tk["revision"],
            "schema_version": tk["schema_version"],
            "subset_entries": tk["entries"].as_array().map_or(0, Vec::len),
            "original_entry_count": tk["original_entry_count"],
        }
    })
}

fn tokens(query: &str) -> Vec<String> {
    let mut out: Vec<String> = query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|part| part.len() >= 3)
        .map(|part| part.to_ascii_lowercase())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn source_hits(source: &str, snapshot: &Value, words: &[String], limit: usize) -> Vec<Value> {
    let mut hits = Vec::new();
    for entry in snapshot["entries"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let hay = searchable(entry);
        if !words.iter().any(|word| hay.contains(word)) {
            continue;
        }
        let id = entry["id"]
            .as_str()
            .or_else(|| entry["decl_name"].as_str())
            .unwrap_or("unknown")
            .to_string();
        let title = entry["title"]
            .as_str()
            .or_else(|| entry["qualified_name"].as_str())
            .or_else(|| entry["decl_name"].as_str())
            .unwrap_or(&id)
            .to_string();
        let status = entry["status"]
            .as_str()
            .or_else(|| entry["kind"].as_str())
            .or_else(|| entry["proof_role"].as_str())
            .unwrap_or("research_reference");
        let applicability = json!({
            "assumptions": entry["assumptions"].clone(),
            "assumes_grh": entry["assumes_grh"],
            "assumes_rh": entry["assumes_rh"],
            "assumes_eh": entry["assumes_eh"],
            "scope": entry["tags"].clone(),
            "caveat": "exact declaration/version must be checked before any mathematical use",
        });
        hits.push(json!({
            "source": source,
            "id": id,
            "title": title,
            "kind": entry["kind"],
            "status": status,
            "material_class": "research_reference",
            "direct_import": false,
            "applicability": applicability,
            "stable_ref": format!("{source}:{id}"),
        }));
        if hits.len() >= limit {
            break;
        }
    }
    hits
}

/// Build the shared receipt for both Workbench/worker consumers. `states`
/// reports per-source health (`ok`, `sample`, `role_denied`, `error`, ...).
/// No degraded/sample/empty source may be turned into a missing-tool claim.
pub fn receipt(query: &str, states: &BTreeMap<String, String>) -> Value {
    let main: Value = serde_json::from_str(MAIN_SITE_SNAPSHOT).unwrap_or(Value::Null);
    let pm: Value = serde_json::from_str(PROOFMESH_SNAPSHOT).unwrap_or(Value::Null);
    let tk: Value = serde_json::from_str(TOOLKIT_SNAPSHOT).unwrap_or(Value::Null);
    let words = tokens(query);
    let source_health = |name: &str| states.get(name).map(String::as_str).unwrap_or("ok");
    let mut hits = Vec::new();
    let mut uncovered = Vec::new();
    for (name, snapshot) in [("main_site", &main), ("proofmesh", &pm), ("toolkit", &tk)] {
        let health = source_health(name);
        if !matches!(health, "ok") {
            uncovered.push(json!({"source": name, "state": health, "reason": "source degraded; hits below are incomplete"}));
            continue;
        }
        let found = source_hits(name, snapshot, &words, 4);
        if found.is_empty() {
            uncovered.push(json!({"source": name, "state": "ok", "reason": "no hit in queried scope; not a missing-tool conclusion"}));
        }
        hits.extend(found);
    }
    let degraded = !uncovered.is_empty();
    json!({
        "schema_version": 1,
        "target": query,
        "query_scope": {
            "shift_regime": "reflected_all_even_N for this receipt query; fixed-shift hits remain reference-only",
            "average_vs_pointwise": "both must be labelled; pointwise evidence is not an average bound",
            "existence_vs_quantitative": "existence statements are not quantitative bounds",
        },
        "sources": snapshot_meta(),
        "source_states": states,
        "hits": hits,
        "uncovered_sources": uncovered,
        "mismatch_examples": [
            {"kind": "shift_mismatch", "ref": "main_site:F-SN-010", "reason": "fixed_h barrier cannot be applied to all-even-N without re-derivation"},
            {"kind": "average_vs_pointwise", "ref": "main_site:F-EXP-119", "reason": "local/sparse support fixes do not certify a global limiting average"},
            {"kind": "existence_vs_quantitative", "ref": "toolkit:ReflectedCorrelationKitCore", "reason": "existence/qualitative kit does not supply a uniform constant"},
            {"kind": "research_only", "ref": "proofmesh:vaughan_typeII_active_mean", "reason": "signed sieve upper bound is a research reference; direct_import is false"}
        ],
        "material_class": "research_reference",
        "direct_import_allowed": false,
        "missing_tool_conclusion_allowed": false,
        "gap_suggestion_status": if degraded { "blocked_by_uncovered_sources" } else { "manual_review_only" },
        "note": "sample, empty and degraded sources are distinct; zero hits are scope-limited; this receipt never creates tasks or imports.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_target_receipt_covers_three_sources_without_direct_import() {
        let states = BTreeMap::new();
        let value = receipt("Vaughan reflected fixed_h", &states);
        let hits = value["hits"].as_array().unwrap();
        for source in ["main_site", "proofmesh", "toolkit"] {
            assert!(hits.iter().any(|h| h["source"] == source), "{source}");
        }
        assert!(hits.iter().all(|h| h["direct_import"] == false));
        assert_eq!(value["direct_import_allowed"], false);
        assert_eq!(value["missing_tool_conclusion_allowed"], false);
        assert!(value["sources"]["toolkit"]["revision"].is_string());
        assert!(value["sources"]["main_site"]["pinned_commit"].is_string());
        assert!(value["sources"]["proofmesh"]["canonical_sha256"].is_string());
    }

    #[test]
    fn degraded_or_empty_source_is_uncovered_not_missing_tool_claim() {
        let mut states = BTreeMap::new();
        states.insert("toolkit".to_string(), "unavailable".to_string());
        states.insert("proofmesh".to_string(), "sample".to_string());
        let value = receipt("Vaughan reflected fixed_h", &states);
        assert_eq!(
            value["gap_suggestion_status"],
            "blocked_by_uncovered_sources"
        );
        assert_eq!(value["missing_tool_conclusion_allowed"], false);
        let uncovered = value["uncovered_sources"].as_array().unwrap();
        assert!(uncovered
            .iter()
            .any(|u| u["source"] == "toolkit" && u["state"] == "unavailable"));
        assert!(uncovered
            .iter()
            .any(|u| u["source"] == "proofmesh" && u["state"] == "sample"));
        assert!(value["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["source"] == "main_site"));
    }
}
