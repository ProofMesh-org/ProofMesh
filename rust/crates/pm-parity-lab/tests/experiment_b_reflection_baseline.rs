//! Experiment B engine baseline for `reflection_mobius` at search and holdout
//! scales.  The probe engine is real; the candidate-dictionary bridge from a
//! probe report into `loop_runner::run_loop` is NOT connected in this slice, so
//! this test deliberately reports baseline rows and a baseline comparison only.
//! It never presents a fixed demonstration sample as a candidate discovery.

use pm_parity_lab::json::Json;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn read_repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

fn scale_of(n: i64) -> &'static str {
    if (10_000..20_000).contains(&n) {
        "1e4"
    } else if (100_000..200_000).contains(&n) {
        "1e5"
    } else if (500_000..600_000).contains(&n) {
        "5e5"
    } else {
        "1e6"
    }
}

fn split_of(scale: &str) -> &'static str {
    match scale {
        "1e4" | "1e5" => "search",
        _ => "holdout",
    }
}

fn number(row: &Json, key: &str) -> f64 {
    row.get(key)
        .and_then(Json::as_f64)
        .unwrap_or_else(|| panic!("row lacks numeric {key}"))
}

fn scale_summary(scale: &str, rows: &[&Json]) -> Json {
    let mut samples = Vec::new();
    let mut residue_counts = [0i64; 3]; // residues 0, 2, 4
    let mut prime_means = Vec::new();
    let mut global_differences = Vec::new();
    let mut prime_masses = 0.0;
    let mut global_masses = 0.0;
    let mut delta_differences: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut delta_control_means: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut delta_z: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut delta_masses: BTreeMap<String, f64> = BTreeMap::new();
    for row in rows {
        let n = row.get("N").and_then(Json::as_i64).expect("row N");
        samples.push(Json::Int(n));
        let residue = row
            .get("detail")
            .and_then(|detail| detail.get("residue_mod_6"))
            .and_then(Json::as_i64)
            .expect("row residue_mod_6");
        if let Some(index) = match residue {
            0 => Some(0),
            2 => Some(1),
            4 => Some(2),
            _ => None,
        } {
            residue_counts[index] += 1;
        }
        let prime_mean = number(row, "prime_mean");
        let global_mean = number(row, "global_nu_plus_mean");
        prime_means.push(prime_mean);
        global_differences.push(prime_mean - global_mean);
        prime_masses += number(row, "prime_mass");
        global_masses += number(row, "global_nu_plus_mass");
        for delta in ["0.15", "0.25"] {
            let control = row
                .get("rough_controls")
                .and_then(|controls| controls.get(delta))
                .unwrap_or_else(|| panic!("row lacks rough control {delta}"));
            delta_differences
                .entry(delta.to_string())
                .or_default()
                .push(
                    control
                        .get("difference")
                        .and_then(Json::as_f64)
                        .expect("control difference"),
                );
            delta_control_means
                .entry(delta.to_string())
                .or_default()
                .push(
                    control
                        .get("mean")
                        .and_then(Json::as_f64)
                        .expect("control mean"),
                );
            delta_z
                .entry(delta.to_string())
                .or_default()
                .push(control.get("z").and_then(Json::as_i64).expect("control z"));
            *delta_masses.entry(delta.to_string()).or_default() +=
                control.get("mass").and_then(Json::as_f64).unwrap_or(0.0);
        }
    }
    let mean = |values: &[f64]| {
        if values.is_empty() {
            None
        } else {
            Some(values.iter().sum::<f64>() / values.len() as f64)
        }
    };
    let candidate = Json::Null;
    Json::object(vec![
        ("scale", Json::String(scale.to_string())),
        ("split", Json::String(split_of(scale).to_string())),
        ("samples", Json::Array(samples)),
        ("sample_count", Json::Int(rows.len() as i64)),
        (
            "residue_mod_6_counts",
            Json::object(vec![
                ("0", Json::Int(residue_counts[0])),
                ("2", Json::Int(residue_counts[1])),
                ("4", Json::Int(residue_counts[2])),
            ]),
        ),
        (
            "residue_mod_6_zero_has_sample",
            Json::Bool(residue_counts[0] > 0),
        ),
        (
            "prime_mean_baseline",
            mean(&prime_means).map(Json::Float).unwrap_or(Json::Null),
        ),
        (
            "global_signed_difference_mean",
            mean(&global_differences)
                .map(Json::Float)
                .unwrap_or(Json::Null),
        ),
        ("prime_mass_total", Json::Float(prime_masses)),
        ("global_mass_total", Json::Float(global_masses)),
        (
            "rough_delta_summaries",
            Json::from_pairs(
                ["0.15", "0.25"]
                    .iter()
                    .map(|delta| {
                        (
                            delta.to_string(),
                            Json::object(vec![
                                (
                                    "signed_difference_prime_minus_control_mean",
                                    mean(&delta_differences[*delta])
                                        .map(Json::Float)
                                        .unwrap_or(Json::Null),
                                ),
                                (
                                    "control_mean_baseline",
                                    mean(&delta_control_means[*delta])
                                        .map(Json::Float)
                                        .unwrap_or(Json::Null),
                                ),
                                (
                                    "z_values",
                                    Json::Array(
                                        delta_z[*delta].iter().map(|z| Json::Int(*z)).collect(),
                                    ),
                                ),
                                ("control_mass_total", Json::Float(delta_masses[*delta])),
                            ]),
                        )
                    })
                    .collect(),
            ),
        ),
        ("candidate_value", candidate),
    ])
}

fn build_baseline() -> Json {
    let candidate_text = read_repo_file("../../../docs/research/reflection_mobius.v02.json");
    let report_text = read_repo_file("../../../docs/research/reflection_mobius.v02.report.json");
    let candidate = Json::parse(&candidate_text).expect("candidate JSON");
    let report = Json::parse(&report_text).expect("report JSON");
    assert_eq!(
        candidate.get("probe_type").and_then(Json::as_str),
        Some("reflection_mobius")
    );
    assert_eq!(
        report.get("candidate_id").and_then(Json::as_str),
        Some("goldbach-reflection_mobius-v02")
    );
    assert_eq!(
        report.get("proof_status").and_then(Json::as_str),
        Some("numerical")
    );
    let rows = report.get("rows").and_then(Json::as_array).expect("rows");
    let mut row_json = Vec::new();
    let mut scale_rows: BTreeMap<&'static str, Vec<&Json>> = BTreeMap::new();
    for row in rows {
        let n = row.get("N").and_then(Json::as_i64).expect("N");
        let scale = scale_of(n);
        let residue = row
            .get("detail")
            .and_then(|detail| detail.get("residue_mod_6"))
            .and_then(Json::as_i64)
            .expect("residue");
        let prime_mean = number(row, "prime_mean");
        let global_mean = number(row, "global_nu_plus_mean");
        let mut controls = Vec::new();
        for delta in ["0.15", "0.25"] {
            let control = row
                .get("rough_controls")
                .and_then(|controls| controls.get(delta))
                .expect("rough control");
            let control_mean = control.get("mean").and_then(Json::as_f64).expect("mean");
            let reported_difference = control
                .get("difference")
                .and_then(Json::as_f64)
                .expect("difference");
            assert!((reported_difference - (prime_mean - control_mean)).abs() < 1e-12);
            controls.push((
                delta.to_string(),
                Json::object(vec![
                    (
                        "z",
                        Json::Int(control.get("z").and_then(Json::as_i64).unwrap_or(0)),
                    ),
                    ("mean", Json::Float(control_mean)),
                    (
                        "mass",
                        Json::Float(control.get("mass").and_then(Json::as_f64).unwrap_or(0.0)),
                    ),
                    (
                        "signed_difference_prime_minus_control",
                        Json::Float(reported_difference),
                    ),
                ]),
            ));
        }
        let global_difference = prime_mean - global_mean;
        assert!((global_difference - (prime_mean - global_mean)).abs() < 1e-12);
        row_json.push(Json::object(vec![
            ("N", Json::Int(n)),
            ("scale", Json::String(scale.to_string())),
            ("split", Json::String(split_of(scale).to_string())),
            ("residue_mod_6", Json::Int(residue)),
            ("prime_mean_baseline", Json::Float(prime_mean)),
            ("prime_mass", Json::Float(number(row, "prime_mass"))),
            ("global_nu_plus_mean", Json::Float(global_mean)),
            (
                "global_nu_plus_mass",
                Json::Float(number(row, "global_nu_plus_mass")),
            ),
            (
                "signed_difference_prime_minus_global",
                Json::Float(global_difference),
            ),
            ("rough_controls", Json::from_pairs(controls)),
            ("candidate_value", Json::Null),
        ]));
        scale_rows.entry(scale).or_default().push(row);
    }
    let mut summaries = Vec::new();
    for scale in ["1e4", "1e5", "5e5", "1e6"] {
        let rows = scale_rows.get(scale).cloned().unwrap_or_default();
        assert!(!rows.is_empty(), "missing baseline scale {scale}");
        summaries.push(scale_summary(scale, &rows));
    }
    let search_rows = rows
        .iter()
        .filter(|row| {
            let n = row.get("N").and_then(Json::as_i64).unwrap_or(0);
            split_of(scale_of(n)) == "search"
        })
        .count();
    let holdout_rows = rows.len() - search_rows;
    assert_eq!(search_rows, 4);
    assert_eq!(holdout_rows, 4);

    Json::object(vec![
        ("experiment", Json::String("B_reflection_mobius_engine_baseline".to_string())),
        (
            "status",
            Json::String("baseline_only_candidate_bridge_not_connected".to_string()),
        ),
        (
            "candidate_bridge",
            Json::object(vec![
                ("connected", Json::Bool(false)),
                (
                    "disconnect",
                    Json::String(
                        "probes::run_probe_with_source emits ProbeReport rows; loop_runner::run_loop consumes abstract DictionaryRequirement/DictTerm state. There is no adapter from probe rows to dictionary/ledger candidate evaluation, so no search-set candidate selection or holdout candidate score is claimed."
                            .to_string(),
                    ),
                ),
                ("search_candidate_evaluated", Json::Bool(false)),
                ("holdout_candidate_evaluated", Json::Bool(false)),
            ]),
        ),
        (
            "probe_contract",
            Json::object(vec![
                (
                    "statistic",
                    Json::String(
                        "Liouville lambda_at(r), not Mobius mu, although the probe/candidate id is reflection_mobius"
                            .to_string(),
                    ),
                ),
                (
                    "endpoints",
                    Json::String(
                        "k runs over odd 3<=k<n; reflected r=n+shift-k; r<1 or r>sieve_limit is skipped; for shift=0 and even N, r is odd in [1,N-3], so r=1 and r=N-3 endpoints are included"
                            .to_string(),
                    ),
                ),
                (
                    "zeros",
                    Json::String(
                        "lambda(r)=0 contributes zero to signed sums; prime_mass counts ln(k) for every prime k and global/rough masses count lambda(k)=1 composites regardless of lambda(r), so zero-sign atoms remain in the mean denominator"
                            .to_string(),
                    ),
                ),
                (
                    "weights",
                    Json::String(
                        "prime k: ln(k); composite k with lambda(k)=1: 2; rough control additionally requires smallest_prime_factor(k)>max(z,2), z=floor(N^delta)"
                            .to_string(),
                    ),
                ),
                (
                    "normalization",
                    Json::String(
                        "reported mean = signed_sum/mass; mass=0 yields null; row signed difference = prime_mean - control_mean"
                            .to_string(),
                    ),
                ),
            ]),
        ),
        (
            "frozen_parameters",
            Json::object(vec![
                ("candidate_config", Json::String("docs/research/reflection_mobius.v02.json".to_string())),
                ("roughness_exp", Json::Array(vec![Json::Float(0.15), Json::Float(0.25)])),
                ("global_control", Json::Bool(true)),
                ("search_scales", Json::Array(vec![Json::String("1e4".to_string()), Json::String("1e5".to_string())])),
                ("holdout_scales", Json::Array(vec![Json::String("5e5".to_string()), Json::String("1e6".to_string())])),
                ("search_row_count", Json::Int(search_rows as i64)),
                ("holdout_row_count", Json::Int(holdout_rows as i64)),
                (
                    "candidate_selection_criterion",
                    Json::String(
                        "frozen before seeing holdout: a dictionary feedback candidate must be generated from the first unresolved search counterexample, reduce at least one search counterexample, and preserve both rough controls; not executed because the bridge is not connected"
                            .to_string(),
                    ),
                ),
                ("search_budget", Json::Int(0)),
                ("holdout_used_for_tuning", Json::Bool(false)),
            ]),
        ),
        (
            "signed_difference_definition",
            Json::String("prime_mean minus rough-control mean (and prime_mean minus global mean); positive means the prime mean exceeds the control".to_string()),
        ),
        (
            "rough_control_verdict",
            Json::String(
                report
                    .get("rough_control_verdict")
                    .and_then(Json::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            ),
        ),
        ("rows", Json::Array(row_json)),
        ("scale_summaries", Json::Array(summaries)),
        (
            "candidate_metrics",
            Json::object(vec![
                ("old_counterexamples_eliminated", Json::Null),
                ("new_failures", Json::Null),
                ("holdout_verdict", Json::String("not_evaluated".to_string())),
                (
                    "holdout_improvement_claim",
                    Json::String("none: candidate bridge not connected; engine baseline is reported, not a discovery".to_string()),
                ),
            ]),
        ),
        (
            "sampling_note",
            Json::String(
                "5e5 has no row with residue_mod_6=0 in this config (500000 mod 6=2, 500002 mod 6=4); that 6-divisible holdout group is unresolved. Other scales have a divisible-by-6 sample."
                    .to_string(),
            ),
        ),
    ])
}

#[test]
fn reflection_mobius_baseline_is_reported_without_candidate_claims() {
    let baseline = build_baseline();
    println!(
        "EXPERIMENT_B_BASELINE_BEGIN\n{}\nEXPERIMENT_B_BASELINE_END",
        baseline.to_pretty_sorted_string()
    );
}
