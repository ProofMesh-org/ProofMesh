//! Integration tests for engine-v1.2 Experiment C (#725 Round 5).
//!
//! The full-scale test runs the real CLI (`run-experiment-c`) with the frozen
//! experimental specification: 756 deduplicated dynamic-grammar candidates,
//! six search points, frozen Top-10 config digests, the six blind holdout
//! points with Liouville-reversal / endpoint / small-prime controls, and the
//! single `N = 50,000,000` champion check.  A cheaper frozen configuration is
//! used only for the same-seed canonical determinism check; it keeps the full
//! 756-candidate search grid and full Top-10 selection.

use pm_parity_lab::json::Json;
use pm_parity_lab::probe_bridge::{
    canonical_report_sha256, canonical_report_view, evaluate_candidate_row_with_reversal,
    generate_experiment_c_candidates, run_experiment_c, write_experiment_c_artifacts,
    ControlProfile, ExperimentCConfig, Kernel, NumericCandidateSpec, ReflectionKernel,
    WeightProfile, EXPERIMENT_C_HOLDOUT_N, EXPERIMENT_C_LARGE_N,
    EXPERIMENT_C_MIN_UNIQUE_CANDIDATES, EXPERIMENT_C_SEARCH_N, EXPERIMENT_C_TOP_K,
    THRESHOLD_MULTIPLIER,
};
use pm_parity_lab::sha256::sha256_hex;
use pm_parity_lab::sieve::{Deadline, Tables};
use pm_parity_lab::DataSplit;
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

fn boolean(value: &Json, key: &str) -> bool {
    value
        .get(key)
        .and_then(Json::as_bool)
        .unwrap_or_else(|| panic!("missing boolean field {key} in {value:?}"))
}

fn close(left: f64, right: f64, tolerance: f64, context: &str) {
    assert!(
        (left - right).abs() <= tolerance,
        "{context}: {left} vs {right} (tolerance {tolerance})"
    );
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

fn verify_row_arithmetic(row: &Json, split: &str, expected_n: u32) {
    assert_eq!(integer(row, "N"), i64::from(expected_n));
    assert_eq!(string(row, "split"), split);
    assert_eq!(integer(row, "residue_mod_6"), i64::from(expected_n % 6));
    let candidate_count = integer(row, "candidate_atom_count");
    let control_count = integer(row, "control_atom_count");
    assert!(candidate_count > 0 && control_count > 0);
    let candidate_mass = number(row, "candidate_mass");
    let control_mass = number(row, "control_mass");
    assert!(candidate_mass > 0.0 && control_mass > 0.0);
    let candidate_mean = number(row, "candidate_mean");
    let control_mean = number(row, "control_mean");
    let signed_difference = number(row, "signed_difference");
    close(
        candidate_mean * candidate_mass,
        number(row, "candidate_signed_sum"),
        1e-6,
        "candidate signed sum",
    );
    close(
        control_mean * control_mass,
        number(row, "control_signed_sum"),
        1e-6,
        "control signed sum",
    );
    close(
        candidate_mean - control_mean,
        signed_difference,
        1e-12,
        "signed difference",
    );
    let expected_threshold =
        THRESHOLD_MULTIPLIER * (1.0 / candidate_count as f64 + 1.0 / control_count as f64).sqrt();
    close(
        number(row, "threshold"),
        expected_threshold,
        1e-9,
        "threshold",
    );
    let passes = boolean(row, "passes_threshold");
    assert_eq!(passes, signed_difference > expected_threshold);
    close(
        number(row, "normalized_advantage"),
        signed_difference / expected_threshold,
        1e-9,
        "normalized advantage",
    );
    assert!(boolean(row, "support_nonzero"));
    close(number(row, "injected_signal"), 0.0, 0.0, "injection");
    let stripped = row.get("endpoint_stripped").unwrap();
    let stripped_difference = number(stripped, "signed_difference");
    close(
        number(stripped, "candidate_mean") - number(stripped, "control_mean"),
        stripped_difference,
        1e-12,
        "stripped difference",
    );
    assert!(integer(stripped, "endpoint_candidate_atoms_removed") >= 0);
    assert!(integer(stripped, "endpoint_control_atoms_removed") >= 0);
    // #725 R6-1: character-support alignment audit is carried by every row.
    assert!(boolean(row, "modulus_support_symmetry_ok"));
    let character_modulus = row.get("character_modulus").and_then(Json::as_i64);
    let candidate_support: Vec<i64> = array(row, "candidate_character_support")
        .iter()
        .map(|item| item.as_i64().unwrap())
        .collect();
    let control_support: Vec<i64> = array(row, "control_character_support")
        .iter()
        .map(|item| item.as_i64().unwrap())
        .collect();
    match character_modulus {
        Some(modulus) => {
            assert!(matches!(modulus, 3 | 4 | 5 | 8));
            assert!(!candidate_support.is_empty());
            assert_eq!(
                candidate_support, control_support,
                "candidate and control character supports must be identical modulo {modulus}"
            );
            for class in &candidate_support {
                assert!(*class > 0 && *class < modulus);
                assert_eq!(
                    gcd_u32(*class as u32, modulus as u32),
                    1,
                    "character support class {class} must be a unit modulo {modulus}"
                );
            }
        }
        None => {
            assert!(candidate_support.is_empty());
            assert!(control_support.is_empty());
        }
    }
}

fn verify_reversed_row(row: &Json) {
    let normal_difference = number(row, "signed_difference");
    let reversed_difference = number(row, "liouville_reversal_signed_difference");
    // Production candidates have injected_signal = 0, so reversing every
    // kernel sign negates candidate and control means exactly.
    close(
        reversed_difference + normal_difference,
        0.0,
        1e-8,
        "Liouville reversal identity",
    );
    close(
        number(row, "liouville_reversal_candidate_mean") + number(row, "candidate_mean"),
        0.0,
        1e-8,
        "reversed candidate mean",
    );
    close(
        number(row, "liouville_reversal_control_mean") + number(row, "control_mean"),
        0.0,
        1e-8,
        "reversed control mean",
    );
    assert_eq!(
        boolean(row, "liouville_reversal_negative"),
        reversed_difference < 0.0
    );
    let expected_all_controls = boolean(row, "passes_threshold")
        && number(row.get("endpoint_stripped").unwrap(), "signed_difference") > 0.0
        && reversed_difference < 0.0
        && boolean(row, "support_nonzero");
    assert_eq!(boolean(row, "all_controls_pass"), expected_all_controls);
}

fn verify_experiment_c_report(raw: &Json, full_scale: bool) {
    assert_eq!(string(raw, "schema"), "pm-parity-lab-experiment-c");
    assert_eq!(
        string(raw, "experiment"),
        "C_large_scale_cegis_parity_sieve"
    );
    assert_eq!(string(raw, "engine_version"), "1.2.1");
    assert_eq!(string(raw, "seed"), "725");
    assert_eq!(string(raw, "status"), "complete");
    assert!(!boolean(raw, "calibration_mode"));
    assert_eq!(string(raw, "engine_source_sha256").len(), 64);

    // ---- character-support diagnostics (#725 R6-1) ----
    let diagnostics = raw.get("diagnostics").unwrap();
    assert!(boolean(diagnostics, "modulus_support_symmetry_ok"));
    assert!(string(diagnostics, "character_support_policy").contains("gcd(k, q) = 1"));
    assert!(integer(diagnostics, "rows_checked") > 0);
    assert_eq!(
        integer(diagnostics, "rows_symmetric"),
        integer(diagnostics, "rows_checked")
    );
    assert!(integer(diagnostics, "character_rows_checked") > 0);
    assert_eq!(
        integer(diagnostics, "character_rows_symmetric"),
        integer(diagnostics, "character_rows_checked")
    );

    // ---- candidate generation ----
    let generation = raw.get("candidate_generation").unwrap();
    assert_eq!(integer(generation, "raw_generated"), 756);
    assert_eq!(integer(generation, "unique"), 756);
    assert_eq!(integer(generation, "duplicates"), 0);
    assert_eq!(integer(generation, "kernels"), 63);
    assert_eq!(integer(generation, "weight_control_templates"), 12);
    let families = array(generation, "families");
    assert_eq!(families.len(), 7);
    let family_total: i64 = families
        .iter()
        .map(|item| integer(item, "candidates"))
        .sum();
    assert_eq!(family_total, 756);
    assert!(string(generation, "grammar_mapping").contains("BilinearSlice"));
    assert!(string(generation, "grammar_mapping").contains("TrilinearSlice"));
    assert!(string(generation, "grammar_mapping").contains("RamanujanWeight"));

    // ---- CEGIS v1.2 + six-representation audit ----
    let cegis = raw.get("cegis").unwrap();
    assert_eq!(string(cegis, "stop_reason"), "barrier_broken_no_separator");
    assert_eq!(integer(cegis, "total_generated"), 1332);
    assert_eq!(integer(cegis, "total_obstructed"), 445);
    assert_eq!(integer(cegis, "total_barrier_breaking"), 887);
    assert_eq!(integer(cegis, "generations_completed"), 3);
    let counters = array(cegis, "generation_counters");
    assert_eq!(counters.len(), 3);
    let generated_sum: i64 = counters.iter().map(|item| integer(item, "generated")).sum();
    let obstructed_sum: i64 = counters
        .iter()
        .map(|item| integer(item, "obstructed"))
        .sum();
    let breaking_sum: i64 = counters
        .iter()
        .map(|item| integer(item, "barrier_breaking"))
        .sum();
    assert_eq!(generated_sum, 1332);
    assert_eq!(obstructed_sum, 445);
    assert_eq!(breaking_sum, 887);
    let closure = cegis.get("obstruction_closure").unwrap();
    assert!(boolean(closure, "barrier_algebraically_broken"));
    assert!(!boolean(closure, "separator_survives"));
    assert_eq!(integer(closure, "nullspace_dimension"), 0);
    assert_eq!(integer(closure, "constraint_rank"), 9);
    assert!(integer(closure, "added_masks") > 0);
    assert_eq!(
        integer(closure, "augmented_constraint_rows"),
        15 + integer(closure, "added_masks")
    );
    assert_eq!(
        cegis
            .get("separator_dictionary")
            .and_then(Json::as_array)
            .map(|items| items.len()),
        Some(9)
    );
    assert_eq!(
        cegis
            .get("separator_harman_dual")
            .and_then(Json::as_array)
            .map(|items| items.len()),
        Some(7)
    );
    assert_eq!(integer(cegis, "dual_rep_pairing_count"), 15);
    let high_priority = array(cegis, "high_priority_candidates");
    assert_eq!(high_priority.len(), 8);
    let audits = array(cegis, "high_priority_dual_rep_audit");
    assert_eq!(audits.len(), 8);
    for audit in audits {
        assert_eq!(integer(audit, "representation_count"), 6);
        assert_eq!(integer(audit, "pair_count"), 15);
        assert_eq!(integer(audit, "complementary_pair_count"), 7);
        assert_eq!(integer(audit, "non_complementary_pair_count"), 8);
        let pairings = array(audit, "pairings");
        assert_eq!(pairings.len(), 15);
        let mut pairs = BTreeSet::new();
        for (index, pairing) in pairings.iter().enumerate() {
            assert_eq!(integer(pairing, "pair_ordinal"), index as i64 + 1);
            assert!(boolean(pairing, "strict_equivalence_verified"));
            let key = (
                string(pairing, "left").to_string(),
                string(pairing, "right").to_string(),
            );
            assert!(pairs.insert(key));
            if boolean(pairing, "complementary") {
                assert!(
                    integer(pairing, "joint_exponent_tenths")
                        < integer(pairing, "best_individual_exponent_tenths")
                );
                assert!(integer(pairing, "complementary_gain_tenths") > 0);
                assert_eq!(array(pairing, "complementary_controls").len(), 2);
            } else {
                assert_eq!(
                    integer(pairing, "joint_exponent_tenths"),
                    integer(pairing, "best_individual_exponent_tenths")
                );
                assert_eq!(integer(pairing, "complementary_gain_tenths"), 0);
            }
        }
        assert_eq!(pairs.len(), 15);
        let best = audit.get("best_pairing").unwrap();
        assert!(boolean(best, "complementary"));
        assert_eq!(
            integer(best, "joint_exponent_tenths"),
            integer(audit, "best_joint_exponent_tenths")
        );
        let migration = audit.get("integer_migration").unwrap();
        assert_eq!(string(migration, "target_domain"), "IntegerStrongGoldbach");
        assert_eq!(string(migration, "circuit_breaker"), "R2");
        assert_eq!(
            string(migration, "r2_tier"),
            "R2_open_or_unproved_conjecture"
        );
        assert!(boolean(migration, "circuit_breaker_triggered"));
        assert!(boolean(migration, "integer_transfer_blocked"));
        assert!(boolean(migration, "hallucinated_transfer_prevented"));
        assert!(!boolean(migration, "compatible"));
        assert_eq!(integer(migration, "checked_pair_count"), 15);
        assert_eq!(integer(migration, "blocked_pair_count"), 15);
        assert!(boolean(migration, "exact_missing_theorem_list"));
        let missing: BTreeSet<&str> = array(migration, "missing_theorem_ids")
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert_eq!(
            missing,
            BTreeSet::from([
                "positive_char_derivative_fiber",
                "pellet_formula",
                "frobenius_deligne_etale_cohomology"
            ])
        );
        assert_eq!(array(migration, "missing_theorems").len(), 3);
    }

    // ---- Stage 1 search ----
    let search = raw.get("search").unwrap();
    let search_samples: Vec<u32> = array(search, "samples")
        .iter()
        .map(|item| item.as_i64().unwrap() as u32)
        .collect();
    assert_eq!(search_samples, EXPERIMENT_C_SEARCH_N.to_vec());
    assert_eq!(integer(search, "candidate_count"), 756);
    assert_eq!(integer(search, "eligible_count"), 708);
    let search_candidates = array(search, "candidates");
    assert_eq!(search_candidates.len(), 756);
    let ranking = array(search, "ranking");
    assert_eq!(ranking.len(), 756);
    let mut seen_ids = BTreeSet::new();
    let mut seen_configs = BTreeSet::new();
    for candidate in search_candidates {
        let id = string(candidate, "id").to_string();
        assert!(seen_ids.insert(id.clone()));
        let config = string(candidate, "config_sha256").to_string();
        assert_eq!(config.len(), 64);
        assert!(seen_configs.insert(config.clone()));
        assert!(
            string(candidate, "family").starts_with("reflection_")
                || string(candidate, "family").starts_with("bilinear_")
                || string(candidate, "family") == "small_prime_pseudo"
        );
        assert_eq!(
            integer(candidate, "rank") > 0,
            boolean(candidate, "eligible")
        );
        if boolean(candidate, "parity_blind") {
            assert!(!boolean(candidate, "eligible"));
            assert_eq!(integer(candidate, "rank"), 0);
        }
        let rows = array(candidate, "rows");
        assert_eq!(rows.len(), 6);
        for (row, expected_n) in rows.iter().zip(search_samples.iter()) {
            assert_eq!(string(row, "candidate_id"), id);
            assert_eq!(string(row, "config_sha256"), config);
            verify_row_arithmetic(row, "search", *expected_n);
        }
    }
    assert_eq!(seen_ids.len(), 756);
    assert_eq!(seen_configs.len(), 756);
    // Ranks: eligible candidates have 1..=eligible_count, the rest 0.
    let ranks: Vec<i64> = ranking.iter().map(|item| integer(item, "rank")).collect();
    let eligible_count = integer(search, "eligible_count") as usize;
    let mut sorted_ranks = ranks.clone();
    sorted_ranks.sort_unstable();
    sorted_ranks.dedup();
    assert_eq!(
        sorted_ranks,
        (0..=eligible_count as i64).collect::<Vec<_>>()
    );
    let winner = search.get("winner").unwrap();
    assert_eq!(string(winner, "id"), string(&ranking[0], "id"));
    assert_eq!(
        string(winner, "config_sha256"),
        string(&ranking[0], "config_sha256")
    );
    assert_eq!(
        string(winner, "frozen_config_sha256"),
        string(winner, "config_sha256")
    );
    assert_eq!(integer(&ranking[0], "rank"), 1);
    assert!(boolean(&ranking[0], "eligible"));
    assert_eq!(
        integer(winner, "search_pass_count"),
        integer(&ranking[0], "search_pass_count")
    );

    // ---- frozen Top-K ----
    let frozen = raw.get("frozen").unwrap();
    assert!(boolean(frozen, "frozen_before_holdout"));
    assert!(!boolean(frozen, "holdout_used_for_tuning"));
    assert_eq!(integer(frozen, "top_k_requested"), 10);
    assert_eq!(integer(frozen, "top_k_selected"), 10);
    let frozen_entries = array(frozen, "entries");
    assert_eq!(frozen_entries.len(), 10);
    assert_eq!(string(&frozen_entries[0], "role"), "champion");
    assert_eq!(string(&frozen_entries[0], "id"), string(winner, "id"));
    assert_eq!(
        string(&frozen_entries[0], "config_sha256"),
        string(winner, "config_sha256")
    );
    assert_eq!(string(&frozen_entries[1], "role"), "runner_up");
    assert_eq!(string(&frozen_entries[9], "role"), "small_prime_decoy");
    assert!(boolean(&frozen_entries[9], "parity_blind"));
    assert!(frozen_entries
        .iter()
        .any(|entry| string(entry, "role").starts_with("cross_family_")));
    let mut frozen_configs: Vec<String> = array(frozen, "frozen_config_sha256")
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect();
    assert_eq!(frozen_configs.len(), 10);
    let unique_frozen: BTreeSet<String> = frozen_configs.iter().cloned().collect();
    assert_eq!(unique_frozen.len(), 10);
    for (slot, entry) in frozen_entries.iter().enumerate() {
        assert_eq!(integer(entry, "slot"), slot as i64 + 1);
        assert_eq!(string(entry, "config_sha256"), frozen_configs[slot]);
        assert_eq!(string(entry, "config_sha256").len(), 64);
    }
    frozen_configs.dedup();
    assert_eq!(frozen_configs.len(), 10);
    // Search stage recorded every frozen candidate as selected.
    let selected_in_ranking = array(search, "ranking")
        .iter()
        .filter(|item| boolean(item, "selected_for_holdout"))
        .count();
    assert_eq!(selected_in_ranking, 10);

    // ---- blind holdout ----
    let holdout = raw.get("holdout").unwrap();
    let holdout_diagnostics = holdout.get("diagnostics").unwrap();
    assert!(boolean(holdout_diagnostics, "modulus_support_symmetry_ok"));
    let holdout_support_candidates = array(holdout_diagnostics, "holdout_candidates");
    assert_eq!(holdout_support_candidates.len(), 10);
    for candidate in holdout_support_candidates {
        assert!(boolean(candidate, "modulus_support_symmetry_ok"));
        assert_eq!(
            integer(candidate, "symmetric_rows"),
            integer(candidate, "rows")
        );
        assert_eq!(array(candidate, "row_support").len(), 6);
    }
    let holdout_samples: Vec<u32> = array(holdout, "samples")
        .iter()
        .map(|item| item.as_i64().unwrap() as u32)
        .collect();
    if full_scale {
        assert_eq!(holdout_samples, EXPERIMENT_C_HOLDOUT_N.to_vec());
    } else {
        assert_eq!(holdout_samples.len(), 6);
    }
    for residue in [0u32, 2, 4] {
        assert_eq!(
            holdout_samples
                .iter()
                .filter(|n| **n % 6 == residue)
                .count(),
            2
        );
    }
    assert!(!boolean(holdout, "holdout_used_for_tuning"));
    assert!(boolean(holdout, "frozen_before_holdout"));
    let top_k = array(holdout, "top_k");
    assert_eq!(top_k.len(), 10);
    let mut computed_pass_rows = 0i64;
    let mut computed_control_rows = 0i64;
    let mut positive: Vec<String> = Vec::new();
    for (slot, entry) in top_k.iter().enumerate() {
        assert_eq!(integer(entry, "slot"), slot as i64 + 1);
        assert_eq!(string(entry, "id"), string(&frozen_entries[slot], "id"));
        assert_eq!(
            string(entry, "config_sha256"),
            string(&frozen_entries[slot], "config_sha256")
        );
        let id = string(entry, "id").to_string();
        let parity_blind = boolean(entry, "parity_blind");
        let rows = array(entry, "rows");
        assert_eq!(rows.len(), 6);
        let mut pass_count = 0i64;
        let mut controls_count = 0i64;
        let mut differences = Vec::new();
        let mut stripped_differences = Vec::new();
        let mut reversal_differences = Vec::new();
        for (row, expected_n) in rows.iter().zip(holdout_samples.iter()) {
            assert_eq!(string(row, "candidate_id"), id);
            verify_row_arithmetic(row, "holdout", *expected_n);
            verify_reversed_row(row);
            if boolean(row, "passes_threshold") {
                pass_count += 1;
            }
            if boolean(row, "all_controls_pass") {
                controls_count += 1;
            }
            differences.push(number(row, "signed_difference"));
            stripped_differences.push(number(
                row.get("endpoint_stripped").unwrap(),
                "signed_difference",
            ));
            reversal_differences.push(number(row, "liouville_reversal_signed_difference"));
        }
        assert_eq!(integer(entry, "holdout_pass_count"), pass_count);
        assert_eq!(boolean(entry, "all_controls_pass"), controls_count == 6);
        let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
        close(
            number(entry, "holdout_mean_difference"),
            mean(&differences),
            1e-9,
            "holdout mean",
        );
        close(
            number(entry, "endpoint_stripped_mean_difference"),
            mean(&stripped_differences),
            1e-9,
            "stripped mean",
        );
        close(
            number(entry, "liouville_reversal_mean_difference"),
            mean(&reversal_differences),
            1e-9,
            "reversal mean",
        );
        assert_eq!(
            boolean(entry, "all_endpoint_stripped_positive"),
            stripped_differences.iter().all(|value| *value > 0.0)
        );
        assert_eq!(
            boolean(entry, "all_liouville_reversal_negative"),
            reversal_differences.iter().all(|value| *value < 0.0)
        );
        let verdict = string(entry, "verdict");
        let expected_verdict = if parity_blind {
            "parity_blind"
        } else if controls_count == 6 {
            "candidate_positive"
        } else if mean(&differences) <= 0.0
            || mean(&differences) <= number(entry, "search_mean_difference")
        {
            "no_holdout_improvement"
        } else {
            "negative_finding"
        };
        assert_eq!(verdict, expected_verdict, "verdict rule for slot {slot}");
        if verdict == "candidate_positive" {
            assert!(!parity_blind);
            positive.push(id.clone());
        }
        computed_pass_rows += pass_count;
        computed_control_rows += controls_count;
    }
    let positive_json: Vec<&str> = array(holdout, "positive_candidates")
        .iter()
        .map(|item| item.as_str().unwrap())
        .collect();
    assert_eq!(
        positive_json,
        positive.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(
        positive.len(),
        0,
        "seed 725 must be reported honestly as a negative sweep"
    );
    // The parity-blind decoy clears its numeric rows but is never positive.
    let decoy = top_k
        .iter()
        .find(|entry| string(entry, "role") == "small_prime_decoy")
        .expect("small-prime decoy");
    assert!(boolean(decoy, "parity_blind"));
    assert_eq!(string(decoy, "verdict"), "parity_blind");
    assert!(!positive.contains(&string(decoy, "id").to_string()));
    let small_prime = holdout.get("small_prime_control").unwrap();
    assert!(boolean(small_prime, "available"));
    assert_eq!(string(small_prime, "id"), string(decoy, "id"));
    assert_eq!(string(small_prime, "verdict"), "parity_blind");
    let small_prime_rows = array(small_prime, "rows");
    assert_eq!(small_prime_rows.len(), 6);
    assert_eq!(integer(small_prime, "pass_count"), 6);
    assert!(small_prime_rows
        .iter()
        .all(|row| boolean(row, "passes_threshold")));

    // ---- large-scale champion check ----
    let large = raw.get("large_scale").unwrap();
    if full_scale {
        assert!(boolean(large, "evaluated"));
        assert_eq!(integer(large, "N"), i64::from(EXPERIMENT_C_LARGE_N));
        assert_eq!(integer(large, "residue_mod_6"), 2);
        assert_eq!(string(large, "id"), string(winner, "id"));
        assert_eq!(
            string(large, "config_sha256"),
            string(winner, "config_sha256")
        );
        let row = large.get("row").unwrap();
        assert_eq!(string(row, "role"), "holdout_large_scale");
        assert_eq!(string(row, "candidate_id"), string(winner, "id"));
        assert_eq!(string(row, "split"), "holdout");
        verify_row_arithmetic(row, "holdout", EXPERIMENT_C_LARGE_N);
        verify_reversed_row(row);
        let controls = boolean(row, "passes_threshold")
            && number(row.get("endpoint_stripped").unwrap(), "signed_difference") > 0.0
            && number(row, "liouville_reversal_signed_difference") < 0.0
            && boolean(row, "support_nonzero");
        assert_eq!(boolean(row, "all_controls_pass"), controls);
        assert_eq!(boolean(large, "all_controls_pass"), controls);
        close(
            number(large, "signed_difference"),
            number(row, "signed_difference"),
            1e-12,
            "large signed difference",
        );
        let large_verdict = string(large, "verdict");
        let expected_large_verdict = if controls {
            "candidate_positive"
        } else if number(row, "signed_difference") <= 0.0 {
            "no_holdout_improvement"
        } else {
            "negative_finding"
        };
        assert_eq!(large_verdict, expected_large_verdict);
        let champion_positive = string(&top_k[0], "verdict") == "candidate_positive";
        assert_eq!(
            boolean(&raw.get("funnel").unwrap().clone(), "large_scale_confirmed"),
            champion_positive && controls
        );
    } else {
        assert!(!boolean(large, "evaluated"));
    }

    // ---- funnel consistency ----
    let funnel = raw.get("funnel").unwrap();
    assert_eq!(integer(funnel, "candidates_generated_raw"), 756);
    assert_eq!(integer(funnel, "candidates_unique"), 756);
    assert_eq!(integer(funnel, "candidates_eligible"), 708);
    assert_eq!(integer(funnel, "candidates_scored_stage1"), 756);
    assert_eq!(integer(funnel, "search_rows_evaluated"), 756 * 6);
    assert_eq!(integer(funnel, "top_k_frozen"), 10);
    assert_eq!(integer(funnel, "holdout_rows_evaluated"), 60);
    assert_eq!(
        integer(funnel, "holdout_rows_passing_threshold"),
        computed_pass_rows
    );
    assert_eq!(
        integer(funnel, "holdout_rows_all_controls_pass"),
        computed_control_rows
    );
    assert_eq!(
        integer(funnel, "holdout_positive_candidates"),
        positive.len() as i64
    );
    assert!(full_scale == boolean(funnel, "large_scale_evaluated"));
}

#[test]
fn sample_lists_match_the_v12_experiment_c_specification() {
    assert_eq!(
        EXPERIMENT_C_SEARCH_N,
        [10_000, 10_002, 10_004, 100_000, 100_002, 100_004]
    );
    assert_eq!(
        EXPERIMENT_C_HOLDOUT_N,
        [5_000_000, 5_000_002, 5_000_004, 10_000_000, 10_000_002, 10_000_004]
    );
    assert_eq!(EXPERIMENT_C_LARGE_N, 50_000_000);
    assert_eq!(EXPERIMENT_C_TOP_K, 10);
    assert_eq!(EXPERIMENT_C_MIN_UNIQUE_CANDIDATES, 500);
    for samples in [&EXPERIMENT_C_SEARCH_N[..], &EXPERIMENT_C_HOLDOUT_N[..]] {
        assert_eq!(samples.len(), 6);
        for residue in [0u32, 2, 4] {
            assert_eq!(samples.iter().filter(|n| **n % 6 == residue).count(), 2);
        }
        for sample in samples {
            assert!(sample.is_multiple_of(2));
        }
    }
    assert!(EXPERIMENT_C_LARGE_N.is_multiple_of(2));
    assert_eq!(EXPERIMENT_C_LARGE_N % 6, 2);
    let config = ExperimentCConfig::full(725);
    assert_eq!(config.search_n, EXPERIMENT_C_SEARCH_N.to_vec());
    assert_eq!(config.holdout_n, EXPERIMENT_C_HOLDOUT_N.to_vec());
    assert_eq!(config.large_n, Some(EXPERIMENT_C_LARGE_N));
    assert_eq!(config.top_k, 10);
    config.validate().unwrap();
    let mut invalid = config.clone();
    invalid.top_k = 1;
    assert!(invalid.validate().is_err());
    let mut invalid = config.clone();
    invalid.holdout_n = vec![101];
    assert!(invalid.validate().is_err());
    let mut invalid = config.clone();
    invalid.search_n.clear();
    assert!(invalid.validate().is_err());
    // The generated pool clears the >=500-candidate requirement and stays
    // deterministic across calls.
    let set = generate_experiment_c_candidates().unwrap();
    assert_eq!(set.unique, 756);
    assert!(set.unique >= EXPERIMENT_C_MIN_UNIQUE_CANDIDATES);
    assert_eq!(set.families.len(), 7);
}

#[test]
fn full_experiment_c_cli_run_writes_honest_artifacts() {
    let exe = env!("CARGO_BIN_EXE_pm-parity-lab");
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join("experiment_c_full_cli");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let output = Command::new(exe)
        .args([
            "run-experiment-c",
            "--out-dir",
            tmp.to_str().unwrap(),
            "--prefix",
            "experiment_c",
            "--seed",
            "725",
            "--timeout-secs",
            "600",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "run-experiment-c failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("experiment_c_canonical.json"));
    assert!(stdout.contains("C_large_scale_cegis_parity_sieve"));
    let raw_text = fs::read_to_string(tmp.join("experiment_c_raw.json")).unwrap();
    let canonical_text = fs::read_to_string(tmp.join("experiment_c_canonical.json")).unwrap();
    let rows_text = fs::read_to_string(tmp.join("experiment_c_rows.jsonl")).unwrap();
    let hashes_text = fs::read_to_string(tmp.join("experiment_c_hashes.txt")).unwrap();
    let raw = Json::parse(&raw_text).unwrap();
    verify_experiment_c_report(&raw, true);
    // Raw JSON carries real timings; canonical JSON strips them and is the
    // exact byte image hashed in the report.
    assert!(raw.get("timings").is_some());
    let canonical = canonical_report_view(&raw);
    assert_eq!(canonical.to_compact_sorted_string() + "\n", canonical_text);
    let digest = canonical_report_sha256(&canonical);
    assert_eq!(string(&raw, "canonical_sha256"), digest);
    assert!(!canonical_text.contains("\"timings\""));
    assert!(!canonical_text.contains("\"canonical_sha256\""));
    assert!(hashes_text.contains(&format!("{digest}  experiment_c_canonical.json")));
    assert!(hashes_text.contains(&format!(
        "{}  experiment_c_raw.json",
        sha256_hex(raw_text.as_bytes())
    )));
    assert!(hashes_text.contains(&format!(
        "{}  experiment_c_rows.jsonl",
        sha256_hex(rows_text.as_bytes())
    )));
    // JSONL: 756*6 search rows + 10*6 holdout rows + 1 large-scale row.
    let lines: Vec<&str> = rows_text.lines().collect();
    assert_eq!(lines.len(), 756 * 6 + 10 * 6 + 1);
    let mut role_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for line in &lines {
        let row = Json::parse(line).unwrap();
        let role = string(&row, "role").to_string();
        *role_counts.entry(role).or_insert(0) += 1;
    }
    assert_eq!(role_counts.get("search_candidate"), Some(&(756 * 6)));
    assert_eq!(role_counts.get("holdout_champion"), Some(&6));
    assert_eq!(role_counts.get("holdout_runner_up"), Some(&6));
    assert_eq!(role_counts.get("holdout_small_prime_decoy"), Some(&6));
    assert_eq!(role_counts.get("holdout_large_scale"), Some(&1));
    let holdout_role_count: usize = role_counts
        .iter()
        .filter(|(role, _)| role.starts_with("holdout_") && role.as_str() != "holdout_large_scale")
        .map(|(_, count)| *count)
        .sum();
    assert_eq!(holdout_role_count, 60);

    // ---- local (no large scale) artifact round trip ----
    let cheap = ExperimentCConfig {
        seed: 725,
        search_n: EXPERIMENT_C_SEARCH_N.to_vec(),
        holdout_n: vec![400_000, 400_002, 400_004, 500_000, 500_002, 500_004],
        large_n: None,
        top_k: 10,
        min_unique_candidates: 500,
    };
    let outcome = run_experiment_c(&cheap, &Deadline::none()).unwrap();
    verify_experiment_c_report(&outcome.raw, false);
    let dir = tmp.join("cheap");
    let (artifacts, paths) =
        write_experiment_c_artifacts(&outcome, &dir, "experiment_c_cheap").unwrap();
    assert_eq!(paths.len(), 4);
    assert_eq!(
        artifacts.canonical_sha256,
        string(&outcome.raw, "canonical_sha256")
    );
    assert_eq!(
        fs::read_to_string(dir.join("experiment_c_cheap_canonical.json")).unwrap(),
        artifacts.canonical_json
    );
}

#[test]
fn same_seed_canonical_sha_is_deterministic() {
    let config = ExperimentCConfig {
        seed: 725,
        search_n: EXPERIMENT_C_SEARCH_N.to_vec(),
        holdout_n: vec![400_000, 400_002, 400_004, 500_000, 500_002, 500_004],
        large_n: None,
        top_k: 10,
        min_unique_candidates: 500,
    };
    let first = run_experiment_c(&config, &Deadline::none()).unwrap();
    let second = run_experiment_c(&config, &Deadline::none()).unwrap();
    let first_canonical = canonical_report_view(&first.raw);
    let second_canonical = canonical_report_view(&second.raw);
    assert_eq!(first_canonical, second_canonical);
    let first_digest = canonical_report_sha256(&first_canonical);
    let second_digest = canonical_report_sha256(&second_canonical);
    assert_eq!(first_digest, second_digest);
    assert_eq!(string(&first.raw, "canonical_sha256"), first_digest);
    assert_eq!(string(&second.raw, "canonical_sha256"), second_digest);
    assert_eq!(first.rows_jsonl, second.rows_jsonl);
    // Search/ranking/frozen/holdout digests are identical while the raw
    // timings may differ.
    assert_eq!(
        first.raw.get("search").unwrap().get("winner"),
        second.raw.get("search").unwrap().get("winner")
    );
    assert_eq!(
        first.raw.get("frozen").unwrap().get("frozen_config_sha256"),
        second
            .raw
            .get("frozen")
            .unwrap()
            .get("frozen_config_sha256")
    );
    assert!(first.raw.get("timings").is_some());
    assert!(second.raw.get("timings").is_some());
    // Canonical artifacts written twice are byte-identical.
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join("experiment_c_determinism");
    let _ = fs::remove_dir_all(&base);
    let (first_artifacts, _) =
        write_experiment_c_artifacts(&first, &base.join("first"), "experiment_c").unwrap();
    let (second_artifacts, _) =
        write_experiment_c_artifacts(&second, &base.join("second"), "experiment_c").unwrap();
    assert_eq!(
        first_artifacts.canonical_json,
        second_artifacts.canonical_json
    );
    assert_eq!(first_artifacts.rows_jsonl, second_artifacts.rows_jsonl);
    assert_eq!(
        first_artifacts.canonical_sha256,
        second_artifacts.canonical_sha256
    );
    assert_eq!(
        fs::read(base.join("first").join("experiment_c_canonical.json")).unwrap(),
        fs::read(base.join("second").join("experiment_c_canonical.json")).unwrap()
    );
}

#[test]
fn experiment_c_cli_rejects_bad_arguments() {
    let exe = env!("CARGO_BIN_EXE_pm-parity-lab");
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join("experiment_c_bad_args");
    for args in [
        vec!["run-experiment-c".to_string()],
        vec![
            "run-experiment-c".to_string(),
            "--out-dir".to_string(),
            tmp.to_str().unwrap().to_string(),
            "--top-k".to_string(),
            "1".to_string(),
        ],
        vec![
            "run-experiment-c".to_string(),
            "--out-dir".to_string(),
            tmp.to_str().unwrap().to_string(),
            "--seed".to_string(),
            "not-a-number".to_string(),
        ],
        vec![
            "run-experiment-c".to_string(),
            "--out-dir".to_string(),
            tmp.to_str().unwrap().to_string(),
            "--bogus".to_string(),
            "x".to_string(),
        ],
        vec![
            "run-experiment-c".to_string(),
            "--out-dir".to_string(),
            tmp.to_str().unwrap().to_string(),
            "--skip-large-scale".to_string(),
            "--large-n".to_string(),
            "0".to_string(),
        ],
    ] {
        let output = Command::new(exe).args(&args).output().unwrap();
        assert!(!output.status.success(), "args {args:?} must fail closed");
    }
}

/// #725 R6-1 regression: the old Experiment C champion
/// `expc-4ce75be1224dda86` (weight `one`, control `rough_odd_unit_1/4`,
/// kernel `chi5(r)` with shift 2) produced signed differences of `-0.25` at
/// `N = 5,000,000 / 10,000,000` and `+0.25` elsewhere, because the rough
/// control atoms were never divisible by 5 while the candidate atoms were.
/// After character-support alignment both means share the restricted-character
/// average `-chi5(N + 2) / 3` and the contrast is an O(N^-1/2) fluctuation.
#[test]
fn mod5_character_control_artifact_eliminated() {
    let spec = NumericCandidateSpec::new(
        "expc-4ce75be1224dda86",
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
    spec.validate().unwrap();
    // The candidate configuration (and therefore its identity) is unchanged
    // by the control-support fix; only the evaluated support is aligned.
    assert_eq!(&spec.config_sha256()[..16], "3f99de41529a3734");
    assert_eq!(spec.id, "expc-4ce75be1224dda86");

    let tables = Tables::build(10_000_010, &Deadline::none()).unwrap();
    let mut divisible_by_5_rows = 0usize;
    let mut max_abs_difference = 0.0f64;
    for n in [
        5_000_000u32,
        5_000_002,
        5_000_004,
        10_000_000,
        10_000_002,
        10_000_004,
    ] {
        let (normal, reversed) = evaluate_candidate_row_with_reversal(
            &tables,
            &spec,
            n,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();

        // --- strictly aligned character support modulo 5 ---
        assert!(normal.modulus_support_symmetry_ok, "N={n} normal");
        assert!(reversed.modulus_support_symmetry_ok, "N={n} reversed");
        assert_eq!(normal.character_modulus, Some(5));
        assert_eq!(reversed.character_modulus, Some(5));
        assert_eq!(
            normal.candidate_character_support, normal.control_character_support,
            "candidate and control supports must coincide at N={n}"
        );
        let mut expected_support: Vec<u32> =
            (1..5u32).filter(|class| (n + 2) % 5 != *class).collect();
        expected_support.sort_unstable();
        assert_eq!(
            normal.candidate_character_support, expected_support,
            "support classes mod 5 at N={n}"
        );

        // --- the old deterministic ±0.25 contrast is gone ---
        let difference = normal.signed_difference;
        let threshold = normal.threshold;
        assert!(
            difference.abs() < threshold,
            "N={n}: residual |{difference}| must stay below threshold {threshold}"
        );
        assert!(
            difference.abs() < 0.02,
            "N={n}: residual |{difference}| must be O(N^-1/2), far below the old 0.25 artifact"
        );
        max_abs_difference = max_abs_difference.max(difference.abs());
        if n % 5 == 0 {
            divisible_by_5_rows += 1;
            // These are exactly the rows that used to give -0.25.
            assert!(
                difference > -0.02,
                "N={n}: mod-5 row must not reproduce the old -0.25 artifact"
            );
        } else {
            // These rows used to give +0.25.
            assert!(
                difference < 0.02,
                "N={n}: non-mod-5 row must not reproduce the old +0.25 artifact"
            );
        }
        assert!(
            (difference - chi5_of(n + 2) / 4.0).abs() > 0.1,
            "N={n}: legacy control contrast chi5(N+2)/4 must not reappear"
        );

        // --- both means carry the shared restricted-character average ---
        // mean of chi5 over the three surviving classes mod 5 is -chi5(N+2)/3.
        let shared_mean = -chi5_of(n + 2) / 3.0;
        assert!(
            (normal.candidate_mean - shared_mean).abs() < 0.01,
            "N={n}: candidate mean {} vs shared restricted mean {shared_mean}",
            normal.candidate_mean
        );
        assert!(
            (normal.control_mean - shared_mean).abs() < 0.01,
            "N={n}: control mean {} vs shared restricted mean {shared_mean}",
            normal.control_mean
        );

        // --- Liouville reversal still negates the contrast exactly ---
        close(
            reversed.signed_difference + difference,
            0.0,
            1e-8,
            "reversal identity",
        );
        close(
            reversed.candidate_mean + normal.candidate_mean,
            0.0,
            1e-8,
            "reversed candidate mean",
        );
        close(
            reversed.control_mean + normal.control_mean,
            0.0,
            1e-8,
            "reversed control mean",
        );
        assert!(normal.support_nonzero);
    }
    assert_eq!(divisible_by_5_rows, 2);
    assert!(
        max_abs_difference < 0.02,
        "largest residual |difference| was {max_abs_difference}"
    );
}

fn chi5_of(value: u32) -> f64 {
    match value % 5 {
        1 | 4 => 1.0,
        2 | 3 => -1.0,
        _ => 0.0,
    }
}
