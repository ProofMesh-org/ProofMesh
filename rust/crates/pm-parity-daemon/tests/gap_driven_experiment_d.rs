//! Integration tests for the gap-driven Experiment D campaign (#725 Round 6,
//! R6-4):
//!
//! 1. the full six-family reference grid runs end to end at a reduced scale
//!    through the public API (1,500+ candidates, frozen Top-15 with the
//!    small-prime decoy, 90 holdout rows and the champion large-N check), with
//!    exact funnel, pre-flight, symmetry, artifact and verdict assertions;
//! 2. the mod-5 character artifact is excluded by `modulus_support_symmetry`
//!    while the aligned mod-5 character candidate shows the common residue
//!    bias cancelling in candidate_mean - control_mean (no +/-0.25 artifact);
//! 3. a real mid-run process kill followed by a resumed CLI invocation never
//!    recomputes a committed candidate and completes the holdout;
//! 4. the wall-clock budget stops gracefully and is resumable, and the same
//!    seed reproduces byte-identical canonical and row artifacts.

use pm_parity_daemon::fsio::{canonical_json, canonical_sha256, sha256_hex};
use pm_parity_daemon::gap_campaign::{
    modulus_support_symmetry, reference_gap_spec, run_gap_campaign, GapExperimentSpec,
    GapRunOptions, GapSpec, GapStage,
};
use pm_parity_daemon::state::verify_checkpoint_envelope;
use pm_parity_lab::probe_bridge::{
    evaluate_candidate_row, evaluate_candidate_row_with_reversal, ControlProfile, Kernel,
    NumericCandidateSpec, ReflectionKernel, WeightProfile,
};
use pm_parity_lab::sieve::{Deadline, Tables};
use pm_parity_lab::DataSplit;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(name: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pm-parity-daemon-gap-{name}-{}-{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create scratch dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn number(value: &Value, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("missing numeric field {key} in {value}"))
}

fn integer(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing integer field {key} in {value}"))
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field {key} in {value}"))
}

fn boolean(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| panic!("missing bool field {key} in {value}"))
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("missing array field {key} in {value}"))
}

fn close(left: f64, right: f64, tolerance: f64, context: &str) {
    assert!(
        (left - right).abs() <= tolerance,
        "{context}: {left} vs {right} (tolerance {tolerance})"
    );
}

/// Full six-family reference grid at a reduced scale that keeps the exact
/// structural funnel of the real campaign (1,688 candidates; the min search
/// N=700 keeps the aligned mod-5 character candidates in the pool).  The
/// reduced search set is one mod-6 full-coverage scale (N in {700, 702, 704});
/// the real campaign uses the six-point two-scale set of `gap_spec.json`.
fn full_grid_reduced_scale_spec() -> GapSpec {
    let mut spec = reference_gap_spec(725);
    spec.experiment = GapExperimentSpec {
        search_n: vec![700, 702, 704],
        holdout_n: vec![5_000, 5_002, 5_004, 10_000, 10_002, 10_004],
        large_scale_n: 20_000,
        top_k: 15,
        min_unique_candidates: 1500,
        max_unique_candidates: 2000,
        checkpoint_batch: 64,
    };
    spec
}

/// Small six-family grid used for the kill/resume, budget and determinism
/// drills: 32 unique candidates (30 eligible + 2 parity-blind decoys).
fn small_grid_spec() -> GapSpec {
    fn template(
        weight: &str,
        num: u32,
        den: u32,
    ) -> pm_parity_daemon::gap_campaign::GapTemplateSpec {
        pm_parity_daemon::gap_campaign::GapTemplateSpec {
            weight: weight.to_string(),
            delta: [num, den],
        }
    }
    let mut spec = reference_gap_spec(725);
    let template_sets: [Vec<pm_parity_daemon::gap_campaign::GapTemplateSpec>; 6] = [
        vec![template("prime_log", 1, 4), template("odd_unit", 1, 4)],
        vec![template("prime_log", 1, 4)],
        vec![template("prime_log_plus_composite", 1, 8)],
        vec![template("prime_log", 1, 4), template("odd_unit", 1, 4)],
        vec![template("prime_log_plus_composite", 1, 3)],
        vec![template("odd_unit", 1, 3), template("prime_log", 1, 3)],
    ];
    let selectors: [Vec<String>; 6] = [
        vec![
            "mod3_liouville".to_string(),
            "liouville_liouville".to_string(),
        ],
        vec!["mod3_one".to_string()],
        vec!["liouville_one".to_string()],
        Vec::new(),
        vec!["mod3_liouville".to_string()],
        vec!["one_liouville".to_string()],
    ];
    let fractions: [Vec<[u32; 2]>; 6] = [
        vec![[1, 4]],
        vec![[1, 2], [1, 3]],
        vec![[2, 7]],
        Vec::new(),
        vec![[1, 3]],
        vec![[5, 12]],
    ];
    let reflection_kernels: [Vec<String>; 6] = [
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![
            "liouville".to_string(),
            "mobius".to_string(),
            "character_5".to_string(),
        ],
        Vec::new(),
        Vec::new(),
    ];
    for (index, family) in spec.families.iter_mut().enumerate() {
        family.templates = template_sets[index].clone();
        if family.kernel_kind == "bilinear" {
            family.selectors = selectors[index].clone();
            family.fractions = fractions[index].clone();
        } else {
            family.reflection_kernels = reflection_kernels[index].clone();
        }
        family.shifts = vec![0, 2];
    }
    spec.decoys = Some(pm_parity_daemon::gap_campaign::GapDecoySpec {
        technique_label: "small-prime parity-blind decoy".to_string(),
        barrier_route: "smallfactor pseudo cutoff".to_string(),
        origin_operator_kind: "RamanujanWeight".to_string(),
        cutoffs: vec![5, 7],
        templates: vec![template("prime_log", 1, 4)],
    });
    spec.experiment = GapExperimentSpec {
        search_n: vec![5_000, 5_002, 5_004, 10_000, 10_002, 10_004],
        holdout_n: vec![20_000, 20_002, 20_004, 40_000, 40_002, 40_004],
        large_scale_n: 100_000,
        top_k: 15,
        min_unique_candidates: 30,
        max_unique_candidates: 200,
        checkpoint_batch: 1,
    };
    spec
}

fn write_gap_spec(out_dir: &Path, spec: &GapSpec) {
    fs::create_dir_all(out_dir).expect("create out dir");
    let bytes = serde_json::to_vec_pretty(spec).expect("serialize spec");
    fs::write(out_dir.join("gap_spec.json"), bytes).expect("write gap spec");
}

fn run_cli(args: &[&str]) -> (Value, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_pm-parity-daemon"))
        .args(args)
        .output()
        .expect("spawn pm-parity-daemon");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "daemon exited with {:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code()
    );
    let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("daemon stdout is not JSON: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    (value, stderr)
}

fn checkpoint_payload(state: &Path) -> Value {
    let envelope = read_json(&state.join("gap_checkpoint.json"));
    verify_checkpoint_envelope(&envelope).expect("gap checkpoint envelope verifies")
}

fn verify_hash_manifest(out_dir: &Path, prefix: &str) -> usize {
    let text = fs::read_to_string(out_dir.join(format!("{prefix}_hashes.txt"))).expect("hashes");
    let mut count = 0usize;
    for line in text.lines() {
        if line.starts_with('#') || line.starts_with("canonical_sha256=") || line.trim().is_empty()
        {
            continue;
        }
        let (digest, relative) = line.split_once("  ").expect("hash line format");
        let bytes =
            fs::read(out_dir.join(relative)).unwrap_or_else(|e| panic!("read {relative}: {e}"));
        assert_eq!(digest, sha256_hex(&bytes), "hash mismatch for {relative}");
        count += 1;
    }
    count
}

fn verify_search_row_arithmetic(row: &Value, expected_n: u64) {
    assert_eq!(integer(row, "N"), expected_n);
    assert_eq!(string(row, "split"), "search");
    assert_eq!(integer(row, "residue_mod_6"), expected_n % 6);
    let candidate_count = integer(row, "candidate_atom_count") as f64;
    let control_count = integer(row, "control_atom_count") as f64;
    assert!(candidate_count > 0.0 && control_count > 0.0);
    let threshold = 5.0 * (1.0 / candidate_count + 1.0 / control_count).sqrt();
    close(number(row, "threshold"), threshold, 1e-9, "threshold");
    let signed_difference = number(row, "signed_difference");
    close(
        number(row, "candidate_mean") - number(row, "control_mean"),
        signed_difference,
        1e-12,
        "signed difference",
    );
    close(
        number(row, "normalized_advantage"),
        signed_difference / threshold,
        1e-9,
        "normalized advantage",
    );
    assert_eq!(
        boolean(row, "passes_threshold"),
        signed_difference > threshold
    );
    close(number(row, "injected_signal"), 0.0, 0.0, "injected signal");
    assert!(boolean(row, "support_nonzero"));
    let stripped = row.get("endpoint_stripped").expect("endpoint_stripped");
    close(
        number(stripped, "candidate_mean") - number(stripped, "control_mean"),
        number(stripped, "signed_difference"),
        1e-12,
        "stripped difference",
    );
}

#[test]
fn full_grid_reduced_scale_pipeline_is_honest_and_artifacts_verify() {
    let dir = ScratchDir::new("full-grid");
    let out_dir = dir.join("out");
    let state_dir = dir.join("state");
    let spec = full_grid_reduced_scale_spec();
    write_gap_spec(&out_dir, &spec);
    let outcome = run_gap_campaign(&out_dir, &state_dir, &GapRunOptions::default())
        .expect("full grid reduced-scale campaign completes");
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.stage, "all");
    assert!(!outcome.resumed);
    assert_eq!(outcome.candidate_count, 1688);
    assert_eq!(outcome.search_total, 1688);
    assert_eq!(outcome.search_completed, 1688);
    assert_eq!(outcome.search_candidates_computed_this_run, 1688);
    assert_eq!(outcome.search_candidates_skipped_from_checkpoint, 0);
    assert!(outcome.search_complete);
    assert_eq!(outcome.holdout_total, 15);
    assert_eq!(outcome.holdout_completed, 15);
    assert_eq!(outcome.holdout_slots_computed_this_run, 15);
    assert_eq!(outcome.holdout_slots_skipped_from_checkpoint, 0);
    assert!(outcome.large_scale_done);
    assert_eq!(outcome.barrier_ledger_interceptions, 0);
    assert_eq!(outcome.artifacts.len(), 5);
    let canonical_sha = outcome.canonical_sha256.clone().expect("canonical sha");
    assert_eq!(canonical_sha.len(), 64);

    let raw = read_json(&out_dir.join("experiment_d_raw.json"));
    assert_eq!(string(&raw, "schema"), "pm-parity-daemon-experiment-d");
    assert_eq!(string(&raw, "seed"), "725");
    assert_eq!(string(&raw, "status"), "complete");
    assert!(!boolean(&raw, "calibration_mode"));
    assert!(!boolean(&raw, "holdout_used_for_tuning"));
    assert!(!boolean(&raw, "promoted"));
    assert!(boolean(&raw, "promotion_requires_reflector_signoff"));
    assert_eq!(string(&raw, "canonical_sha256"), canonical_sha);

    // Funnel: 1,840 raw -> 56 symmetry exclusions (28 mod-5 artifact
    // samples) -> 96 duplicates -> 1,688 unique (1,672 eligible + 16 decoys).
    let funnel = raw.get("funnel").expect("funnel");
    assert_eq!(integer(funnel, "candidates_generated_raw"), 1840);
    assert_eq!(integer(funnel, "candidates_modulus_symmetry_excluded"), 56);
    assert_eq!(integer(funnel, "candidates_mod5_artifact_excluded"), 28);
    assert_eq!(integer(funnel, "candidates_duplicates"), 96);
    assert_eq!(integer(funnel, "candidates_unique_generated"), 1688);
    assert_eq!(integer(funnel, "barrier_ledger_interceptions"), 0);
    assert_eq!(integer(funnel, "candidates_anti_cheat_rejected"), 0);
    assert_eq!(integer(funnel, "candidates_scored_stage1"), 1688);
    assert_eq!(integer(funnel, "search_rows_evaluated"), 1688 * 3);
    // 1,672 candidates pass the static prechecks; five of them have zero
    // support on at least one search row at the reduced N=700-704 search set
    // and are correctly disqualified by the row-level guards.
    assert_eq!(integer(funnel, "candidates_eligible"), 1667);
    assert_eq!(integer(funnel, "parity_blind_decoys"), 16);
    assert_eq!(integer(funnel, "top_k_frozen"), 15);
    assert_eq!(integer(funnel, "holdout_rows_evaluated"), 90);
    assert_eq!(integer(funnel, "modulus_body_runtime_violations"), 0);

    // Pre-flight: 351-entry shared barrier ledger and the live positive control.
    let preflight = raw.get("preflight").expect("preflight");
    let barrier = preflight.get("barrier_ledger").expect("barrier");
    assert_eq!(integer(barrier, "ledger_entries"), 351);
    assert_eq!(integer(barrier, "candidates_checked"), 1688);
    assert_eq!(integer(barrier, "intercepted"), 0);
    assert_eq!(integer(barrier, "entry_checks"), 1688 * 351);
    assert_eq!(array(barrier, "route_queries").len(), 7);
    for route in array(barrier, "route_queries") {
        assert_eq!(integer(route, "scanned_entries"), 351);
        assert!(!boolean(route, "red_flag"));
    }
    let positive_control = barrier.get("positive_control").expect("control");
    assert!(boolean(positive_control, "red_flag"));
    assert!(!array(positive_control, "hits").is_empty());

    let anti_cheat = preflight.get("anti_cheat").expect("anti-cheat");
    assert_eq!(array(anti_cheat, "classes").len(), 5);
    assert_eq!(integer(anti_cheat, "precheck_passed_eligible"), 1672);
    assert_eq!(integer(anti_cheat, "flagged_parity_blind_decoys"), 16);
    assert_eq!(integer(anti_cheat, "precheck_rejected"), 0);
    assert_eq!(array(anti_cheat, "class_totals").len(), 5);

    let symmetry = preflight.get("modulus_support_symmetry").expect("symmetry");
    assert!(boolean(symmetry, "enforced"));
    assert!(boolean(symmetry, "exclude_mod5_character_artifact"));
    assert_eq!(integer(symmetry, "raw_character_candidates"), 128);
    assert_eq!(integer(symmetry, "excluded_raw"), 56);
    assert_eq!(integer(symmetry, "mod5_artifact_samples_excluded_raw"), 28);
    assert_eq!(integer(symmetry, "mod5_aligned_kept"), 4);
    assert_eq!(
        integer(symmetry.get("kept_by_modulus").expect("kept"), "5"),
        4
    );
    assert_eq!(
        integer(symmetry.get("excluded_by_modulus").expect("excluded"), "5"),
        28
    );
    assert!(!array(symmetry, "excluded_mod5_samples").is_empty());
    let runtime_checks = symmetry.get("runtime_checks").expect("runtime");
    assert_eq!(integer(runtime_checks, "search_rows_checked"), 1688 * 3);
    assert_eq!(integer(runtime_checks, "holdout_rows_checked"), 90);
    assert_eq!(integer(runtime_checks, "large_scale_rows_checked"), 1);
    assert_eq!(integer(runtime_checks, "violations"), 0);

    // Families: all six technique families are covered in Stage 1 and in the
    // frozen Top-15.
    let search = raw.get("search").expect("search");
    assert_eq!(integer(search, "candidate_count"), 1688);
    assert_eq!(integer(search, "eligible_count"), 1667);
    let search_candidates = array(search, "candidates");
    assert_eq!(search_candidates.len(), 1688);
    assert_eq!(array(search, "ranking").len(), 1688);
    let mut family_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut mod5_ids: Vec<String> = Vec::new();
    for candidate in search_candidates {
        let family = string(candidate, "family").to_string();
        *family_counts.entry(family).or_insert(0) += 1;
        let rows = array(candidate, "rows");
        assert_eq!(rows.len(), 3);
        for (row, &n) in rows.iter().zip(spec.experiment.search_n.iter()) {
            if boolean(row, "support_nonzero") {
                verify_search_row_arithmetic(row, u64::from(n));
            } else {
                // The handful of candidates with zero support on a reduced-N
                // row are disqualified; the row must still be a real search
                // row at the expected N.
                assert_eq!(string(row, "split"), "search");
                assert_eq!(integer(row, "N"), u64::from(n));
                assert!(!boolean(candidate, "eligible"));
            }
        }
        assert!(string(candidate, "candidate_id").starts_with("expd-"));
        assert_eq!(string(candidate, "candidate_id").len(), 21);
        let operator = candidate.get("operator").expect("operator");
        close(
            number(operator, "injected_signal"),
            0.0,
            0.0,
            "production candidates carry zero injected signal",
        );
        let kernel = operator.get("kernel").expect("kernel");
        if string(kernel, "kind") == "reflection"
            && string(kernel, "kernel") == "character"
            && string(kernel, "sign").contains("chi5")
        {
            mod5_ids.push(string(candidate, "candidate_id").to_string());
            assert_eq!(
                string(candidate.get("operator").expect("operator"), "weight"),
                "log"
            );
            // Aligned mod-5 character candidates: the difference stays at
            // O(N^-1/2) / small-N fluctuation scale and never reproduces the
            // Experiment C +/-0.25 artifact on any row.
            for row in rows {
                assert!(boolean(row, "support_nonzero"));
                assert!(
                    number(row, "signed_difference").abs() < 0.2
                        && number(row, "signed_difference").abs() < number(row, "threshold"),
                    "aligned mod-5 candidate row shows an artifact: {row}"
                );
            }
        }
    }
    assert_eq!(
        mod5_ids.len(),
        4,
        "the four aligned mod-5 candidates stay in the pool"
    );
    for family in [
        "reflected_bilinear",
        "heath_brown_order_truncation",
        "harman_weight_functions",
        "short_shift_two_power_variance",
        "trilinear_slices",
        "divisor_stratification",
        "small_prime_pseudo",
    ] {
        assert!(
            family_counts.get(family).copied().unwrap_or(0) > 0,
            "missing family {family}"
        );
    }

    // Frozen manifest: 15 slots, frozen before holdout, decoy last.
    let frozen = raw.get("frozen").expect("frozen");
    assert!(boolean(frozen, "frozen_before_holdout"));
    assert!(!boolean(frozen, "holdout_used_for_tuning"));
    assert_eq!(integer(frozen, "top_k_requested"), 15);
    assert_eq!(integer(frozen, "top_k_selected"), 15);
    let entries = array(frozen, "entries");
    assert_eq!(entries.len(), 15);
    let roles: Vec<&str> = entries.iter().map(|entry| string(entry, "role")).collect();
    assert_eq!(roles[0], "champion");
    assert_eq!(roles[1], "runner_up");
    assert_eq!(roles[14], "small_prime_decoy");
    assert!(boolean(&entries[14], "parity_blind"));
    assert!(!boolean(&entries[14], "eligible"));
    for family in [
        "heath_brown_order_truncation",
        "harman_weight_functions",
        "short_shift_two_power_variance",
        "trilinear_slices",
        "divisor_stratification",
    ] {
        assert!(
            roles.contains(&format!("cross_family_{family}").as_str()),
            "missing cross-family representative for {family}"
        );
    }
    let config_shas: Vec<Value> = entries
        .iter()
        .map(|entry| Value::String(string(entry, "config_sha256").to_string()))
        .collect();
    let expected_frozen_config_sha =
        sha256_hex(canonical_json(&Value::Array(config_shas)).as_bytes());
    assert_eq!(
        string(frozen, "frozen_config_sha256"),
        expected_frozen_config_sha
    );
    let entries_value = serde_json::to_value(entries).expect("entries value");
    assert_eq!(
        string(frozen, "manifest_sha256"),
        canonical_sha256(&entries_value)
    );
    assert!(entries.iter().all(|entry| {
        string(entry, "config_sha256").len() == 64
            && (!boolean(entry, "parity_blind") || string(entry, "role") == "small_prime_decoy")
    }));

    // Holdout: 15 slots x 6 blind rows; every verdict recomputed from the rows.
    let holdout = raw.get("holdout").expect("holdout");
    assert_eq!(integer(holdout, "row_count"), 90);
    let rows = array(holdout, "rows");
    assert_eq!(rows.len(), 90);
    let slots = array(holdout, "slots");
    assert_eq!(slots.len(), 15);
    let holdout_n = &spec.experiment.holdout_n;
    let mut positive = 0usize;
    for (slot_index, slot) in slots.iter().enumerate() {
        assert_eq!(integer(slot, "slot") as usize, slot_index + 1);
        let parity_blind = boolean(slot, "parity_blind");
        let slot_rows = &rows[slot_index * 6..(slot_index + 1) * 6];
        let mut pass_count = 0usize;
        let mut controls_pass = true;
        let mut mean_sum = 0.0;
        for (row, &n) in slot_rows.iter().zip(holdout_n.iter()) {
            assert_eq!(integer(row, "N"), u64::from(n));
            assert_eq!(string(row, "split"), "holdout");
            assert_eq!(integer(row, "slot") as usize, slot_index + 1);
            assert_eq!(string(row, "candidate_id"), string(slot, "candidate_id"));
            let signed_difference = number(row, "signed_difference");
            let reversal = number(row, "liouville_reversal_signed_difference");
            close(
                reversal + signed_difference,
                0.0,
                1e-8,
                "Liouville reversal identity",
            );
            let stripped = row.get("endpoint_stripped").expect("stripped");
            let row_controls = boolean(row, "passes_threshold")
                && number(stripped, "signed_difference") > 0.0
                && reversal < 0.0
                && boolean(row, "support_nonzero");
            assert_eq!(boolean(row, "all_controls_pass"), row_controls);
            if boolean(row, "passes_threshold") {
                pass_count += 1;
            }
            controls_pass = controls_pass && row_controls;
            mean_sum += signed_difference;
        }
        let mean = mean_sum / 6.0;
        close(
            number(slot, "holdout_mean_difference"),
            mean,
            1e-9,
            "slot mean",
        );
        assert_eq!(integer(slot, "holdout_pass_count") as usize, pass_count);
        assert_eq!(boolean(slot, "all_controls_pass"), controls_pass);
        let search_mean = number(slot, "search_mean_difference");
        let expected_verdict = if parity_blind {
            "parity_blind"
        } else if controls_pass && pass_count == 6 {
            "candidate_positive"
        } else if mean <= 0.0 || mean <= search_mean {
            "no_holdout_improvement"
        } else {
            "negative_finding"
        };
        assert_eq!(string(slot, "verdict"), expected_verdict);
        if expected_verdict == "candidate_positive" {
            positive += 1;
            assert!(!parity_blind);
            assert!(controls_pass && pass_count == 6);
            assert!(slot_rows.iter().all(|row| boolean(row, "passes_threshold")
                && number(
                    row.get("endpoint_stripped").expect("stripped"),
                    "signed_difference"
                ) > 0.0
                && number(row, "liouville_reversal_signed_difference") < 0.0));
        }
    }
    let verdict = raw.get("verdict").expect("verdict");
    assert_eq!(
        integer(verdict, "holdout_positive_candidates") as usize,
        positive
    );
    assert_eq!(
        array(verdict, "positive_slot_ids").len(),
        positive,
        "positive slot ids must match the recomputed positive count"
    );
    assert_eq!(array(verdict, "slot_verdicts").len(), 15);
    assert!(!boolean(verdict, "promoted"));
    assert!(boolean(verdict, "promotion_requires_reflector_signoff"));
    // The honest positive count is whatever the rows justify (expected 0 in
    // the small-scale reduced run); it must never be inflated.
    assert!(positive <= 14);

    // Champion large-N check recomputed from its row.
    let large = raw.get("large_scale").expect("large_scale");
    assert_eq!(integer(large, "N"), 20_000);
    assert_eq!(
        string(large, "champion_id"),
        string(&entries[0], "candidate_id")
    );
    let large_row = large.get("row").expect("large row");
    assert_eq!(integer(large_row, "N"), 20_000);
    assert_eq!(string(large_row, "split"), "holdout");
    let large_controls = boolean(large_row, "passes_threshold")
        && number(
            large_row.get("endpoint_stripped").expect("stripped"),
            "signed_difference",
        ) > 0.0
        && number(large_row, "liouville_reversal_signed_difference") < 0.0
        && boolean(large_row, "support_nonzero");
    assert_eq!(boolean(large, "all_controls_pass"), large_controls);
    let expected_confirmed = !boolean(&entries[0], "parity_blind") && large_controls;
    assert_eq!(boolean(large, "confirmed"), expected_confirmed);
    assert_eq!(
        boolean(verdict, "large_scale_confirmed"),
        expected_confirmed
    );
    assert_eq!(outcome.large_scale_confirmed, Some(expected_confirmed));
    assert_eq!(outcome.holdout_positive_candidates, Some(positive));
    if expected_confirmed {
        assert_eq!(string(large, "verdict"), "confirmed");
    } else {
        assert_eq!(string(large, "verdict"), "not_confirmed");
    }

    // Resource accounting is real, separated per stage and not the light
    // 36 MiB daemon smoke figure.
    let resources = raw.get("resources").expect("resources");
    assert!(integer(resources, "search_wall_ms") > 0);
    assert!(integer(resources, "holdout_wall_ms") > 0);
    assert!(integer(resources, "search_peak_memory_mb") >= 1);
    assert!(integer(resources, "holdout_rows_peak_memory_mb") >= 1);
    assert!(integer(resources, "holdout_peak_memory_mb") >= 1);
    assert_eq!(integer(resources, "search_invocations"), 1);
    assert_eq!(integer(resources, "holdout_invocations"), 1);
    assert_eq!(integer(resources, "search_sieve_limit"), 706);
    assert!(
        integer(resources, "holdout_sieve_limit") >= 10_004
            && integer(resources, "holdout_sieve_limit") <= 10_006
    );
    assert!(
        integer(resources, "large_scale_sieve_limit") >= 20_000
            && integer(resources, "large_scale_sieve_limit") <= 20_002
    );
    assert!(integer(resources, "search_table_bytes") > 0);
    assert!(integer(resources, "holdout_table_bytes") > 0);
    assert!(integer(resources, "large_scale_table_bytes") > 0);
    assert_eq!(integer(resources, "barrier_ledger_interceptions"), 0);
    assert_eq!(
        integer(resources, "barrier_ledger_entry_checks"),
        1688 * 351
    );
    assert_eq!(integer(resources, "search_candidates_computed_total"), 1688);
    assert_eq!(integer(resources, "holdout_slots_computed_total"), 15);
    assert_eq!(integer(resources, "candidates_unique_generated"), 1688);
    assert_eq!(integer(resources, "parity_blind_decoys"), 16);

    // Artifacts: byte hashes verify, canonical hash matches, row count is
    // 1,688*3 search rows + 90 holdout rows + 1 large-scale row.
    assert_eq!(verify_hash_manifest(&out_dir, "experiment_d"), 4);
    let canonical_bytes = fs::read(out_dir.join("experiment_d_canonical.json")).expect("canonical");
    assert_eq!(sha256_hex(&canonical_bytes), canonical_sha);
    let rows_text = fs::read_to_string(out_dir.join("experiment_d_rows.jsonl")).expect("rows");
    let row_lines: Vec<&str> = rows_text.lines().collect();
    assert_eq!(row_lines.len(), 1688 * 3 + 90 + 1);
    let first_row: Value = serde_json::from_str(row_lines[0]).expect("first row json");
    assert_eq!(string(&first_row, "role"), "search_candidate");
    let last_row: Value =
        serde_json::from_str(row_lines[row_lines.len() - 1]).expect("last row json");
    assert_eq!(string(&last_row, "role"), "champion_large_scale");
    assert_eq!(string(&last_row, "split"), "holdout");
    let tables = fs::read_to_string(out_dir.join("experiment_d_tables.md")).expect("tables");
    assert!(tables.contains("# Experiment D tables (seed 725)"));
    assert!(tables.contains("## Funnel"));
    assert!(tables.contains("## Top-15 frozen slots"));
    assert!(tables.contains("## Full holdout rows"));
    assert!(tables.contains("## Resource accounting"));

    // Checkpoint: sealed and complete.
    let payload = checkpoint_payload(&state_dir);
    assert_eq!(string(&payload, "status"), "completed");
    assert_eq!(integer(&payload, "search_completed"), 1688);
    assert_eq!(integer(&payload, "holdout_completed"), 15);
    assert!(boolean(&payload, "search_complete"));
    assert!(boolean(&payload, "large_scale_done"));
    assert_eq!(string(&payload, "canonical_sha256"), canonical_sha);
}

#[test]
fn mod5_artifact_is_excluded_while_aligned_character_candidate_is_clean() {
    // ---- Static gate: the Experiment C champion shape is rejected, the
    // aligned shape is accepted.
    let asymmetric = NumericCandidateSpec::new(
        "asym-mod5",
        WeightProfile::OddUnit,
        ControlProfile::RoughOddUnit {
            delta_num: 1,
            delta_den: 4,
        },
        Kernel::Reflection {
            kernel: ReflectionKernel::Character(5),
            shift: 2,
        },
    );
    let aligned = NumericCandidateSpec::new(
        "aligned-mod5",
        WeightProfile::PrimeLog,
        ControlProfile::RoughLiouvilleComposite {
            delta_num: 1,
            delta_den: 4,
        },
        Kernel::Reflection {
            kernel: ReflectionKernel::Character(5),
            shift: 2,
        },
    );
    let sample_n = [200_000u32, 200_002, 200_004];
    assert!(!modulus_support_symmetry(&asymmetric, &sample_n).ok);
    assert!(modulus_support_symmetry(&aligned, &sample_n).ok);

    // ---- Numeric check with real sieve tables up to 200,010.
    let tables = Tables::build(200_010, &Deadline::none()).expect("tables");
    let mut aligned_max_difference = 0.0_f64;
    let mut aligned_saw_shared_bias = false;
    for &n in &sample_n {
        let (normal, reversal) = evaluate_candidate_row_with_reversal(
            &tables,
            &aligned,
            n,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .expect("aligned row");
        close(
            reversal.signed_difference + normal.signed_difference,
            0.0,
            1e-8,
            "aligned Liouville reversal identity",
        );
        aligned_max_difference = aligned_max_difference.max(normal.signed_difference.abs());
        if normal.candidate_mean.abs() > 0.2 && normal.control_mean.abs() > 0.2 {
            aligned_saw_shared_bias = true;
        }
        assert!(
            normal.signed_difference.abs() < 0.02,
            "aligned mod-5 row at N={n} must stay at O(N^-1/2) scale, got {} (candidate_mean {}, control_mean {})",
            normal.signed_difference,
            normal.candidate_mean,
            normal.control_mean
        );
    }
    assert!(
        aligned_saw_shared_bias,
        "aligned mod-5 rows should carry a common residue bias (~+/-0.25) in both means"
    );
    assert!(aligned_max_difference < 0.02);

    // After #757 hardened the Character(q) kernel by restricting both the
    // candidate and the rough control to the character support, even the old
    // asymmetric Experiment C shape no longer produces the +/-0.25 artifact
    // numerically.  The daemon's static symmetry gate still rejects that shape
    // as defence in depth, so the experiment generator cannot re-introduce it.
    let mut asymmetric_artifact_rows = 0usize;
    let mut asymmetric_saw_shared_bias = false;
    for &n in &sample_n {
        let normal = evaluate_candidate_row(
            &tables,
            &asymmetric,
            n,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .expect("asymmetric row");
        if normal.candidate_mean.abs() > 0.2 && normal.control_mean.abs() > 0.2 {
            asymmetric_saw_shared_bias = true;
        }
        if normal.signed_difference.abs() > 0.2 {
            asymmetric_artifact_rows += 1;
        }
        assert!(
            normal.signed_difference.abs() < 0.02,
            "hardened asymmetric mod-5 row at N={n} must stay at O(N^-1/2) scale, got {} (candidate_mean {}, control_mean {})",
            normal.signed_difference,
            normal.candidate_mean,
            normal.control_mean
        );
    }
    assert!(
        asymmetric_artifact_rows == 0,
        "the old +/-0.25 artifact must be gone after the #757 engine fix"
    );
    assert!(
        asymmetric_saw_shared_bias,
        "both Character(5) sides should still carry the shared residue bias, but the contrast must cancel"
    );

    // The generated reference pool keeps only the four aligned mod-5 samples.
    let spec = reference_gap_spec(725);
    let config = pm_parity_daemon::gap_campaign::GapResolvedConfig {
        campaign_id: spec.campaign_id.clone(),
        seed: spec.seed,
        artifact_prefix: spec.artifact_prefix.clone(),
        gap_spec_sha256: "test".to_string(),
        search_n: spec.experiment.search_n.clone(),
        holdout_n: spec.experiment.holdout_n.clone(),
        large_scale_n: spec.experiment.large_scale_n,
        top_k: spec.experiment.top_k,
        min_unique_candidates: spec.experiment.min_unique_candidates,
        max_unique_candidates: spec.experiment.max_unique_candidates,
        checkpoint_batch: spec.experiment.checkpoint_batch,
    };
    let pool = pm_parity_daemon::gap_campaign::generate_candidates(&spec, &config)
        .expect("reference pool");
    let mod5: Vec<&NumericCandidateSpec> = pool
        .candidates
        .iter()
        .map(|candidate| &candidate.spec)
        .filter(|candidate| {
            matches!(
                candidate.kernel,
                Kernel::Reflection {
                    kernel: ReflectionKernel::Character(5),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(mod5.len(), 4);
    for candidate in mod5 {
        assert_eq!(candidate.weight, WeightProfile::PrimeLog);
        assert!(matches!(
            candidate.control,
            ControlProfile::RoughLiouvilleComposite { .. }
        ));
        assert!(modulus_support_symmetry(candidate, &sample_n).ok);
    }
}

fn spawn_search_cli(out_dir: &Path, state_dir: &Path) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_pm-parity-daemon"))
        .arg("run-gap-campaign")
        .arg("--out-dir")
        .arg(out_dir)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--stage")
        .arg("search")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn search child")
}

#[test]
fn mid_run_kill_then_resume_never_recomputes() {
    let dir = ScratchDir::new("kill-resume");
    let out_dir = dir.join("out");
    let state_dir = dir.join("state");
    let mut spec = small_grid_spec();
    spec.experiment.search_n = vec![10_000, 10_002, 10_004, 20_000, 20_002, 20_004];
    spec.experiment.holdout_n = vec![50_000, 50_002, 50_004, 100_000, 100_002, 100_004];
    spec.experiment.large_scale_n = 120_000;
    write_gap_spec(&out_dir, &spec);

    let mut child = spawn_search_cli(&out_dir, &state_dir);
    let wait_deadline = Instant::now() + Duration::from_secs(120);
    let mut caught_mid_run = false;
    let mut committed_at_kill = 0u64;
    let mut total_at_kill = 0u64;
    loop {
        if let Ok(raw) = fs::read_to_string(state_dir.join("gap_checkpoint.json")) {
            if let Ok(envelope) = serde_json::from_str::<Value>(&raw) {
                if let Ok(payload) = verify_checkpoint_envelope(&envelope) {
                    let completed = payload
                        .get("search_completed")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total = payload
                        .get("search_total")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if completed >= 1 && completed < total {
                        committed_at_kill = completed;
                        total_at_kill = total;
                        caught_mid_run = true;
                        break;
                    }
                    if payload.get("search_complete").and_then(Value::as_bool) == Some(true) {
                        break;
                    }
                }
            }
        }
        if child.try_wait().expect("poll child").is_some() {
            break;
        }
        if Instant::now() >= wait_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        caught_mid_run,
        "the search finished before the kill point; the drill needs a slower search (committed={committed_at_kill}, total={total_at_kill})"
    );
    let killed_payload = checkpoint_payload(&state_dir);
    // The child may have committed one more candidate between the poll and
    // the kill; the durable checkpoint is the truth after the kill.
    let committed_after_kill = integer(&killed_payload, "search_completed");
    assert!(committed_after_kill >= committed_at_kill);
    assert!(
        committed_after_kill < total_at_kill,
        "killed run must not have completed the search"
    );
    let committed_at_kill = committed_after_kill;
    assert_eq!(
        integer(&killed_payload, "search_completed"),
        committed_at_kill
    );
    assert_eq!(integer(&killed_payload, "search_total"), total_at_kill);
    assert!(!boolean(&killed_payload, "search_complete"));
    assert!(killed_payload
        .get("frozen")
        .map(Value::is_null)
        .unwrap_or(true));
    assert!(!state_dir.join("holdout_results").exists());

    // Committed result files exist; record digests and mtimes.
    let mut committed_paths = Vec::new();
    for index in 0..committed_at_kill as usize {
        // checkpoint_batch = 1 in this drill, so every committed candidate
        // has its own `batch-<end>.json` file.
        let path = state_dir
            .join("search_results")
            .join(format!("batch-{:05}.json", index + 1));
        assert!(
            path.exists(),
            "committed result {index} must exist after kill"
        );
        committed_paths.push(path);
    }
    let before: Vec<(String, SystemTime)> = committed_paths
        .iter()
        .map(|path| {
            (
                sha256_hex(&fs::read(path).expect("read committed result")),
                fs::metadata(path)
                    .expect("metadata")
                    .modified()
                    .expect("mtime"),
            )
        })
        .collect();

    // Resume from the killed state: the committed prefix must be reused, not
    // recomputed, and the remaining candidates must complete the search.
    let (resumed, stderr) = run_cli(&[
        "run-gap-campaign",
        "--out-dir",
        out_dir.to_str().expect("utf8"),
        "--state-dir",
        state_dir.to_str().expect("utf8"),
        "--stage",
        "search",
    ]);
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert_eq!(string(&resumed, "status"), "search_complete");
    assert!(boolean(&resumed, "resumed"));
    assert_eq!(integer(&resumed, "search_completed"), total_at_kill);
    assert_eq!(
        integer(&resumed, "search_candidates_skipped_from_checkpoint"),
        committed_at_kill
    );
    assert_eq!(
        integer(&resumed, "search_candidates_computed_this_run"),
        total_at_kill - committed_at_kill
    );
    assert!(boolean(&resumed, "search_complete"));
    assert!(!boolean(&resumed, "large_scale_done"));
    let after: Vec<(String, SystemTime)> = committed_paths
        .iter()
        .map(|path| {
            (
                sha256_hex(&fs::read(path).expect("read committed result")),
                fs::metadata(path)
                    .expect("metadata")
                    .modified()
                    .expect("mtime"),
            )
        })
        .collect();
    for (index, (before, after)) in before.iter().zip(after.iter()).enumerate() {
        assert_eq!(
            before.0, after.0,
            "committed result {index} content changed"
        );
        assert_eq!(
            before.1, after.1,
            "committed result {index} was rewritten (mtime changed) on resume"
        );
    }
    let result_files = fs::read_dir(state_dir.join("search_results"))
        .expect("search_results dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .count();
    assert_eq!(result_files as u64, total_at_kill);
    let events = fs::read_to_string(state_dir.join("gap_events.jsonl")).expect("events");
    assert!(events.contains("\"event\":\"gap_campaign_resumed\""));
    assert!(events.contains("\"event\":\"search_completed\""));
    assert!(events.contains("\"event\":\"frozen_manifest\""));
    let payload = checkpoint_payload(&state_dir);
    assert!(boolean(&payload, "search_complete"));
    assert_eq!(integer(&payload, "search_completed"), total_at_kill);
    assert!(!boolean(&payload, "large_scale_done"));

    // Stage 2 in its own invocation completes the frozen 15 x 6 holdout and
    // the champion large-N check, writing the artifacts.
    let (holdout, stderr) = run_cli(&[
        "run-gap-campaign",
        "--out-dir",
        out_dir.to_str().expect("utf8"),
        "--state-dir",
        state_dir.to_str().expect("utf8"),
        "--stage",
        "holdout",
    ]);
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert_eq!(string(&holdout, "status"), "completed");
    assert!(boolean(&holdout, "resumed"));
    assert_eq!(
        integer(&holdout, "search_candidates_skipped_from_checkpoint"),
        total_at_kill
    );
    assert_eq!(integer(&holdout, "search_candidates_computed_this_run"), 0);
    assert_eq!(integer(&holdout, "holdout_total"), 15);
    assert_eq!(integer(&holdout, "holdout_completed"), 15);
    assert_eq!(integer(&holdout, "holdout_slots_computed_this_run"), 15);
    assert_eq!(
        integer(&holdout, "holdout_slots_skipped_from_checkpoint"),
        0
    );
    assert!(boolean(&holdout, "large_scale_done"));
    let canonical_sha = string(&holdout, "canonical_sha256").to_string();
    assert_eq!(verify_hash_manifest(&out_dir, "experiment_d"), 4);
    let slot_one = state_dir.join("holdout_results").join("slot-01.json");
    let slot_one_digest = sha256_hex(&fs::read(&slot_one).expect("slot one"));
    let slot_one_mtime = fs::metadata(&slot_one)
        .expect("metadata")
        .modified()
        .expect("mtime");
    let canonical_bytes = fs::read(out_dir.join("experiment_d_canonical.json")).expect("canonical");

    // A second holdout invocation on the completed state is an idempotent
    // no-op: no holdout slot is recomputed, the canonical bytes are identical.
    let (again, _stderr) = run_cli(&[
        "run-gap-campaign",
        "--out-dir",
        out_dir.to_str().expect("utf8"),
        "--state-dir",
        state_dir.to_str().expect("utf8"),
        "--stage",
        "holdout",
    ]);
    assert_eq!(string(&again, "status"), "completed");
    assert_eq!(integer(&again, "holdout_slots_skipped_from_checkpoint"), 15);
    assert_eq!(integer(&again, "holdout_slots_computed_this_run"), 0);
    assert_eq!(
        integer(&again, "search_candidates_skipped_from_checkpoint"),
        total_at_kill
    );
    assert_eq!(
        sha256_hex(&fs::read(&slot_one).expect("slot one")),
        slot_one_digest,
        "completed holdout slot must not be rewritten"
    );
    assert_eq!(
        fs::metadata(&slot_one)
            .expect("metadata")
            .modified()
            .expect("mtime"),
        slot_one_mtime,
        "completed holdout slot must not be recomputed"
    );
    assert_eq!(
        sha256_hex(&fs::read(out_dir.join("experiment_d_canonical.json")).expect("canonical")),
        canonical_sha,
        "canonical bytes must be stable across an idempotent rerun"
    );
    assert_eq!(
        canonical_bytes.len(),
        fs::read(out_dir.join("experiment_d_canonical.json"))
            .expect("canonical")
            .len()
    );
}

#[test]
fn wall_clock_budget_is_graceful_resumable_and_same_seed_is_deterministic() {
    let dir = ScratchDir::new("budget-determinism");
    let out_a = dir.join("out-a");
    let state_a = dir.join("state-a");
    let spec = small_grid_spec();
    write_gap_spec(&out_a, &spec);
    let spec_bytes = fs::read(out_a.join("gap_spec.json")).expect("spec bytes");

    // A zero wall budget stops gracefully before the first committed batch.
    let stopped = run_gap_campaign(
        &out_a,
        &state_a,
        &GapRunOptions {
            stage: GapStage::Search,
            max_seconds: Some(0),
            ..Default::default()
        },
    )
    .expect("budget stop is not an error");
    assert_eq!(stopped.status, "time_budget_exhausted");
    assert_eq!(
        stopped.stop_reason.as_deref(),
        Some("invocation_wall_clock_budget_exhausted")
    );
    assert_eq!(stopped.search_completed, 0);
    assert_eq!(stopped.search_candidates_computed_this_run, 0);
    assert!(!stopped.search_complete);
    let payload = checkpoint_payload(&state_a);
    assert_eq!(string(&payload, "status"), "time_budget_exhausted");
    assert_eq!(integer(&payload, "search_completed"), 0);
    assert_eq!(integer(&payload, "search_total"), 32);

    // Resume without a budget: all candidates are computed, none skipped.
    let search = run_gap_campaign(
        &out_a,
        &state_a,
        &GapRunOptions {
            stage: GapStage::Search,
            ..Default::default()
        },
    )
    .expect("search completes on resume");
    assert_eq!(search.status, "search_complete");
    assert_eq!(search.search_total, 32);
    assert_eq!(search.search_completed, 32);
    assert_eq!(search.search_candidates_computed_this_run, 32);
    assert_eq!(search.search_candidates_skipped_from_checkpoint, 0);
    assert!(search.search_complete);
    assert!(search.frozen_manifest_sha256.is_some());

    // A zero budget on the holdout stage stops before any holdout slot.
    let stopped_holdout = run_gap_campaign(
        &out_a,
        &state_a,
        &GapRunOptions {
            stage: GapStage::Holdout,
            max_seconds: Some(0),
            ..Default::default()
        },
    )
    .expect("holdout budget stop is not an error");
    assert_eq!(stopped_holdout.status, "time_budget_exhausted");
    assert_eq!(stopped_holdout.holdout_completed, 0);
    assert_eq!(stopped_holdout.holdout_slots_computed_this_run, 0);

    // Resume the holdout: 15 frozen slots + large-N check, artifacts written.
    let holdout = run_gap_campaign(
        &out_a,
        &state_a,
        &GapRunOptions {
            stage: GapStage::Holdout,
            ..Default::default()
        },
    )
    .expect("holdout completes on resume");
    assert_eq!(holdout.status, "completed");
    assert_eq!(holdout.holdout_total, 15);
    assert_eq!(holdout.holdout_completed, 15);
    assert_eq!(holdout.holdout_slots_computed_this_run, 15);
    assert!(holdout.large_scale_done);
    let canonical_a = fs::read(out_a.join("experiment_d_canonical.json")).expect("canonical a");
    let rows_a = fs::read(out_a.join("experiment_d_rows.jsonl")).expect("rows a");
    assert_eq!(
        sha256_hex(&canonical_a),
        holdout.canonical_sha256.clone().expect("canonical sha")
    );
    assert_eq!(verify_hash_manifest(&out_a, "experiment_d"), 4);
    let raw_a = read_json(&out_a.join("experiment_d_raw.json"));
    assert_eq!(
        integer(
            raw_a.get("funnel").expect("funnel"),
            "candidates_unique_generated"
        ),
        32
    );
    assert_eq!(
        integer(raw_a.get("funnel").expect("funnel"), "top_k_frozen"),
        15
    );
    assert_eq!(
        integer(
            raw_a.get("funnel").expect("funnel"),
            "holdout_rows_evaluated"
        ),
        90
    );
    let search_rows = 32 * 6;
    assert_eq!(
        fs::read_to_string(out_a.join("experiment_d_rows.jsonl"))
            .expect("rows")
            .lines()
            .count(),
        search_rows + 90 + 1
    );

    // A fresh state directory and a single --stage all invocation with the
    // same seed and spec must reproduce the canonical and row bytes exactly.
    let out_b = dir.join("out-b");
    let state_b = dir.join("state-b");
    fs::create_dir_all(&out_b).expect("out b");
    fs::write(out_b.join("gap_spec.json"), &spec_bytes).expect("spec b");
    let full = run_gap_campaign(
        &out_b,
        &state_b,
        &GapRunOptions {
            stage: GapStage::All,
            ..Default::default()
        },
    )
    .expect("single-invocation run completes");
    assert_eq!(full.status, "completed");
    assert_eq!(full.search_candidates_computed_this_run, 32);
    assert_eq!(full.holdout_slots_computed_this_run, 15);
    let canonical_b = fs::read(out_b.join("experiment_d_canonical.json")).expect("canonical b");
    let rows_b = fs::read(out_b.join("experiment_d_rows.jsonl")).expect("rows b");
    assert_eq!(
        sha256_hex(&canonical_a),
        sha256_hex(&canonical_b),
        "same seed/config must give byte-identical canonical artifacts"
    );
    assert_eq!(
        canonical_a, canonical_b,
        "canonical bytes differ across runs"
    );
    assert_eq!(rows_a, rows_b, "row bytes differ across runs");
    assert_eq!(full.canonical_sha256, holdout.canonical_sha256);
    let raw_b = read_json(&out_b.join("experiment_d_raw.json"));
    assert_eq!(
        string(&raw_a, "canonical_sha256"),
        string(&raw_b, "canonical_sha256")
    );

    // A different seed is a different configuration: resuming the existing
    // state with --seed 999 must fail closed instead of mixing seeds, and the
    // completed artifacts stay untouched.
    let mismatch = run_gap_campaign(
        &out_a,
        &state_a,
        &GapRunOptions {
            seed: Some(999),
            stage: GapStage::Holdout,
            ..Default::default()
        },
    );
    assert!(
        mismatch.is_err(),
        "resume with a different seed must fail closed"
    );
    assert_eq!(
        fs::read(out_a.join("experiment_d_canonical.json")).expect("canonical"),
        canonical_a
    );
}
