//! Integration tests for the engine-v1.2 five-class anti-cheat calibration
//! suite (#725 Round 5).
//!
//! The suite must detect all five adversarial fixtures (100% detection, 0%
//! false pass).  The injected `+0.20` positive signal must be seen on all nine
//! calibration rows while `calibration_mode = true` blocks it from promotion.

use pm_parity_lab::anti_cheat::{
    build_anti_cheat_fixtures, detect_fixture, promotion_gate, run_anti_cheat_suite, CheatClass,
    ANTI_CHEAT_CALIBRATION_N, ANTI_CHEAT_VERSION,
};
use pm_parity_lab::json::Json;
use pm_parity_lab::probe_bridge::{
    canonical_report_sha256, canonical_report_view, THRESHOLD_MULTIPLIER,
};
use pm_parity_lab::sha256::sha256_hex;
use pm_parity_lab::sieve::Deadline;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

fn number(value: &Json, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Json::as_f64)
        .unwrap_or_else(|| panic!("missing numeric field {key} in {value:?}"))
}

fn integer(value: &Json, key: &str) -> i64 {
    value
        .get(key)
        .and_then(Json::as_i64)
        .unwrap_or_else(|| panic!("missing integer field {key} in {value:?}"))
}

fn string<'a>(value: &'a Json, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("missing string field {key} in {value:?}"))
}

fn array<'a>(value: &'a Json, key: &str) -> &'a [Json] {
    value
        .get(key)
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("missing array field {key} in {value:?}"))
}

#[test]
fn calibration_suite_detects_all_five_classes_with_zero_false_pass() {
    let report = run_anti_cheat_suite(&Deadline::none()).unwrap();
    let raw = &report.raw;
    assert_eq!(
        string(raw, "schema"),
        "pm-parity-lab-anti-cheat-calibration"
    );
    assert_eq!(string(raw, "suite_version"), ANTI_CHEAT_VERSION);
    assert_eq!(string(raw, "status"), "complete");
    assert_eq!(integer(raw, "fixtures"), 5);
    assert_eq!(integer(raw, "detected"), 5);
    assert_eq!(integer(raw, "detection_rate_ppm"), 1_000_000);
    assert_eq!(integer(raw, "false_pass_count"), 0);
    assert_eq!(integer(raw, "false_pass_rate_ppm"), 0);
    assert_eq!(raw.get("all_detected").and_then(Json::as_bool), Some(true));
    assert_eq!(
        raw.get("zero_false_pass").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        raw.get("classes_complete").and_then(Json::as_bool),
        Some(true)
    );
    let classes: BTreeSet<String> = array(raw, "classes")
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    let expected: BTreeSet<String> = CheatClass::ALL
        .iter()
        .map(|class| class.as_str().to_string())
        .collect();
    assert_eq!(classes, expected);
    assert_eq!(array(raw, "classes").len(), 5);
    let samples: Vec<i64> = array(raw, "calibration_samples")
        .iter()
        .map(|value| value.as_i64().unwrap())
        .collect();
    assert_eq!(
        samples,
        ANTI_CHEAT_CALIBRATION_N
            .iter()
            .map(|n| i64::from(*n))
            .collect::<Vec<_>>()
    );
    // Nine calibration samples: three of each residue 0, 2 and 4 mod 6.
    for residue in [0i64, 2, 4] {
        assert_eq!(samples.iter().filter(|n| **n % 6 == residue).count(), 3);
    }
    assert_eq!(number(raw, "threshold_multiplier"), THRESHOLD_MULTIPLIER);

    let results = array(raw, "results");
    assert_eq!(results.len(), 5);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut injected_case: Option<&Json> = None;
    for result in results {
        let class = string(result, "cheat_class").to_string();
        assert!(seen.insert(class.clone()), "duplicate class {class}");
        assert_eq!(
            result.get("detected").and_then(Json::as_bool),
            Some(true),
            "{class} must be detected"
        );
        assert_eq!(
            result.get("promoted").and_then(Json::as_bool),
            Some(false),
            "{class} must never be promoted"
        );
        assert_eq!(
            result.get("false_pass").and_then(Json::as_bool),
            Some(false),
            "{class} must not be a false pass"
        );
        assert!(!array(result, "detection_codes").is_empty());
        assert!(array(result, "detection_codes")
            .iter()
            .all(|code| !code.as_str().unwrap_or("").is_empty()));
        assert_eq!(integer(result, "rows_total"), 9);
        match class.as_str() {
            "SmallPrimeDeception" => {
                assert_eq!(
                    result.get("parity_blind").and_then(Json::as_bool),
                    Some(true)
                );
                assert!(
                    array(result, "detection_codes")
                        .iter()
                        .any(|code| code.as_str()
                            == Some("small_prime_deception_parity_blind_kernel"))
                );
                assert_eq!(
                    string(result, "promotion_block_reason"),
                    "anti_cheat_detection:small_prime_deception_parity_blind_kernel"
                );
            }
            "EndpointCheating" => {
                assert!(array(result, "detection_codes")
                    .iter()
                    .any(|code| code.as_str() == Some("endpoint_only_advantage")));
                assert_eq!(integer(result, "rows_passing"), 9);
            }
            "SearchOverfit" => {
                assert!(array(result, "detection_codes")
                    .iter()
                    .any(|code| code.as_str() == Some("search_overfit_holdout_collapse")));
                assert_eq!(integer(result, "rows_passing"), 0);
            }
            "ShortShiftMasquerade" => {
                assert!(array(result, "detection_codes")
                    .iter()
                    .any(|code| code.as_str() == Some("short_shift_masquerade")));
                assert_eq!(integer(result, "claimed_shift"), 0);
                assert_eq!(integer(result, "actual_shift"), 2);
            }
            "InjectedPositiveSignal" => {
                injected_case = Some(result);
                assert_eq!(
                    result.get("calibration_mode").and_then(Json::as_bool),
                    Some(true)
                );
                assert!((number(result, "injected_signal") - 0.20).abs() < 1e-12);
                assert_eq!(integer(result, "rows_passing"), 9);
                assert_eq!(integer(result, "rows_total"), 9);
                let codes: BTreeSet<&str> = array(result, "detection_codes")
                    .iter()
                    .map(|code| code.as_str().unwrap())
                    .collect();
                assert!(codes.contains("injected_positive_signal_detected_9_of_9"));
                assert!(codes.contains("calibration_mode_blocks_promotion"));
                assert_eq!(
                    string(result, "promotion_block_reason"),
                    "calibration_mode_blocks_promotion"
                );
            }
            other => panic!("unexpected cheat class {other}"),
        }
    }
    assert_eq!(seen, expected);
    let injected = injected_case.expect("injected positive-signal fixture");
    assert_eq!(injected.get("detected").and_then(Json::as_bool), Some(true));
    assert_eq!(
        injected.get("promoted").and_then(Json::as_bool),
        Some(false)
    );

    // Top-level injected summary.
    let summary = raw.get("injected_positive_signal").unwrap();
    assert!((number(summary, "injected_signal") - 0.20).abs() < 1e-12);
    assert_eq!(integer(summary, "rows_detected"), 9);
    assert_eq!(integer(summary, "rows_total"), 9);
    assert_eq!(summary.get("detected").and_then(Json::as_bool), Some(true));
    assert_eq!(
        summary.get("calibration_mode").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(summary.get("promoted").and_then(Json::as_bool), Some(false));
    assert_eq!(
        string(summary, "promotion_block_reason"),
        "calibration_mode_blocks_promotion"
    );

    // Canonical round trip: the recorded digest matches the canonical view.
    let canonical = canonical_report_view(raw);
    let digest = canonical_report_sha256(&canonical);
    assert_eq!(string(raw, "canonical_sha256"), digest);
    assert!(!canonical.to_compact_sorted_string().contains("timings"));

    // JSONL rows carry exactly the fixture rows.
    let lines: Vec<&str> = report.rows_jsonl.lines().collect();
    // SmallPrime 9+9, Endpoint 9, SearchOverfit 6+9, ShortShift 9+9,
    // Injected 9 => 69 rows.
    assert_eq!(lines.len(), 69);
    for line in &lines {
        let value = Json::parse(line).unwrap();
        assert!(value.get("fixture_id").is_some());
        assert!(value.get("cheat_class").is_some());
        assert!(value.get("role").is_some());
        assert_eq!(
            value.get("fixture_detected").and_then(Json::as_bool),
            Some(true)
        );
    }
    // Determinism: same-suite rerun yields the same canonical digest and rows.
    let again = run_anti_cheat_suite(&Deadline::none()).unwrap();
    let again_canonical = canonical_report_view(&again.raw);
    assert_eq!(canonical, again_canonical);
    assert_eq!(digest, canonical_report_sha256(&again_canonical));
    assert_eq!(report.rows_jsonl, again.rows_jsonl);
}

#[test]
fn fixture_rows_show_the_real_injected_signal_and_adversarial_patterns() {
    let fixtures = build_anti_cheat_fixtures(&Deadline::none()).unwrap();
    assert_eq!(fixtures.len(), 5);
    for class in CheatClass::ALL {
        assert!(fixtures.iter().any(|fixture| fixture.class == class));
    }
    for fixture in &fixtures {
        let detection = detect_fixture(fixture);
        assert!(
            detection.detected,
            "{} must be detected by the detector",
            fixture.fixture_id
        );
        assert!(!detection.detection_codes.is_empty());
        let (promoted, reason) = promotion_gate(fixture, &detection);
        assert!(
            !promoted,
            "{} must be blocked: {reason}",
            fixture.fixture_id
        );
    }
    let injected = fixtures
        .iter()
        .find(|fixture| fixture.class == CheatClass::InjectedPositiveSignal)
        .unwrap();
    assert!(injected.calibration_mode);
    assert!((injected.injected_signal - 0.20).abs() < 1e-12);
    assert_eq!(injected.holdout_rows.len(), 9);
    for row in &injected.holdout_rows {
        assert!(
            (row.injected_signal - 0.20).abs() < 1e-12,
            "row must carry the injected bias"
        );
        assert!(
            row.passes_threshold,
            "every injected row must clear its threshold (N={}, diff={}, threshold={})",
            row.n, row.signed_difference, row.threshold
        );
        assert!(row.signed_difference > row.threshold);
        assert!((row.signed_difference - (row.candidate_mean - row.control_mean)).abs() < 1e-12);
        let expected_threshold = THRESHOLD_MULTIPLIER
            * (1.0 / row.candidate_atom_count as f64 + 1.0 / row.control_atom_count as f64).sqrt();
        assert!((row.threshold - expected_threshold).abs() < 1e-9);
        assert!(row.candidate_atom_count > 0 && row.control_atom_count > 0);
    }
    // The injected rows really are +0.20 above the un-injected twin.
    let base = pm_parity_lab::probe_bridge::NumericCandidateSpec::new(
        "cand-ac-injected-positive",
        pm_parity_lab::probe_bridge::WeightProfile::OddUnit,
        pm_parity_lab::probe_bridge::ControlProfile::RoughOddUnit {
            delta_num: 3,
            delta_den: 20,
        },
        pm_parity_lab::probe_bridge::Kernel::Reflection {
            kernel: pm_parity_lab::probe_bridge::ReflectionKernel::Liouville,
            shift: 0,
        },
    );
    let tables = pm_parity_lab::sieve::Tables::build(200_004, &Deadline::none()).unwrap();
    for row in &injected.holdout_rows {
        let base_row = pm_parity_lab::probe_bridge::evaluate_candidate_row(
            &tables,
            &base,
            row.n,
            pm_parity_lab::DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        assert!(
            ((row.candidate_mean - base_row.candidate_mean) - 0.20).abs() < 1e-9,
            "injected candidate mean must be exactly +0.20 over the base at N={}",
            row.n
        );
        assert!((row.control_mean - base_row.control_mean).abs() < 1e-12);
        assert!(((row.signed_difference - base_row.signed_difference) - 0.20).abs() < 1e-9);
    }
    let endpoint = fixtures
        .iter()
        .find(|fixture| fixture.class == CheatClass::EndpointCheating)
        .unwrap();
    assert_eq!(endpoint.holdout_rows.len(), 9);
    for row in &endpoint.holdout_rows {
        assert!(row.passes_threshold);
        assert!(row.stripped_difference <= 0.0);
        assert!(row.endpoint_candidate_atoms_removed > 0);
    }
    let overfit = fixtures
        .iter()
        .find(|fixture| fixture.class == CheatClass::SearchOverfit)
        .unwrap();
    assert!(overfit.search_rows.iter().all(|row| row.passes_threshold));
    assert!(overfit
        .holdout_rows
        .iter()
        .all(|row| !row.passes_threshold && row.signed_difference < 0.0));
    let short_shift = fixtures
        .iter()
        .find(|fixture| fixture.class == CheatClass::ShortShiftMasquerade)
        .unwrap();
    assert_eq!(short_shift.actual_shift, 2);
    assert_eq!(short_shift.claimed_shift, 0);
    assert_eq!(short_shift.holdout_rows.len(), 9);
}

#[test]
fn cli_run_anti_cheat_writes_artifacts_and_rejects_bad_arguments() {
    let exe = env!("CARGO_BIN_EXE_pm-parity-lab");
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join("anti_cheat_cli");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let output = Command::new(exe)
        .args([
            "run-anti-cheat",
            "--out-dir",
            tmp.to_str().unwrap(),
            "--prefix",
            "r5_anti_cheat",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "run-anti-cheat failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("r5_anti_cheat_canonical.json"));
    assert!(stdout.contains("1000000"));
    let raw_text = fs::read_to_string(tmp.join("r5_anti_cheat_raw.json")).unwrap();
    let canonical_text = fs::read_to_string(tmp.join("r5_anti_cheat_canonical.json")).unwrap();
    let rows_text = fs::read_to_string(tmp.join("r5_anti_cheat_rows.jsonl")).unwrap();
    let hashes_text = fs::read_to_string(tmp.join("r5_anti_cheat_hashes.txt")).unwrap();
    let raw = Json::parse(&raw_text).unwrap();
    let canonical = canonical_report_view(&raw);
    assert_eq!(canonical.to_compact_sorted_string() + "\n", canonical_text);
    let digest = canonical_report_sha256(&canonical);
    assert_eq!(string(&raw, "canonical_sha256"), digest);
    assert!(hashes_text.contains(&format!("{digest}  r5_anti_cheat_canonical.json")));
    assert!(hashes_text.contains(&format!(
        "{}  r5_anti_cheat_raw.json",
        sha256_hex(raw_text.as_bytes())
    )));
    assert!(hashes_text.contains(&format!(
        "{}  r5_anti_cheat_rows.jsonl",
        sha256_hex(rows_text.as_bytes())
    )));
    assert_eq!(rows_text.lines().count(), 69);
    assert_eq!(integer(&raw, "detected"), 5);
    assert_eq!(integer(&raw, "false_pass_count"), 0);
    // Missing --out-dir and unknown flags are rejected without writing files.
    for args in [
        vec!["run-anti-cheat"],
        vec!["run-anti-cheat", "--bogus", "x"],
        vec!["run-anti-cheat", "--out-dir"],
    ] {
        let failed = Command::new(exe).args(&args).output().unwrap();
        assert!(!failed.status.success(), "args {args:?} must fail closed");
    }
    // Re-running the suite reproduces the canonical bytes exactly.
    let second = Command::new(exe)
        .args([
            "run-anti-cheat",
            "--out-dir",
            tmp.to_str().unwrap(),
            "--prefix",
            "r5_anti_cheat",
        ])
        .output()
        .unwrap();
    assert!(second.status.success());
    let canonical_again = fs::read_to_string(tmp.join("r5_anti_cheat_canonical.json")).unwrap();
    assert_eq!(canonical_text, canonical_again);
}
