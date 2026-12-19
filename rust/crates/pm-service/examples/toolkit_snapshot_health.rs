//! Health check for the nine-kit Toolkit Schema v2 snapshot (#725 R5-6/R6).
//!
//! Verifies, through the production `ToolkitCatalog` loader and search path:
//!
//! * the snapshot schema version is 2 and its pinned revision is the expected
//!   toolkit `main` commit;
//! * each of the nine merged parity kits has exactly one exact hit with
//!   `only_importable=true` (and one exact hit without the filter);
//! * every exact hit is an importable `kit` with the expected module, stage,
//!   path and symbol count;
//! * broad `only_importable=true` queries leak zero non-kit rows
//!   (`research_reference` / `literature_caveated` / `barrier_warning`);
//! * unfiltered broad queries do see non-kit rows, proving the filter is
//!   meaningfully exercised rather than vacuously true.
//!
//! Usage:
//!   toolkit_snapshot_health --snapshot <PATH> --expected-revision <40-HEX-SHA> \
//!       [--out <PATH>]
//!
//! Exit code 0 when every assertion passes, 1 when any assertion fails or the
//! snapshot cannot be loaded, 2 for invalid arguments.

use pm_service::mcp::signatures::SignatureIndex;
use pm_service::mcp::toolkit::ToolkitCatalog;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::ExitCode;

/// `(kit id, expected stage, expected symbol count, expected top-level import)`.
const KITS: [(&str, &str, usize, &str); 9] = [
    (
        "VaughanHeathBrownKitCore",
        "verify",
        15,
        "GoldbachCircleToolkit.VaughanHeathBrownKitCore",
    ),
    (
        "LargeSieveDispersionKitCore",
        "harmonic",
        12,
        "GoldbachCircleToolkit.LargeSieveDispersionKitCore",
    ),
    (
        "ReflectedCorrelationKitCore",
        "explicit-bounds",
        33,
        "GoldbachCircleToolkit.ReflectedCorrelationKitCore",
    ),
    (
        "HeathBrownIdentityKitCore",
        "sieve-linnik",
        7,
        "GoldbachCircleToolkit.HeathBrownIdentityKitCore",
    ),
    (
        "VaughanLargeSieveBridgeKitCore",
        "harmonic",
        25,
        "GoldbachCircleToolkit.VaughanLargeSieveBridgeKitCore",
    ),
    (
        "HarmanBuchstabSieveKitCore",
        "sieve-linnik",
        25,
        "GoldbachCircleToolkit.HarmanBuchstabSieveKitCore",
    ),
    (
        "TrilinearBilinearDispersionKitCore",
        "harmonic",
        8,
        "GoldbachCircleToolkit.TrilinearBilinearDispersionKitCore",
    ),
    (
        "BombieriVinogradovLevelKitCore",
        "residue",
        33,
        "GoldbachCircleToolkit.BombieriVinogradovLevelKitCore",
    ),
    (
        "SiegelWalfiszMajorArcKitCore",
        "major-arcs",
        17,
        "GoldbachCircleToolkit.SiegelWalfiszMajorArcKitCore",
    ),
];

/// Broad parity queries that exercise the import-only filter.  `parity`,
/// `zeta` and `Mobius` match barrier/literature rows when the filter is off.
const ISOLATION_QUERIES: [&str; 8] = [
    "Vaughan",
    "sieve",
    "reflected",
    "parity",
    "Mobius",
    "zeta",
    "HeathBrown",
    "dispersion",
];

fn usage() -> &'static str {
    "Usage: toolkit_snapshot_health --snapshot <PATH> --expected-revision <40-HEX-SHA> [--out <PATH>]"
}

fn sha256_file(path: &PathBuf) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read snapshot failed: {error}"))?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex"));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex"));
    }
    Ok(out)
}

fn forbidden_rows(payload: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(entries) = payload["entries"].as_array() {
        for entry in entries {
            if entry["kind"] != "kit" {
                out.push(format!(
                    "non-kit kind {} (id {:?})",
                    entry["kind"], entry["id"]
                ));
            }
            match entry["reuse_mode"].as_str() {
                Some("reference_or_request_import") | Some("direct_import") => {}
                Some(mode) => out.push(format!(
                    "forbidden reuse_mode {mode} (id {:?})",
                    entry["id"]
                )),
                None => out.push(format!("missing reuse_mode (id {:?})", entry["id"])),
            }
        }
    }
    out
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut snapshot: Option<PathBuf> = None;
    let mut expected_revision: Option<String> = None;
    let mut out_path: Option<PathBuf> = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--snapshot" => snapshot = args.next().map(PathBuf::from),
            "--expected-revision" => expected_revision = args.next(),
            "--out" => out_path = args.next().map(PathBuf::from),
            "-h" | "--help" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}\n{}", usage());
                return ExitCode::from(2);
            }
        }
    }
    let (Some(snapshot), Some(expected_revision)) = (snapshot, expected_revision) else {
        eprintln!("missing required arguments\n{}", usage());
        return ExitCode::from(2);
    };
    if expected_revision.len() != 40
        || !expected_revision
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        eprintln!("--expected-revision must be a full lowercase 40-hex commit SHA");
        return ExitCode::from(2);
    }

    let catalog = match ToolkitCatalog::from_path(&snapshot) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("load error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let snapshot_sha256 = match sha256_file(&snapshot) {
        Ok(digest) => digest,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let sig = SignatureIndex::default();
    let mut failures: Vec<String> = Vec::new();
    if catalog.schema_version != 2 {
        failures.push(format!(
            "snapshot schema_version is {}, expected 2",
            catalog.schema_version
        ));
    }
    if catalog.revision.as_deref() != Some(expected_revision.as_str()) {
        failures.push(format!(
            "snapshot revision is {:?}, expected {expected_revision}",
            catalog.revision
        ));
    }
    if catalog.source_repo.as_deref()
        != Some("https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit")
    {
        failures.push(format!("unexpected source_repo {:?}", catalog.source_repo));
    }

    let mut exact_hits: Vec<Value> = Vec::new();
    for (kit, expected_stage, expected_symbols, expected_import) in KITS {
        for only_importable in [false, true] {
            let payload = match catalog.search(
                kit,
                None,
                None,
                &sig,
                None,
                None,
                None,
                only_importable,
                20,
                0,
            ) {
                Ok(payload) => payload,
                Err(error) => {
                    eprintln!("search error {kit} only_importable={only_importable}: {error}");
                    return ExitCode::FAILURE;
                }
            };
            let entries = payload["entries"].as_array().cloned().unwrap_or_default();
            let key = format!("query={kit}|only_importable={only_importable}");
            let exact_matches = entries.iter().filter(|entry| entry["id"] == kit).count();
            let returned_ids: Vec<Value> =
                entries.iter().map(|entry| entry["id"].clone()).collect();
            if only_importable {
                for problem in forbidden_rows(&payload) {
                    failures.push(format!("{key}: {problem}"));
                }
                // Other kits may be returned because they import this kit; the
                // exact-hit contract is that the requested kit itself appears
                // exactly once and ranks first.
                if exact_matches != 1 || entries[0]["id"] != kit {
                    failures.push(format!(
                        "{key}: expected exactly one exact-id hit ranked first, got {exact_matches} exact rows among {returned_ids:?}"
                    ));
                    continue;
                }
                let entry = &entries[0];
                if entry["kind"] != "kit" {
                    failures.push(format!("{key}: kind is {:?}, not kit", entry["kind"]));
                }
                if entry["import"] != expected_import {
                    failures.push(format!(
                        "{key}: import is {:?}, expected {expected_import}",
                        entry["import"]
                    ));
                }
                if entry["stage"] != expected_stage {
                    failures.push(format!(
                        "{key}: stage is {:?}, expected {expected_stage}",
                        entry["stage"]
                    ));
                }
                if entry["path"]
                    .as_str()
                    .is_none_or(|path| !path.ends_with(&format!("{kit}.lean")))
                {
                    failures.push(format!("{key}: path is {:?}", entry["path"]));
                }
                if entry["symbols"].as_array().map(Vec::len) != Some(expected_symbols) {
                    failures.push(format!(
                        "{key}: symbol count is {:?}, expected {expected_symbols}",
                        entry["symbols"].as_array().map(Vec::len)
                    ));
                }
                if !matches!(
                    entry["reuse_mode"].as_str(),
                    Some("reference_or_request_import") | Some("direct_import")
                ) {
                    failures.push(format!("{key}: reuse_mode is {:?}", entry["reuse_mode"]));
                }
                exact_hits.push(json!({
                    "query": kit,
                    "only_importable": true,
                    "entries_returned": entries.len(),
                    "returned_ids": returned_ids,
                    "exact_id_hits": exact_matches,
                    "id": entry["id"],
                    "kind": entry["kind"],
                    "import": entry["import"],
                    "stage": entry["stage"],
                    "path": entry["path"],
                    "reuse_mode": entry["reuse_mode"],
                    "symbols_count": entry["symbols"].as_array().map(Vec::len),
                }));
            } else if exact_matches != 1 || entries[0]["id"] != kit {
                failures.push(format!(
                    "{key}: unfiltered exact-id hit expected, got {exact_matches} exact rows among {returned_ids:?}"
                ));
            }
        }
    }

    // Broad import-only isolation scan plus an unfiltered contrast scan.
    let mut isolation: Vec<Value> = Vec::new();
    let mut unfiltered_non_kit_seen = false;
    for query in ISOLATION_QUERIES {
        for only_importable in [true, false] {
            let payload = match catalog.search(
                query,
                None,
                None,
                &sig,
                None,
                None,
                None,
                only_importable,
                20,
                0,
            ) {
                Ok(payload) => payload,
                Err(error) => {
                    eprintln!("broad search error {query}: {error}");
                    return ExitCode::FAILURE;
                }
            };
            let entries = payload["entries"].as_array().cloned().unwrap_or_default();
            let non_kit = entries
                .iter()
                .filter(|entry| entry["kind"] != "kit")
                .count();
            if only_importable {
                let leaked = forbidden_rows(&payload);
                for problem in &leaked {
                    failures.push(format!(
                        "isolation query {query} only_importable=true: {problem}"
                    ));
                }
                isolation.push(json!({
                    "query": query,
                    "only_importable": true,
                    "entries_returned": entries.len(),
                    "non_kit_entries": non_kit,
                    "leakage": leaked.len(),
                    "leakage_details": leaked,
                    "ids": entries.iter().map(|entry| entry["id"].clone()).collect::<Vec<_>>(),
                }));
            } else {
                if non_kit > 0 {
                    unfiltered_non_kit_seen = true;
                }
                isolation.push(json!({
                    "query": query,
                    "only_importable": false,
                    "entries_returned": entries.len(),
                    "non_kit_entries": non_kit,
                }));
            }
        }
    }
    if !unfiltered_non_kit_seen {
        failures.push(
            "unfiltered broad queries returned no non-kit rows; isolation checks would be vacuous"
                .to_string(),
        );
    }

    let leakage_total: usize = isolation
        .iter()
        .filter(|row| row["only_importable"] == true)
        .map(|row| row["non_kit_entries"].as_u64().unwrap_or_default() as usize)
        .sum();
    if leakage_total != 0 {
        failures.push(format!(
            "only_importable=true leakage total is {leakage_total}, expected 0"
        ));
    }

    let report = json!({
        "tool": "toolkit_snapshot_health",
        "snapshot_path": snapshot.display().to_string(),
        "snapshot_sha256": snapshot_sha256,
        "schema_version": catalog.schema_version,
        "revision": catalog.revision,
        "expected_revision": expected_revision,
        "source_repo": catalog.source_repo,
        "lean_toolchain": catalog.lean_toolchain,
        "mathlib_rev": catalog.mathlib_rev,
        "catalog_total_entries": catalog.entries.len(),
        "expected_kits": KITS.iter().map(|(kit, stage, symbols, import)| json!({
            "id": kit, "stage": stage, "symbols_count": symbols, "import": import,
        })).collect::<Vec<_>>(),
        "exact_hits": exact_hits,
        "isolation_queries": isolation,
        "only_importable_non_kit_leakage": leakage_total,
        "assertions": {
            "ok": failures.is_empty(),
            "failures": failures,
        },
    });
    let text = match serde_json::to_string_pretty(&report) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("serialize error: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(out_path) = out_path {
        if let Some(parent) = out_path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!("create out dir failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        if let Err(error) = std::fs::write(&out_path, format!("{text}\n")) {
            eprintln!("write report failed: {error}");
            return ExitCode::FAILURE;
        }
        println!(
            "{}",
            json!({
                "snapshot_sha256": report["snapshot_sha256"],
                "revision": report["revision"],
                "exact_hits": report["exact_hits"].as_array().map(Vec::len),
                "only_importable_non_kit_leakage": leakage_total,
                "ok": report["assertions"]["ok"],
                "out": out_path.display().to_string(),
            })
        );
    } else {
        println!("{text}");
    }
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        for failure in &failures {
            eprintln!("ASSERTION FAILED: {failure}");
        }
        ExitCode::FAILURE
    }
}
