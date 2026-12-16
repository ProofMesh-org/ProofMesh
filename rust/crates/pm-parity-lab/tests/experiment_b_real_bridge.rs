//! Full integration test for the experiment-B probe bridge (#725 Slice 7).
//!
//! The test exercises the real `probes -> probe_bridge -> loop_runner` path:
//! a frozen search split selects a candidate, its `config_sha256` is frozen,
//! the independent holdout split evaluates the winner (including the explicit
//! 6-divisible samples 500004, 999996 and 5000004), and the real holdout rows
//! are written back into `loop_runner`'s gate and failure constraints.
//! A dual-sided calibration test injects a known positive signal into the same
//! kernel and verifies the bridge detects it while the zero-injection twin
//! stays negative.

use pm_parity_lab::json::Json;
use pm_parity_lab::probe_bridge::{
    default_candidates, experiment_artifacts, run_bridged_experiment,
    run_bridged_experiment_with_candidates, write_experiment_artifacts, NumericCandidateSpec,
    CALIBRATION_INJECTED_SIGNAL, EXPLICIT_ZERO_RESIDUE_SAMPLES, HOLDOUT_N, SEARCH_N,
    THRESHOLD_MULTIPLIER,
};
use pm_parity_lab::sha256::sha256_hex;
use pm_parity_lab::sieve::Deadline;
use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

fn assert_no_null_or_placeholder(value: &Json, path: &str) {
    match value {
        Json::Null => panic!("raw experiment contains null at {path}"),
        Json::String(text) => assert_ne!(text, "not_evaluated", "placeholder at {path}"),
        Json::Float(number) => assert!(number.is_finite(), "non-finite float at {path}"),
        Json::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_no_null_or_placeholder(item, &format!("{path}/{index}"));
            }
        }
        Json::Object(entries) => {
            for (key, item) in entries {
                assert_no_null_or_placeholder(item, &format!("{path}/{key}"));
            }
        }
        Json::Bool(_) | Json::Int(_) => {}
    }
}

fn number(value: &Json, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Json::as_f64)
        .unwrap_or_else(|| panic!("missing numeric field {key} in {value:?}"))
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

fn verify_row_arithmetic(row: &Json, split: &str) {
    let n = row.get("N").and_then(Json::as_i64).unwrap();
    assert_eq!(row.get("split").and_then(Json::as_str), Some(split));
    assert_eq!(row.get("residue_mod_6").and_then(Json::as_i64), Some(n % 6));
    let candidate_count = row
        .get("candidate_atom_count")
        .and_then(Json::as_i64)
        .unwrap();
    let control_count = row
        .get("control_atom_count")
        .and_then(Json::as_i64)
        .unwrap();
    assert!(candidate_count > 0 && control_count > 0);
    let candidate_mass = number(row, "candidate_mass");
    let control_mass = number(row, "control_mass");
    assert!(candidate_mass > 0.0 && control_mass > 0.0);
    let candidate_mean = number(row, "candidate_mean");
    let control_mean = number(row, "control_mean");
    let signed_difference = number(row, "signed_difference");
    assert!((candidate_mean * candidate_mass - number(row, "candidate_signed_sum")).abs() < 1e-8);
    assert!((control_mean * control_mass - number(row, "control_signed_sum")).abs() < 1e-8);
    assert!((candidate_mean - control_mean - signed_difference).abs() < 1e-12);
    let expected_threshold =
        THRESHOLD_MULTIPLIER * (1.0 / candidate_count as f64 + 1.0 / control_count as f64).sqrt();
    assert!((number(row, "threshold") - expected_threshold).abs() < 1e-12);
    let passes = row.get("passes_threshold").and_then(Json::as_bool).unwrap();
    assert_eq!(passes, signed_difference > expected_threshold);
    let normalized = number(row, "normalized_advantage");
    assert!((normalized - signed_difference / expected_threshold).abs() < 1e-9);
    assert_eq!(
        row.get("support_nonzero").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(number(row, "injected_signal"), 0.0);
    let stripped = row.get("endpoint_stripped").unwrap();
    let stripped_candidate_mean = number(stripped, "candidate_mean");
    let stripped_control_mean = number(stripped, "control_mean");
    let stripped_difference = number(stripped, "signed_difference");
    assert!((stripped_candidate_mean - stripped_control_mean - stripped_difference).abs() < 1e-12);
    let removed_candidate = stripped
        .get("endpoint_candidate_atoms_removed")
        .and_then(Json::as_i64)
        .unwrap();
    assert!(removed_candidate >= 0);
}

fn verify_real_experiment(raw: &Json) {
    assert_no_null_or_placeholder(raw, "raw");
    assert_eq!(string(raw, "experiment"), "B_bridged_probe_to_loop_runner");
    assert_eq!(
        raw.get("calibration_mode").and_then(Json::as_bool),
        Some(false)
    );
    assert_eq!(raw.get("status").and_then(Json::as_str), Some("complete"));
    assert_eq!(string(raw, "engine_source_sha256").len(), 64);

    let search = raw.get("search").unwrap();
    let search_samples: Vec<i64> = array(search, "samples")
        .iter()
        .map(|item| item.as_i64().unwrap())
        .collect();
    assert_eq!(
        search_samples,
        SEARCH_N.iter().map(|n| i64::from(*n)).collect::<Vec<_>>()
    );
    let candidate_count = search
        .get("candidate_count")
        .and_then(Json::as_i64)
        .unwrap();
    assert!(candidate_count >= 9);
    let ranking = array(search, "ranking");
    assert_eq!(ranking.len() as i64, candidate_count);
    assert_eq!(ranking[0].get("rank").and_then(Json::as_i64), Some(1));
    assert_eq!(
        ranking[0].get("eligible").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        ranking[0].get("parity_blind").and_then(Json::as_bool),
        Some(false)
    );
    // Ranking is sorted by normalized search score (rank-1 first); ineligible
    // candidates carry rank 0.
    let mut previous_score = f64::INFINITY;
    for item in ranking {
        let rank = item.get("rank").and_then(Json::as_i64).unwrap();
        let eligible = item.get("eligible").and_then(Json::as_bool).unwrap();
        if eligible {
            assert!(rank >= 1);
            let score = number(item, "search_score");
            assert!(score <= previous_score + 1e-12);
            previous_score = score;
        } else {
            assert_eq!(rank, 0);
        }
    }
    let search_winner = search.get("winner").unwrap();
    let winner_id = string(search_winner, "id").to_string();
    let winner_config = string(search_winner, "config_sha256").to_string();
    assert_eq!(winner_config.len(), 64);
    assert_eq!(winner_config, string(search_winner, "frozen_config_sha256"));
    assert_eq!(winner_id, string(&ranking[0], "id"));
    assert_eq!(winner_config, string(&ranking[0], "config_sha256"));

    // Every search candidate has the six frozen search rows with real values.
    let candidates = array(search, "candidates");
    assert_eq!(candidates.len() as i64, candidate_count);
    let mut scores_by_id = BTreeSet::new();
    for candidate in candidates {
        scores_by_id.insert(string(candidate, "id").to_string());
        assert_eq!(
            candidate.get("injected_signal").and_then(Json::as_f64),
            Some(0.0)
        );
        let rows = array(candidate, "rows");
        assert_eq!(rows.len(), SEARCH_N.len());
        for (row, expected_n) in rows.iter().zip(SEARCH_N.iter()) {
            assert_eq!(
                row.get("N").and_then(Json::as_i64),
                Some(i64::from(*expected_n))
            );
            verify_row_arithmetic(row, "search");
        }
        assert!(string(candidate, "config_sha256").len() == 64);
    }
    for expected in default_candidates() {
        assert!(scores_by_id.contains(&expected.id));
    }
    let mod6_search = search.get("mod6_strata").unwrap();
    for residue in ["0", "2", "4"] {
        let stratum = mod6_search.get(residue).unwrap();
        assert_eq!(stratum.get("count").and_then(Json::as_i64), Some(2));
    }

    // ---- holdout split ----
    let holdout = raw.get("holdout").unwrap();
    let holdout_samples: Vec<i64> = array(holdout, "samples")
        .iter()
        .map(|item| item.as_i64().unwrap())
        .collect();
    assert_eq!(
        holdout_samples,
        HOLDOUT_N.iter().map(|n| i64::from(*n)).collect::<Vec<_>>()
    );
    assert_eq!(
        holdout
            .get("holdout_used_for_tuning")
            .and_then(Json::as_bool),
        Some(false)
    );
    assert_eq!(
        holdout.get("frozen_before_holdout").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(string(holdout, "frozen_config_sha256"), winner_config);
    let explicit: Vec<i64> = array(holdout, "explicit_zero_residue_samples")
        .iter()
        .map(|item| item.as_i64().unwrap())
        .collect();
    assert_eq!(
        explicit,
        EXPLICIT_ZERO_RESIDUE_SAMPLES
            .iter()
            .map(|n| i64::from(*n))
            .collect::<Vec<_>>()
    );
    assert_eq!(explicit, vec![500_004, 999_996, 5_000_004]);
    // Each holdout scale covers residues 0, 2 and 4 mod 6, including the
    // explicitly required 6-divisible samples.
    for (low, high) in [
        (500_000i64, 600_000i64),
        (999_000, 1_001_000),
        (5_000_000, 5_001_000),
    ] {
        let mut residues = BTreeSet::new();
        for &n in &holdout_samples {
            if (low..high).contains(&n) {
                residues.insert(n % 6);
            }
        }
        assert_eq!(
            residues,
            BTreeSet::from([0i64, 2, 4]),
            "scale {low}..{high}"
        );
    }
    for &n in &explicit {
        assert_eq!(n % 6, 0);
        assert!(holdout_samples.contains(&n), "missing explicit sample {n}");
    }

    let holdout_rows = array(holdout, "rows");
    assert_eq!(holdout_rows.len(), HOLDOUT_N.len());
    for (row, expected_n) in holdout_rows.iter().zip(HOLDOUT_N.iter()) {
        assert_eq!(
            row.get("N").and_then(Json::as_i64),
            Some(i64::from(*expected_n))
        );
        assert_eq!(string(row, "candidate_id"), winner_id);
        assert_eq!(string(row, "config_sha256"), winner_config);
        verify_row_arithmetic(row, "holdout");
    }

    let verdict = string(holdout, "verdict").to_string();
    assert!(
        matches!(
            verdict.as_str(),
            "negative_finding" | "no_holdout_improvement"
        ),
        "real candidate set must stay an honest negative finding, got {verdict}"
    );
    assert!(!string(holdout, "verdict_reason").is_empty());
    let holdout_mean_difference = number(holdout, "holdout_mean_difference");
    let endpoint_stripped_mean_difference = number(holdout, "endpoint_stripped_mean_difference");
    let recomputed_mean = holdout_rows
        .iter()
        .map(|row| number(row, "signed_difference"))
        .sum::<f64>()
        / holdout_rows.len() as f64;
    assert!((holdout_mean_difference - recomputed_mean).abs() < 1e-12);
    assert!(endpoint_stripped_mean_difference.is_finite());
    let holdout_pass_count = holdout
        .get("holdout_pass_count")
        .and_then(Json::as_i64)
        .unwrap();
    assert_eq!(
        holdout_pass_count,
        holdout_rows
            .iter()
            .filter(|row| row.get("passes_threshold").and_then(Json::as_bool) == Some(true))
            .count() as i64
    );
    assert_eq!(
        holdout
            .get("all_endpoint_stripped_positive")
            .and_then(Json::as_bool),
        Some(
            holdout_rows
                .iter()
                .all(
                    |row| number(row.get("endpoint_stripped").unwrap(), "signed_difference") > 0.0
                )
        )
    );

    // Endpoint-stripping diagnostics cover every holdout row.
    let diagnostics = array(holdout, "endpoint_diagnostics");
    assert_eq!(diagnostics.len(), HOLDOUT_N.len());
    for (diagnostic, row) in diagnostics.iter().zip(holdout_rows) {
        assert_eq!(diagnostic.get("N"), row.get("N"));
        let full = number(diagnostic, "full_difference");
        let stripped = number(diagnostic, "endpoint_stripped_difference");
        let delta = number(diagnostic, "stripped_minus_full_difference");
        assert!((stripped - full - delta).abs() < 1e-12);
    }
    // Mod-6 strata: three rows per residue, each reported with real numbers.
    let mod6_holdout = holdout.get("mod6_strata").unwrap();
    for residue in ["0", "2", "4"] {
        let stratum = mod6_holdout.get(residue).unwrap();
        assert_eq!(stratum.get("count").and_then(Json::as_i64), Some(3));
        assert!(number(stratum, "mean_threshold") > 0.0);
        assert!(number(stratum, "mean_signed_difference").is_finite());
        assert_eq!(array(stratum, "samples").len(), 3);
    }

    // Small-prime-factor false discriminator: parity-blind control on holdout.
    let small_prime = holdout.get("small_prime_control").unwrap();
    assert_eq!(string(small_prime, "id"), "cand-pseudo-small-factor-5");
    assert_eq!(string(small_prime, "verdict"), "parity_blind");
    let small_prime_rows = array(small_prime, "rows");
    assert_eq!(small_prime_rows.len(), HOLDOUT_N.len());
    for row in small_prime_rows {
        assert_eq!(string(row, "split"), "holdout");
        assert_eq!(string(row, "candidate_id"), "cand-pseudo-small-factor-5");
        verify_row_arithmetic(row, "holdout");
    }
    assert_eq!(
        small_prime.get("pass_count").and_then(Json::as_i64),
        Some(0),
        "the small-prime control must not clear the rough threshold"
    );

    // The search runner-up is also evaluated on holdout for an honest
    // "no holdout improvement" comparison.
    let runner_up = holdout.get("runner_up").unwrap();
    assert_eq!(
        runner_up.get("available").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(array(runner_up, "rows").len(), HOLDOUT_N.len());
    let runner_up_mean = number(runner_up, "mean_difference");
    assert!(runner_up_mean.is_finite());

    // ---- loop_runner write-back ----
    let writeback = raw.get("loop_writeback").unwrap();
    assert_eq!(string(writeback, "final_status"), "failure");
    let rounds = array(writeback, "rounds");
    assert!(!rounds.is_empty());
    for round in rounds {
        let gate = round.get("gate").unwrap();
        assert_eq!(string(gate, "holdout_verdict"), verdict);
        let gate_evidence = gate.get("holdout_evidence").unwrap();
        assert_eq!(
            number(gate_evidence, "holdout_mean_difference"),
            holdout_mean_difference
        );
        assert_eq!(
            number(gate_evidence, "endpoint_stripped_mean_difference"),
            endpoint_stripped_mean_difference
        );
        assert_eq!(
            gate_evidence
                .get("holdout_samples")
                .and_then(Json::as_array)
                .unwrap()
                .len(),
            HOLDOUT_N.len()
        );
        assert_eq!(
            gate_evidence
                .get("small_prime_control_verdict")
                .and_then(Json::as_str),
            Some("parity_blind")
        );
        let blocked: Vec<&str> = array(gate, "blocked_reasons")
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert!(blocked.contains(&format!("holdout_{verdict}").as_str()));
        assert!(!blocked.contains(&"holdout_candidate_positive"));
        let constraints = round.get("failure_constraints").unwrap();
        assert_eq!(string(constraints, "holdout_verdict"), verdict);
        let evidence = constraints.get("holdout_evidence").unwrap();
        assert_eq!(string(evidence, "holdout_verdict"), verdict);
        assert_eq!(string(evidence, "winner_candidate_id"), winner_id);
        assert_eq!(string(evidence, "winner_config_sha256"), winner_config);
        assert_eq!(
            number(evidence, "holdout_mean_difference"),
            holdout_mean_difference
        );
        assert_eq!(
            evidence.get("calibration_mode").and_then(Json::as_bool),
            Some(false)
        );
        let reasons: Vec<&str> = array(constraints, "failure_reasons")
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert!(reasons.contains(&format!("holdout_{verdict}").as_str()));
    }
}

#[test]
fn real_bridge_runs_search_holdout_writeback_and_artifacts() {
    let deadline = Deadline::none();
    let raw = run_bridged_experiment(&deadline).expect("bridged experiment");
    verify_real_experiment(&raw);

    // Deterministic rerun: every raw byte and the canonical hash repeat.
    let again = run_bridged_experiment(&deadline).expect("deterministic rerun");
    assert_eq!(
        raw.to_pretty_sorted_string(),
        again.to_pretty_sorted_string()
    );
    assert_eq!(
        raw.get("canonical_sha256").and_then(Json::as_str),
        again.get("canonical_sha256").and_then(Json::as_str)
    );

    // Artifacts: raw JSON, canonical JSON, rows JSONL and hashes text.
    let artifacts = experiment_artifacts(&raw, "experiment_b_bridged").unwrap();
    let canonical_sha256 = string(&raw, "canonical_sha256");
    assert_eq!(artifacts.canonical_sha256, canonical_sha256);
    assert_eq!(
        sha256_hex(artifacts.canonical_json.as_bytes()),
        canonical_sha256
    );
    assert!(artifacts.hashes_txt.contains(&format!(
        "{canonical_sha256}  experiment_b_bridged_canonical.json"
    )));
    assert!(artifacts.hashes_txt.contains(&format!(
        "{}  experiment_b_bridged_raw.json",
        sha256_hex(artifacts.raw_json.as_bytes())
    )));
    assert!(artifacts.hashes_txt.contains(&format!(
        "{}  experiment_b_bridged_rows.jsonl",
        sha256_hex(artifacts.rows_jsonl.as_bytes())
    )));
    // Canonical JSON is compact, sorted and rounded to 9 decimals.
    let canonical = artifacts.canonical_json.trim_end();
    assert!(!canonical.contains('\n'));
    let reparsed = Json::parse(canonical).unwrap();
    assert_eq!(reparsed.get("canonical_sha256"), None);
    assert_no_null_or_placeholder(&reparsed, "canonical");
    // Rows JSONL covers all 60 search rows + 9 winner + 9 small-prime + 9 runner-up rows.
    let lines: Vec<&str> = artifacts.rows_jsonl.lines().collect();
    assert_eq!(lines.len(), 60 + 9 + 9 + 9);
    let mut roles = BTreeSet::new();
    for line in &lines {
        let row = Json::parse(line).unwrap();
        roles.insert(string(&row, "role").to_string());
        assert!(row.get("candidate_id").and_then(Json::as_str).is_some());
        assert!(row
            .get("signed_difference")
            .and_then(Json::as_f64)
            .is_some());
        assert!(
            row.get("split").and_then(Json::as_str) == Some("search")
                || row.get("split").and_then(Json::as_str) == Some("holdout")
        );
    }
    assert_eq!(
        roles,
        BTreeSet::from([
            "holdout_winner".to_string(),
            "runner_up".to_string(),
            "search_candidate".to_string(),
            "small_prime_control".to_string(),
        ])
    );
    // Write artifacts to a process-local temp directory and read them back.
    let dir = std::env::temp_dir().join(format!("pm_s7_bridge_artifacts_{}", std::process::id()));
    let (_, paths) = write_experiment_artifacts(&raw, &dir, "experiment_b_bridged").unwrap();
    assert_eq!(paths.len(), 4);
    for path in &paths {
        assert!(path.is_file(), "missing artifact {}", path.display());
    }
    assert_eq!(
        fs::read_to_string(dir.join("experiment_b_bridged_canonical.json")).unwrap(),
        artifacts.canonical_json
    );
    assert_eq!(
        fs::read_to_string(dir.join("experiment_b_bridged_rows.jsonl")).unwrap(),
        artifacts.rows_jsonl
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dual_sided_calibration_detects_injected_positive_and_rejects_uninjected_twin() {
    let deadline = Deadline::none();
    let base = default_candidates()[0].clone();
    let injected = NumericCandidateSpec {
        id: "cand-calibration-injected-positive".to_string(),
        injected_signal: CALIBRATION_INJECTED_SIGNAL,
        ..base.clone()
    };
    assert_eq!(base.injected_signal, 0.0);
    let candidates = vec![injected, base.clone()];
    let raw = run_bridged_experiment_with_candidates(&candidates, &deadline)
        .expect("calibration experiment");
    assert_no_null_or_placeholder(&raw, "raw");
    assert_eq!(
        raw.get("calibration_mode").and_then(Json::as_bool),
        Some(true)
    );

    // Positive side: the injected candidate wins search and clears holdout.
    let search = raw.get("search").unwrap();
    let winner = search.get("winner").unwrap();
    assert_eq!(string(winner, "id"), "cand-calibration-injected-positive");
    let winner_config = string(winner, "config_sha256").to_string();
    let ranking = array(search, "ranking");
    assert_eq!(
        string(&ranking[0], "id"),
        "cand-calibration-injected-positive"
    );
    assert_eq!(ranking[0].get("rank").and_then(Json::as_i64), Some(1));
    // The small-prime control is auto-appended when the candidate list lacks one.
    let candidates_json = array(search, "candidates");
    assert_eq!(candidates_json.len(), 3);
    assert!(candidates_json
        .iter()
        .any(
            |candidate| string(candidate, "id") == "cand-pseudo-small-factor-5"
                && candidate.get("parity_blind").and_then(Json::as_bool) == Some(true)
        ));

    let holdout = raw.get("holdout").unwrap();
    assert_eq!(string(holdout, "verdict"), "candidate_positive");
    assert_eq!(
        holdout.get("frozen_config_sha256").and_then(Json::as_str),
        Some(winner_config.as_str())
    );
    let holdout_mean = number(holdout, "holdout_mean_difference");
    assert!(
        holdout_mean > CALIBRATION_INJECTED_SIGNAL - 0.05,
        "injected candidate mean difference {holdout_mean} should carry the injected bias"
    );
    assert!(number(holdout, "endpoint_stripped_mean_difference") > 0.0);
    assert_eq!(
        holdout.get("holdout_pass_count").and_then(Json::as_i64),
        Some(HOLDOUT_N.len() as i64)
    );
    assert_eq!(
        holdout
            .get("all_endpoint_stripped_positive")
            .and_then(Json::as_bool),
        Some(true)
    );
    for row in array(holdout, "rows") {
        assert_eq!(number(row, "injected_signal"), CALIBRATION_INJECTED_SIGNAL);
        assert_eq!(
            row.get("passes_threshold").and_then(Json::as_bool),
            Some(true)
        );
        assert!(number(row, "signed_difference") > 0.2);
    }
    // Negative side: the same kernel with zero injection stays non-positive on
    // the very same holdout tables.
    let runner_up = holdout.get("runner_up").unwrap();
    assert_eq!(
        runner_up.get("available").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(string(runner_up, "id"), base.id.as_str());
    let runner_up_mean = number(runner_up, "mean_difference");
    assert!(
        runner_up_mean < 0.05,
        "zero-injection twin must not inherit the injected signal, got {runner_up_mean}"
    );
    assert_ne!(string(runner_up, "config_sha256"), winner_config);
    let twin_rows = array(runner_up, "rows");
    assert_eq!(twin_rows.len(), HOLDOUT_N.len());
    for row in twin_rows {
        assert_eq!(number(row, "injected_signal"), 0.0);
    }
    // Small-prime control remains parity-blind in calibration mode.
    let small_prime = holdout.get("small_prime_control").unwrap();
    assert_eq!(string(small_prime, "verdict"), "parity_blind");

    // Write-back: positive holdout verdict reaches the loop gate and failure
    // constraints, but calibration mode stays explicitly blocked.
    let writeback = raw.get("loop_writeback").unwrap();
    let rounds = array(writeback, "rounds");
    for round in rounds {
        let gate = round.get("gate").unwrap();
        assert_eq!(string(gate, "holdout_verdict"), "candidate_positive");
        let blocked: Vec<&str> = array(gate, "blocked_reasons")
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert!(blocked.contains(&"holdout_calibration_injected_signal"));
        assert!(!blocked
            .iter()
            .any(|reason| reason.starts_with("holdout_no_holdout")
                || reason.starts_with("holdout_negative_finding")
                || reason.starts_with("holdout_endpoint")));
        let constraints = round.get("failure_constraints").unwrap();
        assert_eq!(string(constraints, "holdout_verdict"), "candidate_positive");
        let evidence = constraints.get("holdout_evidence").unwrap();
        assert_eq!(
            evidence.get("calibration_mode").and_then(Json::as_bool),
            Some(true)
        );
        assert_eq!(number(evidence, "holdout_mean_difference"), holdout_mean);
    }
}

#[test]
fn cli_exposes_run_experiment_b_and_validates_prefix() {
    let executable = env!("CARGO_BIN_EXE_pm-parity-lab");
    let help = Command::new(executable).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("run-experiment-b"));
    let bad = Command::new(executable)
        .args(["run-experiment-b", "--prefix", "bad prefix"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("prefix"), "stderr: {stderr}");
}
