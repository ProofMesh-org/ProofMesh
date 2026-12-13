//! The historical IDs are frozen. A target reference alone does not prove equivalence.
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path},
};

const CASES: &str = include_str!("../../../../docs/499-baseline.tsv");
const DIGEST: &str = "6f02798cd54f35e6c179be5256f665fc30c50353fb3639ae5ba7d00def48c7b0";

fn validate(text: &str) -> Result<(), String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut lines = text.lines();
    if lines.next() != Some("pytest_id\tcontinuity\tcoverage\trust_target\tqualification") {
        return Err("invalid header".into());
    }
    let mut ids = BTreeSet::new();
    let mut sources = BTreeMap::new();
    for line in lines {
        let fields: Vec<_> = line.split('\t').collect();
        let [id, status, coverage, target, note] = fields.as_slice() else {
            return Err(format!("invalid row: {line}"));
        };
        if !ids.insert(*id) {
            return Err(format!("duplicate: {id}"));
        }
        if !matches!(*status, "retained" | "removed" | "archived")
            || !matches!(*coverage, "mapped" | "partial" | "legacy")
            || (*status == "removed" && *coverage != "mapped")
            || (*status == "archived" && (*coverage != "legacy" || *target != "-"))
        {
            return Err(format!("invalid classification: {id}"));
        }
        if note.trim().is_empty() || (*coverage != "mapped" && *note == "-") {
            return Err(format!("missing qualification: {id}"));
        }
        if *coverage == "legacy" && *target == "-" {
            continue;
        }
        for target in target.split(',') {
            let (file, name) = target
                .split_once('#')
                .ok_or_else(|| format!("missing target: {id}"))?;
            let path = Path::new(file);
            if !path.starts_with("rust")
                || !path.components().all(|c| matches!(c, Component::Normal(_)))
                || !file.ends_with(".rs")
            {
                return Err(format!("invalid path: {target}"));
            }
            if !sources.contains_key(file) {
                let source =
                    fs::read_to_string(root.join(path)).map_err(|e| format!("{file}: {e}"))?;
                sources.insert(file, source);
            }
            let signature = format!("fn {name}(");
            if !sources[file].lines().any(|l| {
                l.trim_start()
                    .trim_start_matches("pub ")
                    .trim_start_matches("async ")
                    .starts_with(&signature)
            }) {
                return Err(format!("missing function: {target} for {id}"));
            }
        }
    }
    let mut hash = Sha256::new();
    for id in &ids {
        hash.update(id.as_bytes());
        hash.update(b"\n");
    }
    if ids.len() != 373 || hex::encode(hash.finalize()) != DIGEST {
        return Err("baseline IDs changed".into());
    }
    Ok(())
}

#[test]
fn baseline_cases_have_reviewable_targets_or_documented_gaps() {
    validate(CASES).unwrap();
}

#[test]
fn rejects_missing_cases_stale_targets_and_unmapped_removals() {
    for (bad, expected) in [
        (
            CASES.lines().take(373).collect::<Vec<_>>().join("\n"),
            "baseline IDs changed",
        ),
        (
            CASES.replacen("#layer_gate_cli_contract", "#stale_secondary_target", 1),
            "missing function",
        ),
        (
            CASES.replacen(
                "rust/tools/pm-tools/tests/layers.rs",
                "rust/../layers.rs",
                1,
            ),
            "invalid path",
        ),
        (
            CASES.replacen("#host_and_ancestor_headroom", "#removed_fixture", 1),
            "missing function",
        ),
        (
            CASES.replacen("\tretained\tpartial\t", "\tremoved\tpartial\t", 1),
            "invalid classification",
        ),
        (
            format!("{}\n{}", CASES.trim_end(), CASES.lines().nth(1).unwrap()),
            "duplicate",
        ),
    ] {
        assert!(validate(&bad).unwrap_err().contains(expected));
    }
}
