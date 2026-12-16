//! Engine v1.1 four-benchmark harness (#725 Round 4 R4-5).
//!
//! Runs the four known-answer benchmarks, emits a deterministic canonical
//! JSON core, an extended raw JSON with real timing fields, and a SHA-256
//! hash manifest.  Timing values never enter the canonical JSON.

use crate::dual_rep::{
    evaluate_dual_representations, DualRepFixture, INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS,
};
use crate::harman_opt::{solve_harman_lp, verify_dual_certificate, HarmanSolution, Rational};
use crate::ineq_tracker::{search_best_inequality_chain, AnalyticRule, AnalyticTarget};
use crate::json::Json;
use crate::operator_grammar::{
    benchmark_candidate_enumeration, expand_dynamic_grammar, search_identity_relation, IdentityMode,
};
use crate::sha256::sha256_hex;
use crate::{LabError, LabResult};
use std::cmp::Ordering;
use std::fs;
use std::path::Path;
use std::time::Instant;

pub const ENGINE_VERSION: &str = "1.1.0";
pub const BENCHMARK_COUNT: usize = 4;
pub const MIN_THROUGHPUT_CANDIDATES: u64 = 100_000;
pub const RAW_FILE_NAME: &str = "r4_v11_benchmarks_raw.json";
pub const CANONICAL_FILE_NAME: &str = "r4_v11_benchmarks_canonical.json";
pub const HASHES_FILE_NAME: &str = "r4_v11_benchmarks_hashes.txt";
pub const IDENTITY_BOUND: u32 = 256;
pub const IDENTITY_CUTOFF_DEN: u8 = 64;
pub const CHAIN_NODE_BUDGET: usize = 4096;
pub const CHAIN_MAX_DEPTH: usize = 2;

fn rat(num: i128, den: i128) -> Rational {
    Rational::new(num, den).expect("hard-coded rational is valid")
}

fn json_u64(value: u64) -> Json {
    match i64::try_from(value) {
        Ok(small) => Json::Int(small),
        Err(_) => Json::String(value.to_string()),
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Benchmark 1: Vaughan (K = 1) identity rediscovery with zero integer
/// residual plus dynamic-grammar dedup statistics.
fn benchmark_vaughan_identity(seed: u64) -> LabResult<(Json, bool, f64)> {
    let started = Instant::now();
    let identity =
        search_identity_relation(IdentityMode::VaughanK1, IDENTITY_CUTOFF_DEN, IDENTITY_BOUND)?;
    let grammar = expand_dynamic_grammar(seed, usize::MAX / 2)?;
    let dedup_rate_ppm = grammar.dedup_rate_ppm();
    let representatives_unique = grammar.unique_families == grammar.candidates.len();
    let family_digest = {
        let mut fingerprints: Vec<&str> = grammar
            .candidates
            .iter()
            .map(|candidate| candidate.canonical_fingerprint.as_str())
            .collect();
        fingerprints.sort_unstable();
        sha256_hex(fingerprints.join("\n").as_bytes())
    };
    let passed = identity.verified
        && identity.residual_zero
        && identity.residual_l1 == 0
        && identity.max_abs_residual == 0
        && identity.matches_expected_relation
        && identity.coefficients == vec![1, -1, -1]
        && identity.lhs_rhs_equal
        && grammar.exhausted
        && !grammar.budget_exhausted
        && representatives_unique
        && grammar.dedup_rate.is_positive()
        && dedup_rate_ppm > 0;
    let details = Json::object(vec![
        (
            "name",
            Json::String("benchmark_1_vaughan_identity_rediscovery".to_string()),
        ),
        ("target", Json::String("vaughan_k1_identity".to_string())),
        ("passed", Json::Bool(passed)),
        ("identity", identity.to_json()),
        (
            "dedup",
            Json::object(vec![
                (
                    "grammar_instances",
                    Json::Int(grammar.grammar_instances as i64),
                ),
                ("raw_variants_per_instance", Json::Int(9)),
                ("total_generated", Json::Int(grammar.total_generated as i64)),
                ("unique_families", Json::Int(grammar.unique_families as i64)),
                (
                    "duplicate_occurrences",
                    Json::Int(grammar.duplicate_occurrences as i64),
                ),
                ("dedup_rate", Json::String(grammar.dedup_rate.to_string())),
                ("dedup_rate_ppm", Json::Int(dedup_rate_ppm as i64)),
                ("representatives_unique", Json::Bool(representatives_unique)),
                ("canonical_family_digest", Json::String(family_digest)),
                ("budget_exhausted", Json::Bool(grammar.budget_exhausted)),
                ("exhausted", Json::Bool(grammar.exhausted)),
                (
                    "stop_reason",
                    grammar
                        .stop_reason
                        .as_ref()
                        .map(|value| Json::String(value.clone()))
                        .unwrap_or(Json::Null),
                ),
                (
                    "families_by_operator",
                    Json::Array(
                        grammar
                            .families_by_operator
                            .iter()
                            .map(|(kind, count)| {
                                Json::object(vec![
                                    ("operator_kind", Json::String(kind.clone())),
                                    ("families", Json::Int(*count as i64)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "candidates",
                    Json::Array(
                        grammar
                            .candidates
                            .iter()
                            .map(|candidate| candidate.to_json())
                            .collect(),
                    ),
                ),
            ]),
        ),
    ]);
    let elapsed = elapsed_ms(started);
    Ok((details, passed, elapsed))
}

/// Benchmark 2: Heath-Brown K = 3 identity rediscovery through the dynamic
/// `TruncMuPower` grammar with exact integer residual verification.
fn benchmark_heath_brown_k3() -> LabResult<(Json, bool, f64)> {
    let started = Instant::now();
    let identity = search_identity_relation(
        IdentityMode::HeathBrownK3,
        IDENTITY_CUTOFF_DEN,
        IDENTITY_BOUND,
    )?;
    let passed = identity.verified
        && identity.order == 3
        && identity.residual_zero
        && identity.residual_l1 == 0
        && identity.max_abs_residual == 0
        && identity.matches_expected_relation
        && identity.coefficients == vec![1, -3, 3, -1, -1]
        && identity.basis.len() == 5
        && identity.zero_relations_found == 2
        && identity.truncation_u == 4
        && identity.lhs_rhs_equal;
    let details = Json::object(vec![
        (
            "name",
            Json::String("benchmark_2_heath_brown_k3_identity_rediscovery".to_string()),
        ),
        (
            "target",
            Json::String("heath_brown_k3_identity".to_string()),
        ),
        ("passed", Json::Bool(passed)),
        ("identity", identity.to_json()),
    ]);
    let elapsed = elapsed_ms(started);
    Ok((details, passed, elapsed))
}

/// Benchmark 3: Harman/Buchstab parameter-grid optimization with exact
/// rational dual certificates, verified independently for every grid point.
fn benchmark_harman_parameter_optimization() -> LabResult<(Json, bool, f64)> {
    let started = Instant::now();
    let theta_grid = [rat(1, 4), rat(1, 2), rat(3, 4)];
    let alpha1_grid = [
        rat(1, 8),
        rat(1, 6),
        rat(1, 5),
        rat(1, 4),
        rat(1, 3),
        rat(2, 5),
        rat(1, 2),
    ];
    let alpha2_grid = [
        rat(1, 3),
        rat(2, 5),
        rat(1, 2),
        rat(3, 5),
        rat(2, 3),
        rat(3, 4),
        rat(4, 5),
        rat(5, 6),
    ];
    let mut parameter_triples = 0usize;
    let mut invalid_triples = 0usize;
    let mut evaluated_solutions = 0usize;
    let mut verified_certificates = 0usize;
    let mut best: Option<(Rational, Rational, Rational, HarmanSolution)> = None;
    for theta in theta_grid {
        for alpha1 in alpha1_grid {
            for alpha2 in alpha2_grid {
                parameter_triples += 1;
                let solution = match solve_harman_lp(theta, alpha1, alpha2) {
                    Ok(solution) => solution,
                    Err(_) => {
                        invalid_triples += 1;
                        continue;
                    }
                };
                evaluated_solutions += 1;
                if verify_dual_certificate(&solution.certificate).is_ok() {
                    verified_certificates += 1;
                }
                let better = match &best {
                    None => true,
                    Some((best_theta, best_alpha1, best_alpha2, best_solution)) => {
                        let objective_cmp = solution
                            .finite_relaxation_optimum
                            .checked_cmp(best_solution.finite_relaxation_optimum)
                            .map_err(LabError::Invalid)?;
                        match objective_cmp {
                            Ordering::Less => true,
                            Ordering::Greater => false,
                            Ordering::Equal => {
                                let theta_cmp =
                                    theta.checked_cmp(*best_theta).map_err(LabError::Invalid)?;
                                if theta_cmp != Ordering::Equal {
                                    theta_cmp == Ordering::Less
                                } else {
                                    let alpha1_cmp = alpha1
                                        .checked_cmp(*best_alpha1)
                                        .map_err(LabError::Invalid)?;
                                    if alpha1_cmp != Ordering::Equal {
                                        alpha1_cmp == Ordering::Less
                                    } else {
                                        alpha2
                                            .checked_cmp(*best_alpha2)
                                            .map_err(LabError::Invalid)?
                                            == Ordering::Less
                                    }
                                }
                            }
                        }
                    }
                };
                if better {
                    best = Some((theta, alpha1, alpha2, solution));
                }
            }
        }
    }
    let mut tamper_rejected = false;
    let (best_json, best_summary) = match &best {
        Some((theta, alpha1, alpha2, solution)) => {
            let mut tampered = solution.certificate.clone();
            tampered.dual[0] = tampered.dual[0]
                .checked_add(Rational::ONE)
                .map_err(LabError::Invalid)?;
            tamper_rejected = verify_dual_certificate(&tampered).is_err();
            let certificate_digest = sha256_hex(
                solution
                    .certificate
                    .to_json()
                    .to_compact_sorted_string()
                    .as_bytes(),
            );
            let json = Json::object(vec![
                ("theta", Json::String(theta.to_string())),
                ("alpha1", Json::String(alpha1.to_string())),
                ("alpha2", Json::String(alpha2.to_string())),
                (
                    "sieve_weight_upper_bound",
                    Json::String(solution.finite_relaxation_optimum.to_string()),
                ),
                (
                    "certificate_digest",
                    Json::String(certificate_digest.clone()),
                ),
                (
                    "optimality_scope",
                    Json::String(solution.optimality_scope.clone()),
                ),
                ("certificate", solution.certificate.to_json()),
                ("solution", solution.to_json()),
            ]);
            let summary = Json::object(vec![
                ("theta", Json::String(theta.to_string())),
                ("alpha1", Json::String(alpha1.to_string())),
                ("alpha2", Json::String(alpha2.to_string())),
                (
                    "sieve_weight_upper_bound",
                    Json::String(solution.finite_relaxation_optimum.to_string()),
                ),
                ("certificate_digest", Json::String(certificate_digest)),
            ]);
            (json, summary)
        }
        None => (Json::Null, Json::Null),
    };
    let passed = best.is_some()
        && evaluated_solutions > 0
        && verified_certificates == evaluated_solutions
        && tamper_rejected
        && invalid_triples > 0;
    let details = Json::object(vec![
        (
            "name",
            Json::String("benchmark_3_harman_parameter_optimization".to_string()),
        ),
        ("target", Json::String("harman_buchstab_lp".to_string())),
        ("passed", Json::Bool(passed)),
        (
            "grid",
            Json::object(vec![
                ("theta_values", Json::Int(theta_grid.len() as i64)),
                ("alpha1_values", Json::Int(alpha1_grid.len() as i64)),
                ("alpha2_values", Json::Int(alpha2_grid.len() as i64)),
            ]),
        ),
        ("parameter_triples", Json::Int(parameter_triples as i64)),
        (
            "evaluated_lp_solutions",
            Json::Int(evaluated_solutions as i64),
        ),
        (
            "invalid_parameter_triples",
            Json::Int(invalid_triples as i64),
        ),
        (
            "verified_certificates",
            Json::Int(verified_certificates as i64),
        ),
        ("tamper_rejected", Json::Bool(tamper_rejected)),
        ("best", best_summary),
        ("best_full", best_json),
    ]);
    let elapsed = elapsed_ms(started);
    Ok((details, passed, elapsed))
}

/// Benchmark 4: Lichtman double-representation complementarity (function
/// field passes, integer strong Goldbach reports exactly the three missing
/// theorems and fails closed) plus the 30-rule inequality-chain bottleneck
/// replacement gain.
fn benchmark_lichtman_and_inequality_chain() -> LabResult<(Json, bool, f64)> {
    let started = Instant::now();
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("lichtman_2612_01398v1.json");
    let raw = fs::read_to_string(&fixture_path)
        .map_err(|error| LabError::Io(format!("fixture {}: {error}", fixture_path.display())))?;
    let fixture = DualRepFixture::from_json(&raw)?;
    let function_field = evaluate_dual_representations(&fixture, Some("FunctionFieldLargeShift"))?;
    let integer_target = evaluate_dual_representations(&fixture, Some("IntegerStrongGoldbach"))?;
    let mut expected_missing: Vec<String> = INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS
        .iter()
        .map(|id| id.to_string())
        .collect();
    let mut reported_missing = integer_target.r2_missing_theorems.clone();
    let reported_in_fixture_order = reported_missing.clone();
    expected_missing.sort();
    reported_missing.sort();
    let function_field_passed = function_field.compatible
        && function_field.step1_strict_equivalence
        && function_field.step2_tool_mapping
        && function_field.step3_complementary_controls
        && function_field.step4_joint_error_improved
        && function_field.step5_parity_and_r2_audit;
    let integer_passed = !integer_target.compatible
        && integer_target.integer_transfer_blocked
        && integer_target.hallucinated_transfer_prevented
        && integer_target.r2_exact_match
        && reported_missing == expected_missing
        && integer_target.r2_missing_theorems.len() == 3
        && integer_target.r2_tier == "R2_open_or_unproved_conjecture";
    let lichtman_passed = function_field_passed && integer_passed;

    let target = AnalyticTarget::new("parity_barrier_30_rule_chain", rat(1, 1), rat(0, 1));
    let initial_rules = [
        AnalyticRule::CauchySchwarz,
        AnalyticRule::LargeSieve,
        AnalyticRule::BilinearDispersion,
        AnalyticRule::VaughanTypeI,
        AnalyticRule::VaughanTypeII,
        AnalyticRule::WeylDifferencing,
        AnalyticRule::MobiusExpansion,
        AnalyticRule::SmoothTail,
        AnalyticRule::MinorArcMean,
        AnalyticRule::DirichletCharacterTwist,
    ];
    let chain =
        search_best_inequality_chain(&target, &initial_rules, CHAIN_MAX_DEPTH, CHAIN_NODE_BUDGET)?;
    let chain_passed = chain.rule_library_size == AnalyticRule::LIBRARY_SIZE
        && chain.rule_library_size >= 25
        && chain.new_rule_count == AnalyticRule::NEW_RULES
        && chain.verified_improvement
        && !chain.fail_closed
        && chain.initial_final_exponent.theta == rat(17, 16)
        && chain.initial_final_exponent.log_power == rat(1, 2)
        && chain
            .bottleneck_step
            .as_ref()
            .is_some_and(|step| step.rule == "VaughanTypeI" && step.theta_loss == rat(1, 16))
        && chain.gain_theta.is_positive()
        && chain.gain_theta == rat(9, 16)
        && chain.best_replacement.as_ref().is_some_and(|trial| {
            trial.improved
                && trial.replacement_rule == "HarmanBuchstab"
                && trial.delta_theta == Some(rat(-9, 16))
                && trial.delta_log == Some(rat(3, 2))
                && trial.after_final_exponent.as_ref().is_some_and(|exponent| {
                    exponent.theta == rat(1, 2) && exponent.log_power == rat(2, 1)
                })
        })
        && chain.trials.len() == AnalyticRule::LIBRARY_SIZE - initial_rules.len()
        && chain
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("parity_obstruction"))
        && chain
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("placeholder_missing_lemma"))
        && chain
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("theta_above_max_input"))
        && chain
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("no_exponent_gain"));
    let passed = lichtman_passed && chain_passed;
    let details = Json::object(vec![
        (
            "name",
            Json::String("benchmark_4_lichtman_and_inequality_chain".to_string()),
        ),
        (
            "target",
            Json::String("lichtman_dual_representation_and_chain_gain".to_string()),
        ),
        ("passed", Json::Bool(passed)),
        (
            "lichtman",
            Json::object(vec![
                ("passed", Json::Bool(lichtman_passed)),
                ("fixture_id", Json::String(fixture.id.clone())),
                ("function_field_passed", Json::Bool(function_field_passed)),
                ("integer_passed", Json::Bool(integer_passed)),
                (
                    "integer_missing_theorems_expected",
                    Json::Array(
                        expected_missing
                            .iter()
                            .map(|id| Json::String(id.clone()))
                            .collect(),
                    ),
                ),
                (
                    "integer_missing_theorems_reported",
                    Json::Array(
                        reported_in_fixture_order
                            .iter()
                            .map(|id| Json::String(id.clone()))
                            .collect(),
                    ),
                ),
                (
                    "integer_transfer_blocked",
                    Json::Bool(integer_target.integer_transfer_blocked),
                ),
                (
                    "integer_fails_closed",
                    Json::Bool(!integer_target.compatible),
                ),
                ("function_field", function_field.to_json()),
                ("integer_strong_goldbach", integer_target.to_json()),
            ]),
        ),
        (
            "inequality_chain",
            Json::object(vec![
                ("passed", Json::Bool(chain_passed)),
                (
                    "rule_library_size",
                    Json::Int(chain.rule_library_size as i64),
                ),
                ("new_rule_count", Json::Int(chain.new_rule_count as i64)),
                (
                    "initial_rules",
                    Json::Array(
                        initial_rules
                            .iter()
                            .map(|rule| Json::String(rule.label()))
                            .collect(),
                    ),
                ),
                ("report", chain.to_json()),
            ]),
        ),
    ]);
    let elapsed = elapsed_ms(started);
    Ok((details, passed, elapsed))
}

/// Complete output of one v1.1 benchmark run.
#[derive(Clone, Debug)]
pub struct V11BenchmarkArtifacts {
    pub seed: u64,
    pub raw_json: Json,
    pub canonical_json: Json,
    pub raw_text: String,
    pub canonical_text: String,
    pub raw_sha256: String,
    pub canonical_sha256: String,
    pub hashes_text: String,
    pub benchmarks_passed: usize,
    pub all_passed: bool,
}

impl V11BenchmarkArtifacts {
    pub fn summary_json(&self) -> Json {
        Json::object(vec![
            (
                "schema",
                Json::String("pm-parity-lab-v11-benchmarks".to_string()),
            ),
            ("engine_version", Json::String(ENGINE_VERSION.to_string())),
            ("seed", Json::String(self.seed.to_string())),
            (
                "benchmarks_passed",
                Json::Int(self.benchmarks_passed as i64),
            ),
            ("benchmarks_total", Json::Int(BENCHMARK_COUNT as i64)),
            ("all_passed", Json::Bool(self.all_passed)),
            (
                "canonical_sha256",
                Json::String(self.canonical_sha256.clone()),
            ),
            ("raw_sha256", Json::String(self.raw_sha256.clone())),
            (
                "canonical_file",
                Json::String(CANONICAL_FILE_NAME.to_string()),
            ),
            ("raw_file", Json::String(RAW_FILE_NAME.to_string())),
            ("hashes_file", Json::String(HASHES_FILE_NAME.to_string())),
        ])
    }
}

/// Runs all four benchmarks, the throughput enumeration benchmark and builds
/// the deterministic canonical JSON (`canonical_text`) plus the raw JSON with
/// real timing fields.
pub fn run_v11_benchmarks(seed: u64) -> LabResult<V11BenchmarkArtifacts> {
    let total_started = Instant::now();
    let (benchmark_1, passed_1, millis_1) = benchmark_vaughan_identity(seed)?;
    let (benchmark_2, passed_2, millis_2) = benchmark_heath_brown_k3()?;
    let (benchmark_3, passed_3, millis_3) = benchmark_harman_parameter_optimization()?;
    let (benchmark_4, passed_4, millis_4) = benchmark_lichtman_and_inequality_chain()?;
    let throughput = benchmark_candidate_enumeration(
        seed,
        MIN_THROUGHPUT_CANDIDATES,
        MIN_THROUGHPUT_CANDIDATES,
    )?;
    let benchmarks_passed = [passed_1, passed_2, passed_3, passed_4]
        .iter()
        .filter(|passed| **passed)
        .count();
    let all_passed = benchmarks_passed == BENCHMARK_COUNT && throughput.meets_minimum;
    let total_millis = elapsed_ms(total_started);
    let benchmark_array = Json::Array(vec![benchmark_1, benchmark_2, benchmark_3, benchmark_4]);
    let summary = Json::object(vec![
        ("engine_version", Json::String(ENGINE_VERSION.to_string())),
        ("benchmarks_total", Json::Int(BENCHMARK_COUNT as i64)),
        ("benchmarks_passed", Json::Int(benchmarks_passed as i64)),
        (
            "all_four_benchmarks_passed",
            Json::Bool(benchmarks_passed == BENCHMARK_COUNT),
        ),
        ("all_passed", Json::Bool(all_passed)),
        (
            "rule_library_size",
            Json::Int(AnalyticRule::LIBRARY_SIZE as i64),
        ),
        ("new_rule_count", Json::Int(AnalyticRule::NEW_RULES as i64)),
        (
            "throughput_meets_minimum",
            Json::Bool(throughput.meets_minimum),
        ),
        (
            "minimum_throughput_candidates",
            json_u64(MIN_THROUGHPUT_CANDIDATES),
        ),
    ]);
    let throughput_canonical = Json::object(vec![
        ("seed", Json::String(seed.to_string())),
        (
            "candidates_enumerated",
            json_u64(throughput.candidates_enumerated),
        ),
        (
            "unique_fingerprints",
            Json::Int(throughput.unique_fingerprints as i64),
        ),
        ("minimum_required", json_u64(throughput.minimum_required)),
        ("meets_minimum", Json::Bool(throughput.meets_minimum)),
        (
            "enumeration_mode",
            Json::String(throughput.enumeration_mode.clone()),
        ),
    ]);
    let throughput_raw = Json::object(vec![
        ("seed", Json::String(seed.to_string())),
        (
            "candidates_enumerated",
            json_u64(throughput.candidates_enumerated),
        ),
        (
            "unique_fingerprints",
            Json::Int(throughput.unique_fingerprints as i64),
        ),
        ("minimum_required", json_u64(throughput.minimum_required)),
        ("meets_minimum", Json::Bool(throughput.meets_minimum)),
        (
            "enumeration_mode",
            Json::String(throughput.enumeration_mode.clone()),
        ),
        ("elapsed_ms", Json::Float(throughput.elapsed_ms)),
        (
            "candidates_per_sec",
            Json::Float(throughput.candidates_per_sec),
        ),
    ]);
    let canonical_json = Json::object(vec![
        (
            "schema",
            Json::String("pm-parity-lab-v11-benchmarks".to_string()),
        ),
        ("engine_version", Json::String(ENGINE_VERSION.to_string())),
        ("seed", Json::String(seed.to_string())),
        ("benchmarks", benchmark_array.clone()),
        ("summary", summary.clone()),
        ("throughput", throughput_canonical),
        (
            "canonicalization",
            Json::object(vec![
                (
                    "strips",
                    Json::Array(vec![
                        Json::String("timings".to_string()),
                        Json::String("throughput.elapsed_ms".to_string()),
                        Json::String("throughput.candidates_per_sec".to_string()),
                        Json::String("filesystem_paths".to_string()),
                    ]),
                ),
                (
                    "description",
                    Json::String(
                        "canonical JSON keeps the deterministic core only; timing and path fields live in the raw JSON"
                            .to_string(),
                    ),
                ),
            ]),
        ),
    ]);
    let canonical_text = canonical_json.to_pretty_sorted_string() + "\n";
    let canonical_sha256 = sha256_hex(canonical_text.as_bytes());
    let raw_json = Json::object(vec![
        (
            "schema",
            Json::String("pm-parity-lab-v11-benchmarks".to_string()),
        ),
        ("engine_version", Json::String(ENGINE_VERSION.to_string())),
        ("seed", Json::String(seed.to_string())),
        ("benchmarks", benchmark_array),
        ("summary", summary),
        ("throughput", throughput_raw),
        (
            "timings",
            Json::object(vec![
                ("benchmark_1_ms", Json::Float(millis_1)),
                ("benchmark_2_ms", Json::Float(millis_2)),
                ("benchmark_3_ms", Json::Float(millis_3)),
                ("benchmark_4_ms", Json::Float(millis_4)),
                ("total_elapsed_ms", Json::Float(total_millis)),
            ]),
        ),
        (
            "canonical_sha256",
            Json::String(canonical_sha256.clone()),
        ),
        (
            "canonicalization",
            Json::object(vec![
                (
                    "strips",
                    Json::Array(vec![
                        Json::String("timings".to_string()),
                        Json::String("throughput.elapsed_ms".to_string()),
                        Json::String("throughput.candidates_per_sec".to_string()),
                        Json::String("filesystem_paths".to_string()),
                    ]),
                ),
                (
                    "description",
                    Json::String(
                        "raw JSON includes real timing fields that are removed from the canonical JSON"
                            .to_string(),
                    ),
                ),
            ]),
        ),
    ]);
    let raw_text = raw_json.to_pretty_sorted_string() + "\n";
    let raw_sha256 = sha256_hex(raw_text.as_bytes());
    let hashes_text = format!(
        "algorithm=sha256\nengine_version={ENGINE_VERSION}\nseed={seed}\n\
         canonical_file={CANONICAL_FILE_NAME}\ncanonical_bytes={}\ncanonical_sha256={canonical_sha256}\n\
         raw_file={RAW_FILE_NAME}\nraw_bytes={}\nraw_sha256={raw_sha256}\n\
         benchmarks_passed={benchmarks_passed}\nbenchmarks_total={BENCHMARK_COUNT}\nall_passed={all_passed}\n\
         rule_library_size={}\nnew_rule_count={}\nthroughput_candidates={}\nthroughput_minimum={MIN_THROUGHPUT_CANDIDATES}\n",
        canonical_text.len(),
        raw_text.len(),
        AnalyticRule::LIBRARY_SIZE,
        AnalyticRule::NEW_RULES,
        throughput.candidates_enumerated,
    );
    Ok(V11BenchmarkArtifacts {
        seed,
        raw_json,
        canonical_json,
        raw_text,
        canonical_text,
        raw_sha256,
        canonical_sha256,
        hashes_text,
        benchmarks_passed,
        all_passed,
    })
}

/// Runs the benchmarks and writes the three result files into `out_dir`.
pub fn write_v11_benchmark_artifacts(
    out_dir: &Path,
    seed: u64,
) -> LabResult<V11BenchmarkArtifacts> {
    let artifacts = run_v11_benchmarks(seed)?;
    fs::create_dir_all(out_dir)
        .map_err(|error| LabError::Io(format!("create out-dir {}: {error}", out_dir.display())))?;
    fs::write(out_dir.join(RAW_FILE_NAME), &artifacts.raw_text).map_err(|error| {
        LabError::Io(format!(
            "write {}: {error}",
            out_dir.join(RAW_FILE_NAME).display()
        ))
    })?;
    fs::write(out_dir.join(CANONICAL_FILE_NAME), &artifacts.canonical_text).map_err(|error| {
        LabError::Io(format!(
            "write {}: {error}",
            out_dir.join(CANONICAL_FILE_NAME).display()
        ))
    })?;
    fs::write(out_dir.join(HASHES_FILE_NAME), &artifacts.hashes_text).map_err(|error| {
        LabError::Io(format!(
            "write {}: {error}",
            out_dir.join(HASHES_FILE_NAME).display()
        ))
    })?;
    Ok(artifacts)
}
