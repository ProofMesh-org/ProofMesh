//! Engine v1.1 four-benchmark suite, deterministic canonical JSON regression
//! and CLI artifact regressions (#725 Round 4 R4-5).

use pm_parity_lab::benchmarks_v11::{
    run_v11_benchmarks, BENCHMARK_COUNT, CANONICAL_FILE_NAME, HASHES_FILE_NAME, RAW_FILE_NAME,
};
use pm_parity_lab::json::Json;
use pm_parity_lab::sha256::sha256_hex;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "pm-parity-lab-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pm-parity-lab"))
        .args(args)
        .output()
        .expect("run pm-parity-lab")
}

#[test]
fn v11_four_benchmarks_pass_and_canonical_core_is_deterministic() {
    let first = run_v11_benchmarks(725).expect("first benchmark run");
    let second = run_v11_benchmarks(725).expect("second benchmark run");
    assert_eq!(first.canonical_text, second.canonical_text);
    assert_eq!(first.canonical_sha256, second.canonical_sha256);
    assert_eq!(
        first.canonical_sha256,
        sha256_hex(first.canonical_text.as_bytes())
    );
    assert_eq!(first.seed, 725);
    assert_eq!(first.benchmarks_passed, BENCHMARK_COUNT);
    assert!(first.all_passed);
    assert_eq!(first.benchmarks_passed, 4);

    let canonical = Json::parse(&first.canonical_text).expect("parse canonical JSON");
    assert_eq!(
        canonical.get("schema").and_then(Json::as_str),
        Some("pm-parity-lab-v11-benchmarks")
    );
    assert_eq!(
        canonical.get("engine_version").and_then(Json::as_str),
        Some("1.1.0")
    );
    assert_eq!(canonical.get("seed").and_then(Json::as_str), Some("725"));
    let benchmarks = canonical
        .get("benchmarks")
        .and_then(Json::as_array)
        .expect("benchmarks array");
    assert_eq!(benchmarks.len(), BENCHMARK_COUNT);
    let names: Vec<&str> = benchmarks
        .iter()
        .map(|benchmark| {
            benchmark
                .get("name")
                .and_then(Json::as_str)
                .expect("benchmark name")
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "benchmark_1_vaughan_identity_rediscovery",
            "benchmark_2_heath_brown_k3_identity_rediscovery",
            "benchmark_3_harman_parameter_optimization",
            "benchmark_4_lichtman_and_inequality_chain",
        ]
    );
    for benchmark in benchmarks {
        assert_eq!(
            benchmark.get("passed").and_then(Json::as_bool),
            Some(true),
            "benchmark {:?} must pass",
            benchmark.get("name")
        );
    }

    // Benchmark 1: Vaughan identity residual zero plus dedup rate.
    let benchmark_1 = &benchmarks[0];
    let identity = benchmark_1.get("identity").expect("vaughan identity");
    assert_eq!(
        identity.get("mode").and_then(Json::as_str),
        Some("vaughan_k1")
    );
    assert_eq!(identity.get("verified").and_then(Json::as_bool), Some(true));
    assert_eq!(
        identity.get("residual_zero").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(identity.get("residual_l1").and_then(Json::as_i64), Some(0));
    assert_eq!(
        identity.get("max_abs_residual").and_then(Json::as_i64),
        Some(0)
    );
    let coefficients: Vec<i64> = identity
        .get("coefficients")
        .and_then(Json::as_array)
        .expect("coefficients")
        .iter()
        .map(|value| value.as_i64().expect("integer coefficient"))
        .collect();
    assert_eq!(coefficients, vec![1, -1, -1]);
    let dedup = benchmark_1.get("dedup").expect("dedup section");
    assert!(
        dedup
            .get("dedup_rate_ppm")
            .and_then(Json::as_i64)
            .expect("dedup ppm")
            > 0
    );
    assert_eq!(
        dedup.get("representatives_unique").and_then(Json::as_bool),
        Some(true)
    );
    let unique_families = dedup
        .get("unique_families")
        .and_then(Json::as_i64)
        .expect("unique families");
    let candidates = dedup
        .get("candidates")
        .and_then(Json::as_array)
        .expect("dedup candidates");
    assert_eq!(candidates.len() as i64, unique_families);
    assert_eq!(
        dedup
            .get("total_generated")
            .and_then(Json::as_i64)
            .expect("total generated"),
        24 * 9
    );
    assert_eq!(
        dedup
            .get("families_by_operator")
            .and_then(Json::as_array)
            .map(|items| items.len()),
        Some(6)
    );
    assert_eq!(
        dedup
            .get("canonical_family_digest")
            .and_then(Json::as_str)
            .map(str::len),
        Some(64)
    );

    // Benchmark 2: Heath-Brown K=3 dynamic-grammar rediscovery.
    let benchmark_2 = &benchmarks[1];
    let identity = benchmark_2.get("identity").expect("heath-brown identity");
    assert_eq!(
        identity.get("mode").and_then(Json::as_str),
        Some("heath_brown_k3")
    );
    assert_eq!(identity.get("order").and_then(Json::as_i64), Some(3));
    assert_eq!(identity.get("verified").and_then(Json::as_bool), Some(true));
    assert_eq!(
        identity.get("residual_zero").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(identity.get("residual_l1").and_then(Json::as_i64), Some(0));
    assert_eq!(
        identity.get("max_abs_residual").and_then(Json::as_i64),
        Some(0)
    );
    assert_eq!(identity.get("truncation_u").and_then(Json::as_i64), Some(4));
    let coefficients: Vec<i64> = identity
        .get("coefficients")
        .and_then(Json::as_array)
        .expect("coefficients")
        .iter()
        .map(|value| value.as_i64().expect("integer coefficient"))
        .collect();
    assert_eq!(coefficients, vec![1, -3, 3, -1, -1]);
    assert_eq!(
        identity
            .get("basis")
            .and_then(Json::as_array)
            .map(|items| items.len()),
        Some(5)
    );
    assert_eq!(
        identity.get("zero_relations_found").and_then(Json::as_i64),
        Some(2)
    );
    assert_eq!(
        identity.get("search_space").and_then(Json::as_i64),
        Some(16_807)
    );

    // Benchmark 3: Harman grid optimization with verified dual certificates.
    let benchmark_3 = &benchmarks[2];
    assert_eq!(
        benchmark_3.get("tamper_rejected").and_then(Json::as_bool),
        Some(true)
    );
    let evaluated = benchmark_3
        .get("evaluated_lp_solutions")
        .and_then(Json::as_i64)
        .expect("evaluated solutions");
    let verified = benchmark_3
        .get("verified_certificates")
        .and_then(Json::as_i64)
        .expect("verified certificates");
    assert!(evaluated > 0);
    assert_eq!(evaluated, verified);
    let invalid = benchmark_3
        .get("invalid_parameter_triples")
        .and_then(Json::as_i64)
        .expect("invalid triples");
    assert!(invalid > 0);
    let best = benchmark_3.get("best").expect("best parameters");
    assert_eq!(
        best.get("certificate_digest")
            .and_then(Json::as_str)
            .map(str::len),
        Some(64)
    );
    assert!(best
        .get("sieve_weight_upper_bound")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty()));
    let best_certificate = benchmark_3
        .get("best_full")
        .and_then(|section| section.get("certificate"))
        .expect("best certificate");
    assert_eq!(
        best_certificate
            .get("constraint_matrix")
            .and_then(Json::as_array)
            .map(|rows| rows.len()),
        Some(7)
    );

    // Benchmark 4: Lichtman complementarity plus 30-rule chain replacement.
    let benchmark_4 = &benchmarks[3];
    let lichtman = benchmark_4.get("lichtman").expect("lichtman section");
    assert_eq!(
        lichtman
            .get("function_field_passed")
            .and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        lichtman.get("integer_passed").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        lichtman.get("integer_fails_closed").and_then(Json::as_bool),
        Some(true)
    );
    let reported = lichtman
        .get("integer_missing_theorems_reported")
        .and_then(Json::as_array)
        .expect("reported missing theorems");
    assert_eq!(reported.len(), 3);
    let reported_ids: Vec<&str> = reported
        .iter()
        .map(|value| value.as_str().expect("theorem id"))
        .collect();
    let mut sorted_reported = reported_ids.clone();
    sorted_reported.sort_unstable();
    let mut expected = vec![
        "positive_char_derivative_fiber",
        "pellet_formula",
        "frobenius_deligne_etale_cohomology",
    ];
    expected.sort_unstable();
    assert_eq!(sorted_reported, expected);
    let chain = benchmark_4
        .get("inequality_chain")
        .expect("inequality chain section");
    assert_eq!(
        chain.get("rule_library_size").and_then(Json::as_i64),
        Some(30)
    );
    assert_eq!(chain.get("new_rule_count").and_then(Json::as_i64), Some(21));
    let chain_report = chain.get("report").expect("chain report");
    assert_eq!(
        chain_report
            .get("verified_improvement")
            .and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        chain_report.get("fail_closed").and_then(Json::as_bool),
        Some(false)
    );
    assert_eq!(
        chain_report.get("stop_reason").and_then(Json::as_str),
        Some("bottleneck_replaced_improved")
    );
    assert_eq!(
        chain_report
            .get("initial_final_exponent")
            .and_then(|exponent| exponent.get("theta"))
            .and_then(Json::as_str),
        Some("17/16")
    );
    assert_eq!(
        chain_report
            .get("initial_final_exponent")
            .and_then(|exponent| exponent.get("log_power"))
            .and_then(Json::as_str),
        Some("1/2")
    );
    assert_eq!(
        chain_report
            .get("bottleneck_step")
            .and_then(|step| step.get("rule"))
            .and_then(Json::as_str),
        Some("VaughanTypeI")
    );
    assert!(chain_report
        .get("gain_theta")
        .and_then(Json::as_str)
        .is_some_and(|value| value == "9/16"));
    assert_eq!(
        chain_report
            .get("best_replacement")
            .and_then(|trial| trial.get("replacement_rule"))
            .and_then(Json::as_str),
        Some("HarmanBuchstab")
    );
    assert_eq!(
        chain_report
            .get("best_replacement")
            .and_then(|trial| trial.get("delta_theta"))
            .and_then(Json::as_str),
        Some("-9/16")
    );
    assert_eq!(
        chain_report
            .get("best_replacement")
            .and_then(|trial| trial.get("delta_log"))
            .and_then(Json::as_str),
        Some("3/2")
    );
    let trials = chain_report
        .get("replacement_trials")
        .and_then(Json::as_array)
        .expect("replacement trials");
    assert_eq!(trials.len(), 20);
    assert!(trials.iter().any(|trial| {
        trial.get("rejection_code").and_then(Json::as_str) == Some("parity_obstruction")
    }));
    assert!(trials.iter().any(|trial| {
        trial.get("rejection_code").and_then(Json::as_str) == Some("placeholder_missing_lemma")
    }));
    assert!(trials.iter().any(|trial| {
        trial.get("rejection_code").and_then(Json::as_str) == Some("theta_above_max_input")
    }));
    assert!(trials.iter().any(|trial| {
        trial.get("rejection_code").and_then(Json::as_str) == Some("no_exponent_gain")
    }));
    assert_eq!(
        trials
            .iter()
            .filter(|trial| trial.get("improved").and_then(Json::as_bool) == Some(true))
            .count(),
        6
    );
    assert_eq!(
        chain
            .get("initial_rules")
            .and_then(Json::as_array)
            .map(|rules| rules.len()),
        Some(10)
    );

    // Summary, rule counts and canonical throughput core.
    let summary = canonical.get("summary").expect("summary");
    assert_eq!(
        summary.get("benchmarks_passed").and_then(Json::as_i64),
        Some(4)
    );
    assert_eq!(
        summary.get("benchmarks_total").and_then(Json::as_i64),
        Some(4)
    );
    assert_eq!(
        summary.get("all_passed").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        summary.get("rule_library_size").and_then(Json::as_i64),
        Some(30)
    );
    assert_eq!(
        summary.get("new_rule_count").and_then(Json::as_i64),
        Some(21)
    );
    let throughput = canonical.get("throughput").expect("throughput");
    let enumerated = throughput
        .get("candidates_enumerated")
        .and_then(Json::as_i64)
        .expect("enumerated candidates");
    assert!(
        enumerated >= 100_000,
        "throughput must enumerate >= 1e5 candidates"
    );
    assert_eq!(
        throughput.get("meets_minimum").and_then(Json::as_bool),
        Some(true)
    );
    assert!(throughput
        .get("unique_fingerprints")
        .and_then(Json::as_i64)
        .is_some_and(|value| value > 0));

    // Canonical JSON must not carry timing or path fields.
    assert!(canonical.get("timings").is_none());
    for key in ["elapsed_ms", "candidates_per_sec"] {
        assert!(
            throughput.get(key).is_none(),
            "canonical throughput must strip {key}"
        );
    }
    let canonical_text_lower = first.canonical_text.to_lowercase();
    assert!(!canonical_text_lower.contains("c:\\"));
    assert!(!canonical_text_lower.contains("d:\\"));
    assert!(!canonical_text_lower.contains("/users/"));

    // Raw JSON keeps the real measured timing fields.
    let raw = Json::parse(&first.raw_text).expect("parse raw JSON");
    for key in [
        "benchmark_1_ms",
        "benchmark_2_ms",
        "benchmark_3_ms",
        "benchmark_4_ms",
        "total_elapsed_ms",
    ] {
        let value = raw
            .get("timings")
            .and_then(|timings| timings.get(key))
            .and_then(Json::as_f64)
            .expect("raw timing field");
        assert!(value > 0.0, "{key} must be a positive measured duration");
    }
    let raw_throughput = raw.get("throughput").expect("raw throughput");
    let elapsed_ms = raw_throughput
        .get("elapsed_ms")
        .and_then(Json::as_f64)
        .expect("raw throughput elapsed");
    let candidates_per_sec = raw_throughput
        .get("candidates_per_sec")
        .and_then(Json::as_f64)
        .expect("raw throughput rate");
    assert!(elapsed_ms > 0.0);
    assert!(candidates_per_sec > 0.0);
    assert_eq!(
        raw_throughput
            .get("candidates_enumerated")
            .and_then(Json::as_i64),
        Some(enumerated)
    );
    assert_eq!(first.raw_sha256, sha256_hex(first.raw_text.as_bytes()));
    assert!(first
        .hashes_text
        .contains(&format!("canonical_sha256={}", first.canonical_sha256)));
    assert!(first
        .hashes_text
        .contains(&format!("raw_sha256={}", first.raw_sha256)));
    assert!(first.hashes_text.contains("all_passed=true"));
    assert!(first.hashes_text.contains("throughput_minimum=100000"));

    // A different seed changes the canonical core (the seed is part of it).
    let other = run_v11_benchmarks(726).expect("other seed");
    assert_ne!(first.canonical_sha256, other.canonical_sha256);
    assert!(other.all_passed);
}

#[test]
fn v11_same_seed_rerun_is_byte_identical_and_hash_stable() {
    let first = run_v11_benchmarks(2026_1215).expect("first run");
    let second = run_v11_benchmarks(2026_1215).expect("second run");
    assert_eq!(
        first.canonical_text.as_bytes(),
        second.canonical_text.as_bytes()
    );
    assert_eq!(first.canonical_sha256, second.canonical_sha256);
    assert_eq!(
        first.canonical_sha256,
        sha256_hex(second.canonical_text.as_bytes())
    );
    assert!(first.all_passed && second.all_passed);
    assert_eq!(
        first
            .raw_json
            .get("throughput")
            .and_then(|value| value.get("unique_fingerprints")),
        second
            .raw_json
            .get("throughput")
            .and_then(|value| value.get("unique_fingerprints"))
    );
}

#[test]
fn v11_cli_writes_artifacts_repeats_canonical_hash_and_rejects_bad_flags() {
    let temp_a = TempDir::new("v11-cli-a");
    let temp_b = TempDir::new("v11-cli-b");
    let output_a = run_cli(&[
        "run-v11-benchmarks",
        "--seed",
        "725",
        "--out-dir",
        temp_a.path().to_str().unwrap(),
    ]);
    assert!(
        output_a.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&output_a.stderr)
    );
    let output_b = run_cli(&[
        "run-v11-benchmarks",
        "--seed",
        "725",
        "--out-dir",
        temp_b.path().to_str().unwrap(),
    ]);
    assert!(
        output_b.status.success(),
        "second cli failed: {}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let canonical_a = fs::read(temp_a.path().join(CANONICAL_FILE_NAME)).unwrap();
    let canonical_b = fs::read(temp_b.path().join(CANONICAL_FILE_NAME)).unwrap();
    assert_eq!(canonical_a, canonical_b);
    let canonical_text = String::from_utf8(canonical_a).expect("utf-8 canonical");
    let canonical_sha = sha256_hex(canonical_text.as_bytes());
    let hashes_a = fs::read_to_string(temp_a.path().join(HASHES_FILE_NAME)).unwrap();
    let hashes_b = fs::read_to_string(temp_b.path().join(HASHES_FILE_NAME)).unwrap();
    assert!(hashes_a.contains(&format!("canonical_sha256={canonical_sha}")));
    assert!(hashes_b.contains(&format!("canonical_sha256={canonical_sha}")));
    assert!(hashes_a.contains("all_passed=true"));
    let raw_a = fs::read_to_string(temp_a.path().join(RAW_FILE_NAME)).unwrap();
    let hashes_raw_sha = hashes_a
        .lines()
        .find_map(|line| line.strip_prefix("raw_sha256="))
        .expect("raw sha line");
    assert_eq!(hashes_raw_sha, sha256_hex(raw_a.as_bytes()));
    assert!(raw_a.contains("\"timings\""));
    assert!(raw_a.contains("\"candidates_per_sec\""));
    let raw_json = Json::parse(&raw_a).expect("parse raw file");
    assert!(raw_json
        .get("throughput")
        .and_then(|throughput| throughput.get("candidates_per_sec"))
        .and_then(Json::as_f64)
        .is_some_and(|value| value > 0.0));
    let summary =
        Json::parse(String::from_utf8_lossy(&output_a.stdout).trim()).expect("cli summary JSON");
    assert_eq!(
        summary.get("schema").and_then(Json::as_str),
        Some("pm-parity-lab-v11-benchmarks")
    );
    assert_eq!(
        summary.get("all_passed").and_then(Json::as_bool),
        Some(true)
    );
    assert_eq!(
        summary.get("benchmarks_passed").and_then(Json::as_i64),
        Some(4)
    );
    assert_eq!(
        summary.get("canonical_sha256").and_then(Json::as_str),
        Some(canonical_sha.as_str())
    );
    assert_eq!(
        summary.get("canonical_file").and_then(Json::as_str),
        Some(CANONICAL_FILE_NAME)
    );
    assert_eq!(
        summary.get("raw_file").and_then(Json::as_str),
        Some(RAW_FILE_NAME)
    );
    assert_eq!(
        summary.get("hashes_file").and_then(Json::as_str),
        Some(HASHES_FILE_NAME)
    );

    let bad_seed = run_cli(&[
        "run-v11-benchmarks",
        "--seed",
        "not-a-number",
        "--out-dir",
        temp_a.path().to_str().unwrap(),
    ]);
    assert!(!bad_seed.status.success());
    assert!(String::from_utf8_lossy(&bad_seed.stderr)
        .contains("seed must be an unsigned 64-bit integer"));
    let missing_seed = run_cli(&[
        "run-v11-benchmarks",
        "--out-dir",
        temp_a.path().to_str().unwrap(),
    ]);
    assert!(!missing_seed.status.success());
    let missing_out_dir = run_cli(&["run-v11-benchmarks", "--seed", "725"]);
    assert!(!missing_out_dir.status.success());
    let unknown_flag = run_cli(&[
        "run-v11-benchmarks",
        "--seed",
        "725",
        "--out-dir",
        temp_a.path().to_str().unwrap(),
        "--bogus",
    ]);
    assert!(!unknown_flag.status.success());
    assert!(
        String::from_utf8_lossy(&unknown_flag.stderr).contains("unknown run-v11-benchmarks flag")
    );
}
