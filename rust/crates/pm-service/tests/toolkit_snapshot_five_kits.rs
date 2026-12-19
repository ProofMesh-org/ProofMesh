//! Five-kit toolkit snapshot health test (#725 R5-6).
//!
//! The committed fixture `r5_merged_toolkit_kits.v2.json` is a faithful subset
//! of the Schema v2 snapshot built from toolkit `main@737ed3e` (the merge of
//! #786 and #787 on top of #777/#780/#781): the five merged parity kits plus
//! one barrier and one literature row so the `only_importable` filter is
//! exercised against real non-kit rows.  The full snapshot and its health
//! report are produced by `examples/toolkit_snapshot.rs` and
//! `examples/toolkit_snapshot_health.rs` and stored outside the repository.

use pm_service::mcp::signatures::SignatureIndex;
use pm_service::mcp::toolkit::{ToolkitCatalog, ToolkitSearchFilters};
use serde_json::{json, Value};

const FIVE_KITS_FIXTURE: &str = include_str!("fixtures/r5_merged_toolkit_kits.v2.json");
const EXPECTED_REVISION: &str = "737ed3e15f600440ed43614d4f14a17a5c1504f1";

/// `(kit id, module, stage, symbol count)`.
const EXPECTED_KITS: [(&str, &str, &str, usize); 5] = [
    (
        "VaughanHeathBrownKitCore",
        "GoldbachCircleToolkit.VaughanHeathBrownKitCore",
        "verify",
        15,
    ),
    (
        "LargeSieveDispersionKitCore",
        "GoldbachCircleToolkit.LargeSieveDispersionKitCore",
        "harmonic",
        12,
    ),
    (
        "ReflectedCorrelationKitCore",
        "GoldbachCircleToolkit.ReflectedCorrelationKitCore",
        "explicit-bounds",
        33,
    ),
    (
        "HeathBrownIdentityKitCore",
        "GoldbachCircleToolkit.HeathBrownIdentityKitCore",
        "sieve-linnik",
        7,
    ),
    (
        "VaughanLargeSieveBridgeKitCore",
        "GoldbachCircleToolkit.VaughanLargeSieveBridgeKitCore",
        "harmonic",
        25,
    ),
];

#[test]
fn five_merged_kits_have_exact_importable_hits_and_zero_leakage() {
    let loaded = ToolkitCatalog::from_json_str(FIVE_KITS_FIXTURE)
        .expect("ToolkitCatalog accepts the 737ed3e five-kit v2 fixture");
    assert_eq!(loaded.schema_version, 2);
    assert_eq!(loaded.revision.as_deref(), Some(EXPECTED_REVISION));
    assert_eq!(
        loaded.source_repo.as_deref(),
        Some("https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit")
    );

    // Every one of the five kits is present in the snapshot as an importable kit.
    for (id, _, _, _) in EXPECTED_KITS {
        let matches = loaded
            .entries
            .iter()
            .filter(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(id))
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "fixture must contain exactly one row for {id}"
        );
        assert_eq!(
            matches[0].get("kind").and_then(|value| value.as_str()),
            Some("kit")
        );
    }

    for (id, module, stage, symbols) in EXPECTED_KITS {
        for only_importable in [false, true] {
            let result = loaded
                .search(
                    id,
                    None,
                    None,
                    &SignatureIndex::default(),
                    None,
                    None,
                    None,
                    only_importable,
                    10,
                    0,
                )
                .unwrap_or_else(|error| panic!("exact search for {id} failed: {error}"));
            let entries = result["entries"].as_array().expect("entries");
            // Other kits can legitimately import this kit, so the exact-hit
            // contract is one exact-id row ranked first, not a total count of 1.
            let exact_matches = entries.iter().filter(|entry| entry["id"] == id).count();
            assert_eq!(
                exact_matches, 1,
                "exactly one exact-id row for {id} with only_importable={only_importable}"
            );
            assert_eq!(
                entries[0]["id"], id,
                "the exact-id row for {id} must rank first"
            );
            if only_importable {
                for returned in entries {
                    assert_eq!(
                        returned["kind"], "kit",
                        "only_importable=true leaked a non-kit row for {id}"
                    );
                }
            }
            let entry = &entries[0];
            assert_eq!(entry["id"], id);
            assert_eq!(entry["kind"], "kit");
            assert_eq!(entry["import"], module);
            assert_eq!(entry["stage"], stage);
            assert_eq!(
                entry["reuse_mode"], "reference_or_request_import",
                "importable reuse mode for {id}"
            );
            assert_eq!(
                entry["symbols"].as_array().map(Vec::len),
                Some(symbols),
                "symbol count for {id}"
            );
            assert!(entry["path"]
                .as_str()
                .is_some_and(|path| path.ends_with(&format!("{id}.lean"))));
            assert_eq!(
                result["barrier_hits"].as_array().map(Vec::len).unwrap_or(0),
                0,
                "exact kit lookup must not report barrier hits ({id})"
            );
        }
    }

    // Unfiltered broad searches must see the real non-kit rows in the fixture,
    // otherwise the isolation assertions below would be vacuous.
    let mut unfiltered_non_kit_seen = false;
    for query in ["parity", "sieve", "Vaughan"] {
        let unfiltered = loaded
            .search(
                query,
                None,
                None,
                &SignatureIndex::default(),
                None,
                None,
                None,
                false,
                20,
                0,
            )
            .unwrap_or_else(|error| panic!("unfiltered search for {query} failed: {error}"));
        let entries = unfiltered["entries"].as_array().expect("entries");
        unfiltered_non_kit_seen |= entries.iter().any(|entry| entry["kind"] != "kit");
    }
    assert!(
        unfiltered_non_kit_seen,
        "unfiltered broad queries must exercise non-kit rows in the fixture"
    );

    // only_importable=true returns kits only: zero research_reference /
    // literature_caveated / barrier_warning leakage across broad queries.
    for query in [
        "parity",
        "sieve",
        "Vaughan",
        "reflected",
        "Mobius",
        "zeta",
        "HeathBrown",
        "dispersion",
    ] {
        let importable = loaded
            .search(
                query,
                None,
                None,
                &SignatureIndex::default(),
                None,
                None,
                None,
                true,
                20,
                0,
            )
            .unwrap_or_else(|error| panic!("importable search for {query} failed: {error}"));
        for entry in importable["entries"].as_array().expect("entries") {
            assert_eq!(
                entry["kind"], "kit",
                "only_importable=true leaked a non-kit row for query '{query}'"
            );
            assert!(
                matches!(
                    entry["reuse_mode"].as_str(),
                    Some("reference_or_request_import") | Some("direct_import")
                ),
                "only_importable=true leaked reuse_mode {:?} for query '{query}'",
                entry["reuse_mode"]
            );
        }
    }
}

/// Expected metadata of one merged self-developed parity kit.
#[derive(Clone, Copy)]
struct ExpectedKit {
    id: &'static str,
    import: &'static str,
    stage: &'static str,
    symbols: usize,
    preconditions: &'static [&'static str],
    regimes: &'static [&'static str],
}

/// The nine merged self-developed parity kits on toolkit `main@313cf0d`.
const NINE_KITS: [ExpectedKit; 9] = [
    ExpectedKit {
        id: "VaughanHeathBrownKitCore",
        import: "GoldbachCircleToolkit.VaughanHeathBrownKitCore",
        stage: "verify",
        symbols: 15,
        preconditions: &["finite_sum_unconditional"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "LargeSieveDispersionKitCore",
        import: "GoldbachCircleToolkit.LargeSieveDispersionKitCore",
        stage: "harmonic",
        symbols: 12,
        preconditions: &["finite_sum_unconditional"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "ReflectedCorrelationKitCore",
        import: "GoldbachCircleToolkit.ReflectedCorrelationKitCore",
        stage: "explicit-bounds",
        symbols: 33,
        preconditions: &["finite_sum_unconditional"],
        regimes: &["all_finite", "fixed_shift"],
    },
    ExpectedKit {
        id: "VaughanLargeSieveBridgeKitCore",
        import: "GoldbachCircleToolkit.VaughanLargeSieveBridgeKitCore",
        stage: "harmonic",
        symbols: 25,
        preconditions: &["finite_sum_unconditional", "requires_inner_bound_input"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "HeathBrownIdentityKitCore",
        import: "GoldbachCircleToolkit.HeathBrownIdentityKitCore",
        stage: "sieve-linnik",
        symbols: 7,
        preconditions: &["finite_sum_unconditional"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "HarmanBuchstabSieveKitCore",
        import: "GoldbachCircleToolkit.HarmanBuchstabSieveKitCore",
        stage: "sieve-linnik",
        symbols: 25,
        preconditions: &[
            "finite_sum_unconditional",
            "requires_nonnegative_weight",
            "requires_good_role_error_input",
        ],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "TrilinearBilinearDispersionKitCore",
        import: "GoldbachCircleToolkit.TrilinearBilinearDispersionKitCore",
        stage: "harmonic",
        symbols: 8,
        preconditions: &["finite_sum_unconditional"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "BombieriVinogradovLevelKitCore",
        import: "GoldbachCircleToolkit.BombieriVinogradovLevelKitCore",
        stage: "residue",
        symbols: 33,
        preconditions: &["finite_sum_unconditional", "requires_ap_error_input"],
        regimes: &["all_finite"],
    },
    ExpectedKit {
        id: "SiegelWalfiszMajorArcKitCore",
        import: "GoldbachCircleToolkit.SiegelWalfiszMajorArcKitCore",
        stage: "major-arcs",
        symbols: 17,
        preconditions: &[
            "finite_sum_unconditional",
            "requires_ap_error_input",
            "requires_tail_bound_input",
        ],
        regimes: &["all_finite", "major_arc_local"],
    },
];

fn hit_summary(entry: &Value) -> Value {
    json!({
        "id": entry["id"],
        "kind": entry["kind"],
        "import": entry.get("import").cloned().unwrap_or(Value::Null),
        "stage": entry["stage"],
        "symbols_len": entry["symbols"].as_array().map(Vec::len),
        "unconditional": entry["unconditional"],
        "assumes_grh": entry["assumes_grh"],
        "preconditions": entry["preconditions"],
        "applicable_shift_regimes": entry["applicable_shift_regimes"],
        "usability_warning": entry["usability_warning"],
        "reuse_mode": entry["reuse_mode"],
    })
}

/// R6-1 evidence harness (#725): run the production `ToolkitCatalog::search`
/// against the fresh full snapshot built from toolkit `main@313cf0d` by
/// `examples/toolkit_snapshot.rs` and dump exact-hit / precondition /
/// `only_importable` / usability-warning evidence.
///
/// Ignored by default (needs an external snapshot that is not committed):
/// ```text
/// R6_TOOLKIT_SNAPSHOT_PATH=<path> [R6_TOOLKIT_QUERIES=Vaughan,sieve,...]
/// [R6_TOOLKIT_TARGET_SHIFT=reflected_all_even_N] [R6_TOOLKIT_SEARCH_REPORT=<out.json>]
/// cargo test -p pm-service --offline --test toolkit_snapshot_five_kits \
///     full_snapshot_evidence_harness -- --ignored --nocapture
/// ```
#[test]
#[ignore = "evidence harness: set R6_TOOLKIT_SNAPSHOT_PATH to a snapshot built by examples/toolkit_snapshot.rs"]
fn full_snapshot_evidence_harness() {
    let Ok(snapshot_path) = std::env::var("R6_TOOLKIT_SNAPSHOT_PATH") else {
        eprintln!("R6_TOOLKIT_SNAPSHOT_PATH not set; nothing to do");
        return;
    };
    let raw = std::fs::read_to_string(&snapshot_path).expect("read snapshot JSON");
    let loaded = ToolkitCatalog::from_json_str(&raw).expect("ToolkitCatalog loads the snapshot");
    assert_eq!(loaded.schema_version, 2);
    let revision = loaded
        .revision
        .clone()
        .expect("snapshot carries a revision");
    let mut kind_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for entry in &loaded.entries {
        if let Some(kind) = entry.get("kind").and_then(Value::as_str) {
            *kind_counts.entry(kind.to_string()).or_insert(0) += 1;
        }
    }

    // ---- exact-kit searches: only_importable false and true ----
    let mut exact_hits: Vec<Value> = Vec::new();
    let mut leakage_total = 0usize;
    for ExpectedKit {
        id,
        import: module,
        stage,
        symbols,
        preconditions: expected_preconditions,
        regimes: expected_regimes,
    } in NINE_KITS
    {
        let mut modes = Vec::new();
        for only_importable in [false, true] {
            let result = loaded
                .search(
                    id,
                    None,
                    None,
                    &SignatureIndex::default(),
                    None,
                    None,
                    None,
                    only_importable,
                    10,
                    0,
                )
                .unwrap_or_else(|error| panic!("search {id} failed: {error}"));
            let entries = result["entries"].as_array().expect("entries");
            let exact_matches = entries.iter().filter(|entry| entry["id"] == id).count();
            assert_eq!(
                exact_matches, 1,
                "exact id {id} only_importable={only_importable}"
            );
            assert_eq!(entries[0]["id"], id, "exact id {id} must rank first");
            let entry = &entries[0];
            assert_eq!(entry["kind"], "kit");
            assert_eq!(entry["import"], module, "import of {id}");
            assert_eq!(entry["stage"], stage, "stage of {id}");
            assert_eq!(entry["symbols"].as_array().map(Vec::len), Some(symbols));
            assert_eq!(
                entry["unconditional"],
                json!(true),
                "{id} must be unconditional"
            );
            assert_eq!(entry["assumes_grh"], json!(false), "{id} assumes no GRH");
            let preconditions = entry["preconditions"]
                .as_array()
                .expect("preconditions array")
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            for expected in expected_preconditions {
                assert!(
                    preconditions.iter().any(|value| value == expected),
                    "{id} preconditions {preconditions:?} must contain {expected}"
                );
            }
            let regimes = entry["applicable_shift_regimes"]
                .as_array()
                .expect("applicable_shift_regimes array")
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            for expected in expected_regimes {
                assert!(
                    regimes.iter().any(|value| value == expected),
                    "{id} regimes {regimes:?} must contain {expected}"
                );
            }
            assert!(entry["usability_warning"].is_null());
            let non_kit = entries
                .iter()
                .filter(|entry| entry["kind"] != "kit")
                .count();
            if only_importable {
                assert_eq!(non_kit, 0, "only_importable leaked non-kit for {id}");
                leakage_total += non_kit;
            }
            modes.push(json!({
                "only_importable": only_importable,
                "returned": entries.len(),
                "exact_matches": exact_matches,
                "non_kit_count": non_kit,
                "first": hit_summary(entry),
                "returned_ids": entries.iter().map(|entry| entry["id"].clone()).collect::<Vec<_>>(),
                "barrier_hits": result["barrier_hits"].as_array().map(Vec::len).unwrap_or(0),
                "uniformity_warning": result["uniformity_warning"],
            }));
        }
        exact_hits.push(json!({ "id": id, "modes": modes }));
    }

    // ---- broad queries, with and without target filters ----
    let queries_env = std::env::var("R6_TOOLKIT_QUERIES").unwrap_or_else(|_| {
        "Vaughan,LargeSieve,dispersion,sieve,reflected,major arc,Harman,Bombieri,Siegel".to_string()
    });
    let queries: Vec<String> = queries_env
        .split(',')
        .map(|query| query.trim().to_string())
        .filter(|query| !query.is_empty())
        .collect();
    let target_shift = std::env::var("R6_TOOLKIT_TARGET_SHIFT").ok();
    let mut broad: Vec<Value> = Vec::new();
    for query in &queries {
        for only_importable in [true, false] {
            let filters = ToolkitSearchFilters {
                target_shift_regime: target_shift.clone(),
                ..Default::default()
            };
            let result = loaded
                .search_with_filters(
                    query,
                    None,
                    None,
                    &SignatureIndex::default(),
                    None,
                    None,
                    None,
                    only_importable,
                    10,
                    0,
                    &filters,
                )
                .unwrap_or_else(|error| panic!("broad search {query} failed: {error}"));
            let entries = result["entries"].as_array().expect("entries");
            let non_kit = entries
                .iter()
                .filter(|entry| entry["kind"] != "kit")
                .count();
            if only_importable {
                assert_eq!(
                    non_kit, 0,
                    "only_importable leaked non-kit for query {query}"
                );
                leakage_total += non_kit;
                for entry in entries {
                    assert!(
                        matches!(
                            entry["reuse_mode"].as_str(),
                            Some("reference_or_request_import") | Some("direct_import")
                        ),
                        "only_importable leaked reuse_mode {:?} for query {query}",
                        entry["reuse_mode"]
                    );
                }
            }
            let warning_count = entries
                .iter()
                .filter(|entry| entry["usability_warning"].is_string())
                .count();
            broad.push(json!({
                "query": query,
                "only_importable": only_importable,
                "target_shift_regime": target_shift,
                "returned": entries.len(),
                "non_kit_count": non_kit,
                "warning_count": warning_count,
                "uniformity_warning": result["uniformity_warning"],
                "hits": entries.iter().map(hit_summary).collect::<Vec<_>>(),
            }));
        }
    }
    assert_eq!(leakage_total, 0, "only_importable leakage must be zero");

    // ---- GRH dependency is a label, not a usability rejection; fixed-shift
    // target warnings remain.  GRH/RH are Lean-proved in this project
    // (`Main`/`ResearchSupport.GRH`), so `assumes_grh=true` must not produce a
    // "searchable != usable" warning.
    let grh = loaded
        .search(
            "MajorArcGRH",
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
        .expect("GRH kit search");
    let grh_entry = &grh["entries"][0];
    assert_eq!(grh_entry["assumes_grh"], json!(true));
    assert_eq!(grh_entry["unconditional"], json!(false));
    assert!(grh_entry["preconditions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "assumes_GRH"));
    assert!(
        grh_entry["usability_warning"].is_null(),
        "GRH dependency must not become a usability warning: {:?}",
        grh_entry["usability_warning"]
    );
    let target_filters = ToolkitSearchFilters {
        target_shift_regime: Some("reflected_all_even_N".into()),
        ..Default::default()
    };
    let grh_target = loaded
        .search_with_filters(
            "MajorArcGRH",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            false,
            5,
            0,
            &target_filters,
        )
        .expect("GRH target search");
    assert!(
        grh_target["entries"][0]["usability_warning"].is_null(),
        "GRH dependency must not become a usability warning under a large-shift target: {:?}",
        grh_target["entries"][0]["usability_warning"]
    );
    let fixed_target = loaded
        .search_with_filters(
            "ReflectedCorrelationKitCore",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            true,
            5,
            0,
            &target_filters,
        )
        .expect("fixed-shift target search");
    let fixed_entry = &fixed_target["entries"][0];
    let fixed_warning = fixed_entry["usability_warning"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        fixed_warning.contains("fixed-shift"),
        "targeted search must warn on fixed-shift hit: {fixed_warning}"
    );
    let finite_only_target = loaded
        .search_with_filters(
            "VaughanHeathBrownKitCore",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            true,
            5,
            0,
            &target_filters,
        )
        .expect("finite-only target search");
    assert!(finite_only_target["entries"][0]["usability_warning"].is_null());

    let report = json!({
        "schema": "r6_toolkit_snapshot_search_evidence",
        "snapshot_path": snapshot_path,
        "revision": revision,
        "schema_version": loaded.schema_version,
        "source_repo": loaded.source_repo,
        "entry_count": loaded.entries.len(),
        "kind_counts": kind_counts,
        "expected_nine_kits": NINE_KITS.iter().map(|kit| json!({
            "id": kit.id, "import": kit.import, "stage": kit.stage, "symbols_len": kit.symbols
        })).collect::<Vec<_>>(),
        "exact_hits": exact_hits,
        "broad_queries": broad,
        "only_importable_leakage": leakage_total,
        "checks": {
            "nine_exact_hits_ranked_first": true,
            "only_importable_zero_leakage": leakage_total == 0,
            "precondition_fields_present_on_all_nine": true,
            "all_nine_unconditional_and_grh_free": true,
            "grh_dependency_label_no_warning": grh_entry["usability_warning"].is_null(),
            "grh_hit_warning_without_target": grh_entry["usability_warning"],
            "grh_hit_warning_with_unconditional_target": grh_target["entries"][0]["usability_warning"],
            "fixed_shift_hit_warning_with_large_shift_target": fixed_warning,
            "finite_only_hit_has_no_fixed_shift_warning": finite_only_target["entries"][0]["usability_warning"].is_null(),
        },
    });
    let serialized = serde_json::to_string_pretty(&report).expect("serialize evidence report");
    if let Ok(out_path) = std::env::var("R6_TOOLKIT_SEARCH_REPORT") {
        std::fs::write(&out_path, format!("{serialized}\n")).expect("write evidence report");
        println!(
            "R6_TOOLKIT_SEARCH_EVIDENCE written: {out_path} (revision={}, entries={}, leakage={})",
            report["revision"], report["entry_count"], report["only_importable_leakage"]
        );
    } else {
        println!("R6_TOOLKIT_SEARCH_EVIDENCE {serialized}");
    }
}

/// Schema v2 fixture sliced from the fresh full snapshot built from toolkit
/// `main@313cf0d` (`examples/toolkit_snapshot.rs --revision 313cf0d...`):
/// the nine merged self-developed parity kits, the GRH-assuming `MajorArcGRH`
/// kit, one barrier row and one literature row.  The kit rows carry the
/// preconditions metadata emitted by the snapshot builder.
const NINE_KITS_FIXTURE: &str = r###"{"schema_version":2,"revision":"313cf0d620dbe3d68b5f496845ea1b19b77d7eb4","source_repo":"https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit","lean_toolchain":"leanprover/lean4:v4.36.0","mathlib_rev":"fc4f59e577feb1a4956671bc04ac18aaaf8cd842","entries":[{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"VaughanHeathBrownKitCore","import":"GoldbachCircleToolkit.VaughanHeathBrownKitCore","imports":["Mathlib.NumberTheory.ArithmeticFunction.VonMangoldt","Mathlib.NumberTheory.Divisors","Mathlib.Tactic"],"kind":"kit","path":"lean/GoldbachCircleToolkit/VaughanHeathBrownKitCore.lean","preconditions":["finite_sum_unconditional"],"references":["docs/attribution.d/VaughanHeathBrownKitCore.md"],"source_kind":"lean","stage":"verify","summary":"Pure-Mathlib unconditional Vaughan identity and finite weighted-sum machinery: arithmetic-function Dirichlet-convolution identity, truncation support, finite short/Type I/Type II decomposition, and explicit double-sum reindexings of the Type I divisor sum and the Type II bilinear convolution sum for direct Cauchy-Schwarz / large-sieve use.","symbols":["GoldbachCircleToolkit.VaughanHeathBrownKitCore.trunc","GoldbachCircleToolkit.VaughanHeathBrownKitCore.trunc_apply_of_le","GoldbachCircleToolkit.VaughanHeathBrownKitCore.trunc_apply_of_gt","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_identity","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanShortTerm","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeISum","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeI2Sum","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeIISum","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanShortTerm_eq","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeI_eq","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeI2_eq","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughanTypeII_eq","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_typeI_double_sum","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_typeII_double_sum","GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_finite_sum"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"LargeSieveDispersionKitCore","import":"GoldbachCircleToolkit.LargeSieveDispersionKitCore","imports":["Mathlib.Analysis.Complex.Basic","Mathlib.Algebra.Order.BigOperators.Ring.Finset","Mathlib.Algebra.BigOperators.Group.Finset.Basic","Mathlib.Tactic"],"kind":"kit","path":"lean/GoldbachCircleToolkit/LargeSieveDispersionKitCore.lean","preconditions":["finite_sum_unconditional"],"references":["lean/Examples/LargeSieveDispersionKitCoreDemo.lean","docs/attribution.d/LargeSieveDispersionKitCore.md"],"source_kind":"lean","stage":"harmonic","summary":"Pure-Mathlib finite-dimensional analytic engines for the large sieve and dispersion method: the L2 duality principle for a finite complex matrix and its conjugate transpose, the Schur test with row and column absolute-sum bounds, the Halasz-Montgomery large-values inequality with diagonal/off-diagonal and max-row-sum scalar corollaries, and the bilinear dispersion Cauchy-Schwarz bound with an exact row-energy identity. All statements are finite-sum, unconditional, and assume no analytic hypothesis.","symbols":["GoldbachCircleToolkit.LargeSieveDispersion.gramEntry","GoldbachCircleToolkit.LargeSieveDispersion.largeValueSet","GoldbachCircleToolkit.LargeSieveDispersion.gramEntry_apply","GoldbachCircleToolkit.LargeSieveDispersion.mem_largeValueSet","GoldbachCircleToolkit.LargeSieveDispersion.duality_principle_l2","GoldbachCircleToolkit.LargeSieveDispersion.schur_test_l2","GoldbachCircleToolkit.LargeSieveDispersion.halasz_montgomery_large_values","GoldbachCircleToolkit.LargeSieveDispersion.halasz_montgomery_offdiag_split","GoldbachCircleToolkit.LargeSieveDispersion.halasz_montgomery_row_max","GoldbachCircleToolkit.LargeSieveDispersion.halasz_montgomery_diag_offdiag","GoldbachCircleToolkit.LargeSieveDispersion.bilinear_dispersion_energy_eq","GoldbachCircleToolkit.LargeSieveDispersion.bilinear_dispersion_bound"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite","fixed_shift"],"assumes_grh":false,"id":"ReflectedCorrelationKitCore","import":"GoldbachCircleToolkit.ReflectedCorrelationKitCore","imports":["Mathlib.Algebra.BigOperators.Intervals","Mathlib.Analysis.SpecialFunctions.Log.Basic","Mathlib.Data.Nat.Factorization.Divisors","Mathlib.NumberTheory.ArithmeticFunction.Moebius","Mathlib.Tactic.Linarith","Mathlib.Tactic.Ring"],"kind":"kit","path":"lean/GoldbachCircleToolkit/ReflectedCorrelationKitCore.lean","preconditions":["finite_sum_unconditional"],"references":["lean/Examples/ReflectedCorrelationKitCoreDemo.lean","docs/attribution.d/ReflectedCorrelationKitCore.md"],"source_kind":"lean","stage":"explicit-bounds","summary":"Unconditional pure-Mathlib finite identities for reflected correlation sums over (0, N): reflection symmetry, even/odd decomposition with parity-stable reflection, modulo-six residue-class partition and pairing, exact gcd-slice reindexing k = d * m with gcd(m, N/d) = 1, a Möbius inversion expansion of the coprimality indicator, and discrete summation by parts removing a logarithmic weight with an explicit B * log M error bound.","symbols":["GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum","GoldbachCircleToolkit.ReflectedCorrelation.sum_reflect_comm","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_comm","GoldbachCircleToolkit.ReflectedCorrelation.evenPart","GoldbachCircleToolkit.ReflectedCorrelation.oddPart","GoldbachCircleToolkit.ReflectedCorrelation.mem_evenPart","GoldbachCircleToolkit.ReflectedCorrelation.mem_oddPart","GoldbachCircleToolkit.ReflectedCorrelation.evenPart_reflect_mem","GoldbachCircleToolkit.ReflectedCorrelation.oddPart_reflect_mem","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_even_odd_split","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_evenPart_comm","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_oddPart_comm","GoldbachCircleToolkit.ReflectedCorrelation.residueClass","GoldbachCircleToolkit.ReflectedCorrelation.mem_residueClass","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_partition_mod_six","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_partition_mod","GoldbachCircleToolkit.ReflectedCorrelation.residueClass_reflect_mem","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_residueClass_reflect","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_mod_six_pairing","GoldbachCircleToolkit.ReflectedCorrelation.gcdSlice","GoldbachCircleToolkit.ReflectedCorrelation.coprimeIndex","GoldbachCircleToolkit.ReflectedCorrelation.coprimeIndex_sum_eq_gcdSlice","GoldbachCircleToolkit.ReflectedCorrelation.reflected_gcd_slice_identity","GoldbachCircleToolkit.ReflectedCorrelation.divisors_filter_dvd_eq_gcd","GoldbachCircleToolkit.ReflectedCorrelation.sum_moebius_divisors_eq_ite","GoldbachCircleToolkit.ReflectedCorrelation.coprime_indicator_eq_sum_moebius_int","GoldbachCircleToolkit.ReflectedCorrelation.coprime_indicator_eq_sum_moebius","GoldbachCircleToolkit.ReflectedCorrelation.reflectedSum_eq_coprime_indicator","GoldbachCircleToolkit.ReflectedCorrelation.reflected_coprime_mobius_expansion","GoldbachCircleToolkit.ReflectedCorrelation.prefixSum","GoldbachCircleToolkit.ReflectedCorrelation.abel_summation_aux","GoldbachCircleToolkit.ReflectedCorrelation.abel_summation_reflected_unweight","GoldbachCircleToolkit.ReflectedCorrelation.abel_summation_reflected_unweight_bound"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"VaughanLargeSieveBridgeKitCore","import":"GoldbachCircleToolkit.VaughanLargeSieveBridgeKitCore","imports":["GoldbachCircleToolkit.VaughanHeathBrownKitCore","GoldbachCircleToolkit.LargeSieveDispersionKitCore","Mathlib.Algebra.BigOperators.Intervals","Mathlib.Analysis.Complex.Basic","Mathlib.Tactic"],"kind":"kit","path":"lean/GoldbachCircleToolkit/VaughanLargeSieveBridgeKitCore.lean","preconditions":["finite_sum_unconditional","requires_inner_bound_input"],"references":["lean/Examples/VaughanLargeSieveBridgeKitCoreDemo.lean","docs/attribution.d/VaughanLargeSieveBridgeKitCore.md"],"source_kind":"lean","stage":"harmonic","summary":"Pure-Mathlib bridge from the finite Vaughan Type I/II decomposition to the large sieve, bilinear dispersion, and Halasz-Montgomery large-values engines: the Type I outer norm bound with |mu| <= 1 and an inner-bound wrapper, exact regrouping of the Type II triple sum into the bilinear sum with divisor-convolution coefficient b_V(v) = sum_{k | v, k > V} Lambda(k), bilinear dispersion bounds for the rectangle kernel [u v <= N] F(uv) in Gram and row-energy forms with the Moebius square mass bounded by the range cardinality, an exact dyadic block decomposition with an explicit (Nat.log 2 N + 1) weighted-energy dispersion bound, and a Type II Halasz-Montgomery large-values interface through the frequency matrix and large-value set. All statements are finite, unconditional, and use standard axioms only.","symbols":["GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIComplex","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeI_norm_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeI_norm_bound_expanded","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeI_bound_of_inner_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeI_ofReal","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIITriple","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIDivisorCoeff","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIBilinear","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIKernel","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_bilinear_regroup","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_ofReal","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_dispersion_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_dispersion_bound_card","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_energy_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_energy_bound_card","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanDyadicBlock","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIDyadicSet","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIDyadicBlock","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_dyadic_decomposition","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_dyadic_dispersion_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIIFrequencyMatrix","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughanTypeIILargeValueSet","GoldbachCircleToolkit.VaughanLargeSieveBridge.mem_vaughanTypeIILargeValueSet","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_large_values_bound","GoldbachCircleToolkit.VaughanLargeSieveBridge.vaughan_typeII_large_values_bound_card"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"HeathBrownIdentityKitCore","import":"GoldbachCircleToolkit.HeathBrownIdentityKitCore","imports":["Mathlib.NumberTheory.ArithmeticFunction.VonMangoldt","Mathlib.NumberTheory.Divisors","Mathlib.Tactic","GoldbachCircleToolkit.VaughanHeathBrownKitCore"],"kind":"kit","path":"lean/GoldbachCircleToolkit/HeathBrownIdentityKitCore.lean","preconditions":["finite_sum_unconditional"],"references":["lean/Examples/HeathBrownIdentityKitCoreDemo.lean","docs/attribution.d/HeathBrownIdentityKitCore.md"],"source_kind":"lean","stage":"sieve-linnik","summary":"Pure-Mathlib Heath-Brown identity core for the von Mangoldt function on the Dirichlet convolution ring ArithmeticFunction Real: the general K >= 1 decomposition of Lambda into the truncated Mobius powers M_U^j * zeta^(j-1) * log plus the remainder (mu - M_U)^K * zeta^(K-1) * log, explicit K = 2 and K = 3 expansions, support vanishing of the remainder below (U + 1)^K, and the weighted finite-sum decomposition with and without the remainder. The truncated Mobius function is the public trunc of VaughanHeathBrownKitCore; the remainder is the log form (the Lambda form with the factor (-1)^K is false; a numeric counterexample and the correction are documented in the module and attribution shards).","symbols":["GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_identity","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_k2_identity","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_k3_identity","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_remainder_zero_of_lt","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_remainder_zero_of_lt_log","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_finite_sum","GoldbachCircleToolkit.HeathBrownIdentity.heath_brown_finite_sum_of_lt"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"HarmanBuchstabSieveKitCore","import":"GoldbachCircleToolkit.HarmanBuchstabSieveKitCore","imports":["Mathlib.Algebra.BigOperators.Intervals","Mathlib.Data.Nat.Prime.Basic","Mathlib.Tactic"],"kind":"kit","path":"lean/GoldbachCircleToolkit/HarmanBuchstabSieveKitCore.lean","preconditions":["finite_sum_unconditional","requires_nonnegative_weight","requires_good_role_error_input"],"references":["lean/Examples/HarmanBuchstabSieveKitCoreDemo.lean","docs/attribution.d/HarmanBuchstabSieveKitCore.md"],"source_kind":"lean","stage":"sieve-linnik","summary":"Pure-Mathlib finite weighted Harman-Buchstab sieve kit: the rough sieve sum sieveSum A w z, the exact finite Buchstab identity partitioning newly sifted elements by unique minimal prime factor, its explicit two-step expansion S(A,w,z2) = S(A,w,z1) - sum_p S(A_p,w,z1) + sum_{z1 <= q < p < z2} S(A_{pq},w,q), the Harman role split by an arbitrary decidable predicate with an explicitly nonnegative discarded remainder, the role-decomposition lower bound obtained by discarding that remainder, and the comparison principle S(A,w,z2) >= S(A,w*,z2) - discarded(w*) - E from controlled good-role/base errors. All statements are finite and unconditional with standard axioms only.","symbols":["GoldbachCircleToolkit.HarmanBuchstabSieve.rough","GoldbachCircleToolkit.HarmanBuchstabSieve.sieveSum","GoldbachCircleToolkit.HarmanBuchstabSieve.siftedPart","GoldbachCircleToolkit.HarmanBuchstabSieve.multiplesPart","GoldbachCircleToolkit.HarmanBuchstabSieve.rough_iff","GoldbachCircleToolkit.HarmanBuchstabSieve.rough_mono","GoldbachCircleToolkit.HarmanBuchstabSieve.sieveSum_eq_sum_filter","GoldbachCircleToolkit.HarmanBuchstabSieve.sieveSum_sub_sieveSum","GoldbachCircleToolkit.HarmanBuchstabSieve.rough_sdiff_iff","GoldbachCircleToolkit.HarmanBuchstabSieve.sum_rough_diff_eq_prime_fibers","GoldbachCircleToolkit.HarmanBuchstabSieve.sieveSum_multiplesPart_prime","GoldbachCircleToolkit.HarmanBuchstabSieve.buchstab_identity_finset","GoldbachCircleToolkit.HarmanBuchstabSieve.multiplesPart_multiplesPart","GoldbachCircleToolkit.HarmanBuchstabSieve.sum_step_expand","GoldbachCircleToolkit.HarmanBuchstabSieve.two_step_double_sum_reindex","GoldbachCircleToolkit.HarmanBuchstabSieve.buchstab_two_step_identity","GoldbachCircleToolkit.HarmanBuchstabSieve.goodPrimes","GoldbachCircleToolkit.HarmanBuchstabSieve.badPrimes","GoldbachCircleToolkit.HarmanBuchstabSieve.harmanDiscarded","GoldbachCircleToolkit.HarmanBuchstabSieve.sum_over_primes_split","GoldbachCircleToolkit.HarmanBuchstabSieve.harman_role_split_identity","GoldbachCircleToolkit.HarmanBuchstabSieve.sieveSum_nonneg","GoldbachCircleToolkit.HarmanBuchstabSieve.harmanDiscarded_nonneg","GoldbachCircleToolkit.HarmanBuchstabSieve.harman_role_decomposition_lower_bound","GoldbachCircleToolkit.HarmanBuchstabSieve.harman_comparison_lower_bound"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"TrilinearBilinearDispersionKitCore","import":"GoldbachCircleToolkit.TrilinearBilinearDispersionKitCore","imports":["Mathlib.Analysis.Complex.Basic","Mathlib.Algebra.Order.BigOperators.Ring.Finset","Mathlib.Algebra.BigOperators.Group.Finset.Sigma","Mathlib.Data.Finset.Erase","Mathlib.Tactic","GoldbachCircleToolkit.LargeSieveDispersionKitCore"],"kind":"kit","path":"lean/GoldbachCircleToolkit/TrilinearBilinearDispersionKitCore.lean","preconditions":["finite_sum_unconditional"],"references":["lean/Examples/TrilinearBilinearDispersionKitCoreDemo.lean","docs/attribution.d/TrilinearBilinearDispersionKitCore.md"],"source_kind":"lean","stage":"harmonic","summary":"Pure-Mathlib finite trilinear Type III machinery built on LargeSieveDispersionKitCore: two exact regrouping identities (triple sums as bilinear sums over (alpha, beta x gamma) and (alpha x beta, gamma)), the trilinear dispersion Cauchy-Schwarz bound with the row-correlation kernel, an iterated fourth-power energy bound with the quadruple correlation kernel and its explicit diagonal/off-diagonal split, and the hyperbolic product-support specialization K(x,y,z) = [x*y*z <= N] F(x*y*z). All statements are finite, unconditional, and use standard axioms only.","symbols":["GoldbachCircleToolkit.TrilinearDispersion.trilinearCorrelation","GoldbachCircleToolkit.TrilinearDispersion.hyperbolicProductKernel","GoldbachCircleToolkit.TrilinearDispersion.trilinear_sum_regroup_first","GoldbachCircleToolkit.TrilinearDispersion.trilinear_sum_regroup_pair","GoldbachCircleToolkit.TrilinearDispersion.trilinear_dispersion_bound","GoldbachCircleToolkit.TrilinearDispersion.iterated_bilinear_dispersion_fourth_pow","GoldbachCircleToolkit.TrilinearDispersion.trilinear_dispersion_diag_offdiag_split","GoldbachCircleToolkit.TrilinearDispersion.trilinear_hyperbolic_dispersion_bound"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite"],"assumes_grh":false,"id":"BombieriVinogradovLevelKitCore","import":"GoldbachCircleToolkit.BombieriVinogradovLevelKitCore","imports":["Mathlib.Algebra.BigOperators.Intervals","Mathlib.Algebra.Order.BigOperators.Ring.Finset","Mathlib.Analysis.Normed.Field.Basic","Mathlib.Analysis.Real.Sqrt","Mathlib.Data.Nat.Log","Mathlib.Tactic"],"kind":"kit","path":"lean/GoldbachCircleToolkit/BombieriVinogradovLevelKitCore.lean","preconditions":["finite_sum_unconditional","requires_ap_error_input"],"references":["lean/Examples/BombieriVinogradovLevelKitCoreDemo.lean","docs/attribution.d/BombieriVinogradovLevelKitCore.md"],"source_kind":"lean","stage":"residue","summary":"Pure-Mathlib finite interface for the Bombieri-Vinogradov distribution level: arithmetic-progression errors with a supplied main term, maximal reduced-residue errors via Finset.sup' (default 0 for the empty q = 0 case), accumulated error over q in [1, Q], weighted remainder bounds with a constant specialization, the exact dyadic block decomposition of [1, Q] with uniform and summed block bounds, a truncated Type I convolution model with unit and gcd congruence reductions, exact error rearrangement and accumulated distribution bound, and the weighted Cauchy-Schwarz L1/L2 transfer with square-root and unit-weight corollaries. All statements are finite and unconditional; no GRH, conjecture, or analytic estimate is assumed.","symbols":["GoldbachCircleToolkit.BombieriVinogradovLevel.reducedResidues","GoldbachCircleToolkit.BombieriVinogradovLevel.apError","GoldbachCircleToolkit.BombieriVinogradovLevel.apMaxError","GoldbachCircleToolkit.BombieriVinogradovLevel.bvAverageError","GoldbachCircleToolkit.BombieriVinogradovLevel.reducedResidues_nonempty","GoldbachCircleToolkit.BombieriVinogradovLevel.coprime_mod","GoldbachCircleToolkit.BombieriVinogradovLevel.apMaxError_nonneg","GoldbachCircleToolkit.BombieriVinogradovLevel.apError_abs_le_apMaxError","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_weighted_remainder_bound","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_weighted_remainder_bound_const","GoldbachCircleToolkit.BombieriVinogradovLevel.bvDyadicBlock","GoldbachCircleToolkit.BombieriVinogradovLevel.bvDyadicBlock_disjoint","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_dyadic_biUnion","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_dyadic_level_decomposition","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_dyadic_level_uniform_bound","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_dyadic_level_sum_bound","GoldbachCircleToolkit.BombieriVinogradovLevel.typeIConv","GoldbachCircleToolkit.BombieriVinogradovLevel.typeIInnerSum","GoldbachCircleToolkit.BombieriVinogradovLevel.typeIApSum","GoldbachCircleToolkit.BombieriVinogradovLevel.typeI_ap_sum_eq","GoldbachCircleToolkit.BombieriVinogradovLevel.typeI_congruence_coprime","GoldbachCircleToolkit.BombieriVinogradovLevel.typeI_congruence_cancel","GoldbachCircleToolkit.BombieriVinogradovLevel.typeI_congruence_none","GoldbachCircleToolkit.BombieriVinogradovLevel.typeIInnerSum_eq_apSum","GoldbachCircleToolkit.BombieriVinogradovLevel.typeIMainTerm","GoldbachCircleToolkit.BombieriVinogradovLevel.typeI_apError_eq","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_typeI_level_reduction","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_typeI_level_reduction_const","GoldbachCircleToolkit.BombieriVinogradovLevel.bvWeightedL1Error","GoldbachCircleToolkit.BombieriVinogradovLevel.bvWeightedL2Energy","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_cauchy_schwarz_l2_transfer","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_l1_le_sqrt_l2","GoldbachCircleToolkit.BombieriVinogradovLevel.bv_l1_le_sqrt_card_mul_l2"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["all_finite","major_arc_local"],"assumes_grh":false,"id":"SiegelWalfiszMajorArcKitCore","import":"GoldbachCircleToolkit.SiegelWalfiszMajorArcKitCore","imports":["Mathlib.Algebra.BigOperators.Module","Mathlib.Analysis.Complex.Trigonometric","Mathlib.Analysis.SpecialFunctions.Trigonometric.Basic","Mathlib.Data.Nat.Totient","Mathlib.NumberTheory.ArithmeticFunction.Moebius","GoldbachCircleToolkit.CoprimeRamanujanExponentialKit"],"kind":"kit","path":"lean/GoldbachCircleToolkit/SiegelWalfiszMajorArcKitCore.lean","preconditions":["finite_sum_unconditional","requires_ap_error_input","requires_tail_bound_input"],"references":["lean/Examples/SiegelWalfiszMajorArcKitCoreDemo.lean","docs/attribution.d/SiegelWalfiszMajorArcKitCore.md"],"source_kind":"lean","stage":"major-arcs","summary":"Pure-Mathlib unconditional finite Siegel-Walfisz major-arc kit: the local model (mu(q)/phi(q)) v(beta) with explicit pointwise error on a finite frequency set, major/minor Finset partition and quadratic product replacement bounds, reduced-residue Ramanujan-sum orthogonality, conjugate symmetry, reality and totient bound built on CoprimeRamanujan.ramanujanSum, the singular-factor split of the local model, an unconditional Abel-summation transfer from arithmetic-progression errors plus a non-reduced tail bound to ||S(a/q + beta) - model|| <= phi(q) E (1 + X B) + T (1 + X B), and finite L2 energy comparison and reverse-triangle bounds. All statements are finite, unconditional, and use standard kernel foundations only.","symbols":["GoldbachCircleToolkit.SiegelWalfiszMajorArc.arcPhase","GoldbachCircleToolkit.SiegelWalfiszMajorArc.expSum","GoldbachCircleToolkit.SiegelWalfiszMajorArc.archimedeanSum","GoldbachCircleToolkit.SiegelWalfiszMajorArc.apCount","GoldbachCircleToolkit.SiegelWalfiszMajorArc.apExpSum","GoldbachCircleToolkit.SiegelWalfiszMajorArc.majorArcLocalModel","GoldbachCircleToolkit.SiegelWalfiszMajorArc.majorArcLocalDiff","GoldbachCircleToolkit.SiegelWalfiszMajorArc.majorSet","GoldbachCircleToolkit.SiegelWalfiszMajorArc.minorSet","GoldbachCircleToolkit.SiegelWalfiszMajorArc.arcEnergy","GoldbachCircleToolkit.SiegelWalfiszMajorArc.major_minor_exact_partition","GoldbachCircleToolkit.SiegelWalfiszMajorArc.major_minor_triangle_bound","GoldbachCircleToolkit.SiegelWalfiszMajorArc.ramanujan_sum_orthogonality_mod_q","GoldbachCircleToolkit.SiegelWalfiszMajorArc.major_arc_singular_factor_split","GoldbachCircleToolkit.SiegelWalfiszMajorArc.siegel_walfisz_ap_to_exp_sum_transfer","GoldbachCircleToolkit.SiegelWalfiszMajorArc.major_arc_l2_energy_comparison","GoldbachCircleToolkit.SiegelWalfiszMajorArc.major_arc_l2_energy_comparison_reverse"],"unconditional":true,"usability_warning":null},{"applicable_shift_regimes":["major_arc_local"],"assumes_grh":true,"id":"MajorArcGRH","import":"TwistedPrimeSumGRH.MajorArcGRH","imports":["TwistedPrimeSumGRH.TwistedPrimeSumGRH"],"kind":"kit","path":"lean/TwistedPrimeSumGRH/MajorArcGRH.lean","preconditions":["assumes_GRH"],"references":["docs/research/MAJOR_ARCS_GRH.md","docs/twisted_prime_sums_api.json","skills/twisted-prime-sums/SKILL.md"],"source_kind":"lean","stage":"explicit-bounds","summary":"GRH 主弧积分：S₁S₂ 换模型的积分误差、奇异积分、二元主项 ρ(m)·Σμ²c_q/φ²（Λ 与 θ 两版）","symbols":["major_arc_integral_prime","major_arc_binary_prime","singular_integral","model_Ico"],"unconditional":false,"usability_warning":null},{"category":"parity-sieve","id":"B01-rough-pigeonhole","kind":"barrier","quantitative_barrier":"线性筛在任意分布水平 θ < 1 下均严格失败，在 θ = 1 时恰好 1:1 打平（奇偶性极限）。","status":"blocked","summary":"数值上 u=3 时素数占比达 1.29 > 1/2，但证明要求「N-p 粗糙的素数个数」严格多于「N-q1q2 粗糙的半素数个数」。","tags":["sieve","parity","rough","linear-sieve"],"title":"粗糙整数对抽屉原理（n 与 N-n 均无小于 N^(1/u) 的素因子）"},{"audit_status":"VERIFIED_WITH_CAVEATS","digest_path":"docs/literature/digests/axiommath-2026-erh-totally-real-lean.md","domains":["zero-density-grh","formalization-lean4"],"hypotheses":["conditional-other"],"id":"axiommath-2026-erh-totally-real-lean","key_results":["Exports 7 public nonvanishing theorems in main.lean (namespace LiteratureERH) on 1/2 < Re s for pole-removed entireRayHeckeL (not gamma-completed): totallyReal_normTwist, totallyReal_poleRemovedZeta, totallyReal_uniformSign, cm_normTwist, cm_poleRemovedZeta, centralConj_normTwist, and centralConj_poleRemovedZeta.","Strictly isolates all 3 external mathematical axioms in external.lean (alongside standard [propext, Classical.choice, Quot.sound]): External.averagedColmez (Yuan-Zhang, Ann. of Math. 187 (2018) Thm 1.1 + 2023 Erratum), External.dasguptaKakde (Dasgupta-Kakde, Ann. of Math. 197 (2023) Thm 1.3 eq. (6)), and External.dkswDyadicUnits (Dasgupta-Kakde-Silliman-Wang, arXiv:2310.16399v1 Thm 1.1 eq. (3)).","Uses leanprover/lean4:v4.36.0 (exact match to this repository's Lean toolchain), Apache-2.0 license, Mathlib rev fc4f59e577feb1a4956671bc04ac18aaaf8cd842, and AxiomMath/DedekindZetaZeroFree rev 15f9d0d31f2336fbc38f8c111e8d3b46e337bfe4 across 2,613 .lean files; paired with companion LaTeX repo AxiomMath/erh-preprint (commit 529cccf451fb)."],"kind":"literature","methods":["lean4-formalization","explicit-formula-zeros","mellin-plancherel"],"provenance_tier":"FORMAL_CODE_TOOL","related_barriers":["B09-grh-pointwise-single-log-gap","B10-even-odd-character-covariance","B11-beyond-grh-zero-conjectures"],"related_toolkit_modules":["GRH_EXPLICIT_BOUNDS","build_grh_stub","DirichletLRightHalfPlaneKit","COMMUNITY_TOOLS_CATALOG","PARITY_BARRIERS_AND_2026_ROUTES"],"summary":"Axiom Math 开源（Apache-2.0）的 2,613 文件 Lean v4.36.0 形式化仓（工具链与本仓完全一致），在隔离于 external.lean 的 3 条文献公理（Yuan-Zhang 平均 Colmez、Dasgupta-Kakde 奇素数与 DKSW 2-adic Brumer-Stark）下导出 7 条全实/CM/中心共轭域非零定理；本次核查未在本地编译 2,613 文件。","title":"The extended Riemann hypothesis for totally real fields (Lean 4)","track":"frontier","unrefereed":true,"year":2026}]}"###;
const NINE_KITS_REVISION: &str = "313cf0d620dbe3d68b5f496845ea1b19b77d7eb4";

#[test]
fn nine_merged_kits_have_exact_hits_preconditions_and_zero_leakage() {
    let loaded = ToolkitCatalog::from_json_str(NINE_KITS_FIXTURE)
        .expect("ToolkitCatalog accepts the 313cf0d nine-kit v2 fixture");
    assert_eq!(loaded.schema_version, 2);
    assert_eq!(loaded.revision.as_deref(), Some(NINE_KITS_REVISION));
    assert_eq!(
        loaded.source_repo.as_deref(),
        Some("https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit")
    );

    for ExpectedKit {
        id,
        import: module,
        stage,
        symbols,
        preconditions: expected_preconditions,
        regimes: expected_regimes,
    } in NINE_KITS
    {
        for only_importable in [false, true] {
            let result = loaded
                .search(
                    id,
                    None,
                    None,
                    &SignatureIndex::default(),
                    None,
                    None,
                    None,
                    only_importable,
                    10,
                    0,
                )
                .unwrap_or_else(|error| panic!("exact search for {id} failed: {error}"));
            let entries = result["entries"].as_array().expect("entries");
            let exact_matches = entries.iter().filter(|entry| entry["id"] == id).count();
            assert_eq!(
                exact_matches, 1,
                "exactly one exact-id row for {id} with only_importable={only_importable}"
            );
            assert_eq!(
                entries[0]["id"], id,
                "the exact-id row for {id} must rank first"
            );
            let entry = &entries[0];
            assert_eq!(entry["kind"], "kit");
            assert_eq!(entry["import"], module, "import of {id}");
            assert_eq!(entry["stage"], stage, "stage of {id}");
            assert_eq!(
                entry["symbols"].as_array().map(Vec::len),
                Some(symbols),
                "symbol count for {id}"
            );
            assert_eq!(entry["unconditional"], json!(true), "{id} unconditional");
            assert_eq!(entry["assumes_grh"], json!(false), "{id} GRH-free");
            let preconditions = entry["preconditions"]
                .as_array()
                .expect("preconditions array")
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            for expected in expected_preconditions {
                assert!(
                    preconditions.iter().any(|value| value == expected),
                    "{id} preconditions {preconditions:?} must contain {expected}"
                );
            }
            let regimes = entry["applicable_shift_regimes"]
                .as_array()
                .expect("applicable_shift_regimes array")
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            for expected in expected_regimes {
                assert!(
                    regimes.iter().any(|value| value == expected),
                    "{id} applicable_shift_regimes {regimes:?} must contain {expected}"
                );
            }
            assert!(
                entry["usability_warning"].is_null(),
                "{id}: exact lookup without a query target must not warn"
            );
            if only_importable {
                for returned in entries {
                    assert_eq!(
                        returned["kind"], "kit",
                        "only_importable=true leaked a non-kit row for {id}"
                    );
                    assert!(
                        matches!(
                            returned["reuse_mode"].as_str(),
                            Some("reference_or_request_import") | Some("direct_import")
                        ),
                        "only_importable=true leaked reuse_mode {:?} for {id}",
                        returned["reuse_mode"]
                    );
                }
            }
        }
    }

    // Unfiltered broad query must see the real non-kit rows in the fixture;
    // only_importable=true must return kits only (zero barrier/literature leakage).
    let unfiltered = loaded
        .search(
            "parity",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            false,
            20,
            0,
        )
        .expect("unfiltered broad search");
    let unfiltered_entries = unfiltered["entries"].as_array().expect("entries");
    assert!(
        unfiltered_entries
            .iter()
            .any(|entry| entry["kind"] != "kit"),
        "fixture must contain a matching non-kit row for the leakage check"
    );
    for query in [
        "parity",
        "sieve",
        "Vaughan",
        "dispersion",
        "reflected",
        "major arc",
        "Harman",
        "Bombieri",
        "Siegel",
    ] {
        let importable = loaded
            .search(
                query,
                None,
                None,
                &SignatureIndex::default(),
                None,
                None,
                None,
                true,
                20,
                0,
            )
            .unwrap_or_else(|error| panic!("importable search for {query} failed: {error}"));
        for entry in importable["entries"].as_array().expect("entries") {
            assert_eq!(
                entry["kind"], "kit",
                "only_importable=true leaked a non-kit row for query '{query}'"
            );
            assert!(matches!(
                entry["reuse_mode"].as_str(),
                Some("reference_or_request_import") | Some("direct_import")
            ));
        }
    }

    // Backward compatibility: the older five-kit fixture (built before the
    // precondition fields existed) still loads and derives the metadata.
    let legacy = ToolkitCatalog::from_json_str(FIVE_KITS_FIXTURE)
        .expect("ToolkitCatalog accepts the legacy 737ed3e five-kit fixture");
    for (id, _, _, _) in EXPECTED_KITS {
        let entry = legacy
            .entries
            .iter()
            .find(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(id))
            .unwrap_or_else(|| panic!("legacy fixture missing {id}"));
        assert_eq!(entry.get("unconditional"), Some(&json!(true)));
        assert_eq!(entry.get("assumes_grh"), Some(&json!(false)));
        let preconditions = entry
            .get("preconditions")
            .and_then(|value| value.as_array())
            .expect("derived preconditions");
        assert!(preconditions
            .iter()
            .any(|value| value.as_str() == Some("finite_sum_unconditional")));
        let regimes = entry
            .get("applicable_shift_regimes")
            .and_then(|value| value.as_array())
            .expect("derived regimes");
        assert!(regimes
            .iter()
            .any(|value| value.as_str() == Some("all_finite")));
    }
    let bridge = legacy
        .entries
        .iter()
        .find(|entry| {
            entry.get("id").and_then(|value| value.as_str())
                == Some("VaughanLargeSieveBridgeKitCore")
        })
        .expect("legacy bridge kit");
    assert!(bridge
        .get("preconditions")
        .and_then(|value| value.as_array())
        .is_some_and(|list| list
            .iter()
            .any(|value| value.as_str() == Some("requires_inner_bound_input"))));

    // Usability warnings: with an unconditional / large-reflected-shift target,
    // a fixed-shift-only kit is flagged; a finite-only unconditional kit is
    // not. GRH/RH are proved locally, so a GRH dependency label is NOT a
    // usability warning.  Without the target no warning is emitted.
    let target = ToolkitSearchFilters {
        target_shift_regime: Some("reflected_all_even_N".into()),
        ..Default::default()
    };
    let grh = loaded
        .search_with_filters(
            "MajorArcGRH",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            true,
            10,
            0,
            &target,
        )
        .expect("GRH target search");
    let grh_hit = &grh["entries"][0];
    assert_eq!(grh_hit["assumes_grh"], json!(true));
    assert_eq!(grh_hit["unconditional"], json!(false));
    assert!(grh_hit["preconditions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value.as_str() == Some("assumes_GRH")));
    assert!(
        grh_hit["usability_warning"].is_null(),
        "GRH dependency must not become a usability warning: {:?}",
        grh_hit["usability_warning"]
    );

    let fixed = loaded
        .search_with_filters(
            "ReflectedCorrelationKitCore",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            true,
            10,
            0,
            &target,
        )
        .expect("fixed-shift target search");
    let fixed_warning = fixed["entries"][0]["usability_warning"]
        .as_str()
        .expect("fixed-shift warning");
    assert!(fixed_warning.contains("fixed-shift"), "{fixed_warning}");

    let finite = loaded
        .search_with_filters(
            "VaughanHeathBrownKitCore",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            true,
            10,
            0,
            &target,
        )
        .expect("finite-only target search");
    assert!(finite["entries"][0]["usability_warning"].is_null());

    let grh_untargeted = loaded
        .search(
            "MajorArcGRH",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            false,
            10,
            0,
        )
        .expect("untargeted GRH search");
    assert!(grh_untargeted["entries"][0]["usability_warning"].is_null());

    // Legacy non-kit entries derive reference-only metadata on load.
    let literature = legacy
        .entries
        .iter()
        .find(|entry| entry.get("kind").and_then(|value| value.as_str()) == Some("literature"))
        .expect("legacy literature row");
    assert_eq!(literature.get("unconditional"), Some(&json!(false)));
    assert!(literature
        .get("preconditions")
        .and_then(|value| value.as_array())
        .is_some_and(|list| list
            .iter()
            .any(|value| value.as_str() == Some("reference_only"))));
}

#[test]
fn eh_and_mixed_eh_grh_hits_still_warn_while_pure_grh_does_not() {
    let raw = json!({
        "schema_version": 2,
        "revision": "b".repeat(40),
        "source_repo": "https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit",
        "lean_toolchain": "leanprover/lean4:v4.36.0",
        "mathlib_rev": null,
        "entries": [
            {
                "kind": "kit",
                "id": "EHOnlyKit",
                "stage": "verify",
                "summary": "Finite interface assuming Elliott-Halberstam.",
                "import": "GoldbachCircleToolkit.EHOnlyKit"
            },
            {
                "kind": "kit",
                "id": "EHGRHKit",
                "stage": "verify",
                "summary": "Finite interface assuming GRH and Elliott-Halberstam.",
                "import": "GoldbachCircleToolkit.EHGRHKit"
            },
            {
                "kind": "kit",
                "id": "GRHOnlyKit",
                "stage": "verify",
                "summary": "Finite interface assuming GRH.",
                "import": "GoldbachCircleToolkit.GRHOnlyKit"
            }
        ]
    })
    .to_string();
    let loaded = ToolkitCatalog::from_json_str(&raw).expect("minimal EH/GRH catalog");
    let filters = ToolkitSearchFilters {
        target_shift_regime: Some("reflected_all_even_N".into()),
        ..Default::default()
    };
    for (id, expected_grh, expected_eh, expected_warning) in [
        ("EHOnlyKit", false, true, true),
        ("EHGRHKit", true, true, true),
        ("GRHOnlyKit", true, false, false),
    ] {
        let result = loaded
            .search_with_filters(
                id,
                None,
                None,
                &SignatureIndex::default(),
                None,
                None,
                None,
                true,
                10,
                0,
                &filters,
            )
            .expect("EH/GRH search");
        let entry = result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .expect("entry present");
        assert_eq!(entry["assumes_grh"], json!(expected_grh), "{id}");
        assert_eq!(entry["unconditional"], json!(false), "{id}");
        let preconditions = entry["preconditions"].as_array().unwrap();
        assert_eq!(
            preconditions
                .iter()
                .any(|value| value.as_str() == Some("assumes_GRH")),
            expected_grh,
            "{id} GRH precondition"
        );
        assert_eq!(
            preconditions
                .iter()
                .any(|value| value.as_str() == Some("assumes_EH")),
            expected_eh,
            "{id} EH precondition"
        );
        if expected_warning {
            let warning = entry["usability_warning"]
                .as_str()
                .unwrap_or_else(|| panic!("{id} must still warn for unproved EH"));
            assert!(
                warning.contains("not marked unconditional"),
                "{id}: {warning}"
            );
        } else {
            assert!(
                entry["usability_warning"].is_null(),
                "{id} pure GRH must not be warned as unusable"
            );
        }
    }
}
