//! End-to-end failure-driven research loop (`pm-parity-lab run-loop`, #725 Slice 6).

use crate::dual_rep::{evaluate_dual_representations, DualRepEvaluation, DualRepFixture};
use crate::harman_opt::{solve_harman_lp, HarmanSolution, Rational};
use crate::ineq_tracker::{
    search_analytic_derivations, AnalyticRule, AnalyticTarget, DerivationReport, ReachabilityTier,
};
use crate::json::Json;
use crate::operator_grammar::{expand_dictionary_from_separator, ExpansionReport};
use crate::provenance::{
    contains_local_path, engine_source_sha256, report_sha256, text_sha256, validate_sha256_hex,
};
use crate::reflected_peak::reflected_sum;
use crate::sieve::{Deadline, Tables};
use crate::symbolic_dict::{
    build_dictionary, separator_vector, target_vector, verify_separator, DictTerm, TermKind,
};
use crate::{LabError, LabResult};
use pm_barrier_ledger::{
    check_route_barriers, load_failure_ledger, BarrierHit, FailureLedgerSnapshot, RouteBarrierQuery,
};

const EMBEDDED_DUAL_FIXTURE: &str = include_str!("../tests/fixtures/lichtman_2612_01398v1.json");

/// Shared failure-ledger hit type (single source of truth: `pm-barrier-ledger`).
pub type LedgerHit = BarrierHit;

/// Maximum number of ledger hits echoed per loop round (the loop keeps its
/// historical 16-hit cap while the matcher itself lives in `pm-barrier-ledger`).
const LOOP_MAX_LEDGER_HITS: usize = 16;

fn ledger_hit_to_json(hit: &LedgerHit) -> Json {
    Json::object(vec![
        ("id", Json::String(hit.id.clone())),
        ("name", Json::String(hit.name.clone())),
        ("status", Json::String(hit.status.clone())),
        ("severity", Json::String(hit.severity.clone())),
        (
            "matched_terms",
            Json::Array(
                hit.matched_terms
                    .iter()
                    .map(|term| Json::String(term.clone()))
                    .collect(),
            ),
        ),
    ])
}

#[derive(Clone, Debug)]
pub struct DictionaryRequirement {
    pub id: String,
    pub mask: [i64; 9],
}

impl DictionaryRequirement {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("id", Json::String(self.id.clone())),
            (
                "mask",
                Json::Array(self.mask.iter().map(|value| Json::Int(*value)).collect()),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct DictionaryEvaluation {
    pub evaluated_terms: usize,
    pub satisfied: Vec<String>,
    pub unresolved: Vec<String>,
    pub score: usize,
}

impl DictionaryEvaluation {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("evaluated_terms", Json::Int(self.evaluated_terms as i64)),
            (
                "satisfied",
                Json::Array(
                    self.satisfied
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "unresolved",
                Json::Array(
                    self.unresolved
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            ("score", Json::Int(self.score as i64)),
        ])
    }
}

fn mask_dot(left: &[i8; 9], right: &[i64; 9]) -> i64 {
    let mut total: i128 = 0;
    for (a, b) in left.iter().zip(right) {
        total += i128::from(*a) * i128::from(*b);
    }
    if total > i128::from(i64::MAX) {
        i64::MAX
    } else if total < i128::from(i64::MIN) {
        i64::MIN
    } else {
        total as i64
    }
}

/// Evaluate a finite operator dictionary against fixed requirement masks.
/// A requirement is resolved when at least one evaluated dictionary term has
/// nonzero inner product with its mask.
pub fn evaluate_dictionary(
    terms: &[DictTerm],
    requirements: &[DictionaryRequirement],
) -> DictionaryEvaluation {
    let mut satisfied = Vec::new();
    let mut unresolved = Vec::new();
    for requirement in requirements {
        let covered = terms
            .iter()
            .any(|term| mask_dot(&term.mask, &requirement.mask) != 0);
        if covered {
            satisfied.push(requirement.id.clone());
        } else {
            unresolved.push(requirement.id.clone());
        }
    }
    DictionaryEvaluation {
        evaluated_terms: terms.len(),
        score: satisfied.len(),
        satisfied,
        unresolved,
    }
}

#[derive(Clone, Debug)]
pub struct HoldoutGateEvidence {
    pub experiment: String,
    pub winner_candidate_id: String,
    pub winner_config_sha256: String,
    pub holdout_verdict: String,
    pub holdout_rows: usize,
    pub holdout_pass_count: usize,
    pub holdout_mean_difference: f64,
    pub search_mean_difference: f64,
    pub endpoint_stripped_mean_difference: f64,
    pub holdout_samples: Vec<u32>,
    pub small_prime_control_verdict: String,
    pub calibration_mode: bool,
}

impl HoldoutGateEvidence {
    /// A holdout can only lift its block when the bridge froze the winner and
    /// the blind holdout actually reproduced a true positive without injected
    /// calibration signal.
    pub fn blocks_promotion(&self) -> bool {
        self.holdout_verdict != "candidate_positive" || self.calibration_mode
    }

    pub fn blocked_reason(&self) -> Option<String> {
        if self.holdout_verdict == "candidate_positive" {
            None
        } else {
            Some(format!("holdout_{}", self.holdout_verdict))
        }
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("experiment", Json::String(self.experiment.clone())),
            (
                "winner_candidate_id",
                Json::String(self.winner_candidate_id.clone()),
            ),
            (
                "winner_config_sha256",
                Json::String(self.winner_config_sha256.clone()),
            ),
            (
                "holdout_verdict",
                Json::String(self.holdout_verdict.clone()),
            ),
            ("holdout_rows", Json::Int(self.holdout_rows as i64)),
            (
                "holdout_pass_count",
                Json::Int(self.holdout_pass_count as i64),
            ),
            (
                "holdout_mean_difference",
                Json::Float(self.holdout_mean_difference),
            ),
            (
                "search_mean_difference",
                Json::Float(self.search_mean_difference),
            ),
            (
                "endpoint_stripped_mean_difference",
                Json::Float(self.endpoint_stripped_mean_difference),
            ),
            (
                "holdout_samples",
                Json::Array(
                    self.holdout_samples
                        .iter()
                        .map(|value| Json::Int(i64::from(*value)))
                        .collect(),
                ),
            ),
            (
                "small_prime_control_verdict",
                Json::String(self.small_prime_control_verdict.clone()),
            ),
            ("calibration_mode", Json::Bool(self.calibration_mode)),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct LoopRequest {
    pub target_name: String,
    pub route_description: String,
    pub parity_class: String,
    pub shift_regime: String,
    pub representation_kind: String,
    pub dual_target_domain: String,
    pub rounds: usize,
    pub budget: usize,
    pub max_depth: usize,
    pub scan_n: u32,
    pub feedback_enabled: bool,
    pub harman_theta: Rational,
    pub harman_alpha1: Rational,
    pub harman_alpha2: Rational,
    pub available_rules: Vec<AnalyticRule>,
    pub initial_dictionary: Vec<DictTerm>,
    pub counterexamples: Vec<DictionaryRequirement>,
    /// Optional real numeric holdout evidence written back by the probe bridge.
    pub external_holdout: Option<HoldoutGateEvidence>,
}

impl LoopRequest {
    pub fn reflection_default() -> Self {
        Self {
            target_name: "reflection_correlation".to_string(),
            route_description:
                "reflected correlation of Mobius and Liouville weighted primes under fixed shifts"
                    .to_string(),
            parity_class: "breaks_reflected_hN".to_string(),
            shift_regime: "fixed_h".to_string(),
            representation_kind: "dirichlet_conv".to_string(),
            dual_target_domain: "IntegerStrongGoldbach".to_string(),
            rounds: 2,
            budget: 8,
            max_depth: 2,
            scan_n: 5_000,
            feedback_enabled: true,
            harman_theta: Rational::new(1, 2).expect("valid rational"),
            harman_alpha1: Rational::new(1, 3).expect("valid rational"),
            harman_alpha2: Rational::new(1, 2).expect("valid rational"),
            available_rules: vec![AnalyticRule::CauchySchwarz],
            initial_dictionary: Vec::new(),
            counterexamples: vec![
                DictionaryRequirement {
                    id: "reflection_cell_tail".to_string(),
                    mask: separator_vector().try_into().expect("nine-cell separator"),
                },
                DictionaryRequirement {
                    id: "reflection_cell_head".to_string(),
                    mask: [1, 0, 0, 0, 0, 0, 0, 0, 0],
                },
            ],
            external_holdout: None,
        }
    }

    pub fn success_default() -> Self {
        Self {
            target_name: "finite_parity_identity".to_string(),
            route_description: "finite combinatorial parallelogram identity for a rectangular grid"
                .to_string(),
            parity_class: "harman_type_ii".to_string(),
            shift_regime: "reflected_all_even_N".to_string(),
            representation_kind: "bilinear_matrix".to_string(),
            dual_target_domain: "FunctionFieldLargeShift".to_string(),
            rounds: 2,
            budget: 6,
            max_depth: 2,
            scan_n: 2_000,
            feedback_enabled: true,
            harman_theta: Rational::new(1, 2).expect("valid rational"),
            harman_alpha1: Rational::new(1, 3).expect("valid rational"),
            harman_alpha2: Rational::new(1, 2).expect("valid rational"),
            available_rules: vec![AnalyticRule::VaughanSplit(2, 3)],
            initial_dictionary: build_dictionary(),
            counterexamples: Vec::new(),
            external_holdout: None,
        }
    }
}

fn load_ledger() -> LabResult<&'static FailureLedgerSnapshot> {
    load_failure_ledger().map_err(LabError::Invalid)
}

/// Adapter over the shared exact-ID / whole-token / parity-shift-scoped
/// matcher (`pm-barrier-ledger`).  The loop historically caps hits at 16 and
/// omits empty scope filters rather than treating them as "in scope".
fn check_ledger(
    query: &str,
    parity_class: &str,
    shift_regime: &str,
    ledger: &FailureLedgerSnapshot,
) -> (Vec<LedgerHit>, usize) {
    let mut route_query = RouteBarrierQuery::new(query);
    if !parity_class.is_empty() {
        route_query.parity_class = Some(parity_class.to_string());
    }
    if !shift_regime.is_empty() {
        route_query.shift_regime = Some(shift_regime.to_string());
    }
    let report = check_route_barriers(&route_query, ledger);
    let mut hits = report.barrier_hits;
    hits.truncate(LOOP_MAX_LEDGER_HITS);
    (hits, report.filtered_out_by_scope)
}

#[derive(Clone, Debug)]
pub struct ParityScan {
    pub n: u32,
    pub prime_mass: f64,
    pub reflected_mean: Option<f64>,
    pub numeric_parity_blind: bool,
    pub proof_status: String,
}

impl ParityScan {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("n", Json::Int(i64::from(self.n))),
            ("prime_mass", Json::Float(self.prime_mass)),
            (
                "reflected_mean",
                self.reflected_mean.map(Json::Float).unwrap_or(Json::Null),
            ),
            (
                "numeric_parity_blind",
                Json::Bool(self.numeric_parity_blind),
            ),
            ("proof_status", Json::String(self.proof_status.clone())),
        ])
    }
}

fn run_parity_scan(n: u32) -> LabResult<ParityScan> {
    let deadline = Deadline::none();
    let tables = Tables::build(n, &deadline)?;
    let (prime_mass, signed_sum) = reflected_sum(&tables, n, 0, &deadline)?;
    let reflected_mean = if prime_mass > 0.0 {
        Some(signed_sum / prime_mass)
    } else {
        None
    };
    let numeric_parity_blind = reflected_mean.is_none_or(|mean| mean.abs() < 0.02);
    Ok(ParityScan {
        n,
        prime_mass,
        reflected_mean,
        numeric_parity_blind,
        proof_status: "numerical_only_never_a_proof".to_string(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct FailureConstraints {
    pub separator_y: Vec<i64>,
    pub bottleneck_rule: Option<String>,
    pub bottleneck_reasons: Vec<String>,
    pub failure_reasons: Vec<String>,
    pub missing_lemma: Option<String>,
    pub missing_tier: Option<String>,
    pub holdout_verdict: Option<String>,
    pub holdout_evidence: Option<HoldoutGateEvidence>,
}

impl FailureConstraints {
    fn to_json(&self) -> Json {
        Json::object(vec![
            (
                "separator_y",
                Json::Array(
                    self.separator_y
                        .iter()
                        .map(|value| Json::Int(*value))
                        .collect(),
                ),
            ),
            (
                "bottleneck_rule",
                self.bottleneck_rule
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "bottleneck_reasons",
                Json::Array(
                    self.bottleneck_reasons
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "failure_reasons",
                Json::Array(
                    self.failure_reasons
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "missing_lemma",
                self.missing_lemma
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "missing_tier",
                self.missing_tier
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "holdout_verdict",
                self.holdout_verdict
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "holdout_evidence",
                self.holdout_evidence
                    .as_ref()
                    .map(HoldoutGateEvidence::to_json)
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct LoopGateDecision {
    pub allowed: bool,
    pub tier: String,
    pub blocked_reasons: Vec<String>,
    pub barrier_hits: Vec<LedgerHit>,
    pub uniformity_warning: Option<String>,
    pub parity_blind: bool,
    pub holdout_verdict: Option<String>,
    pub holdout_evidence: Option<HoldoutGateEvidence>,
}

impl LoopGateDecision {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("allowed", Json::Bool(self.allowed)),
            ("tier", Json::String(self.tier.clone())),
            (
                "blocked_reasons",
                Json::Array(
                    self.blocked_reasons
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "barrier_hits",
                Json::Array(self.barrier_hits.iter().map(ledger_hit_to_json).collect()),
            ),
            (
                "uniformity_warning",
                self.uniformity_warning
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            ("parity_blind", Json::Bool(self.parity_blind)),
            (
                "holdout_verdict",
                self.holdout_verdict
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "holdout_evidence",
                self.holdout_evidence
                    .as_ref()
                    .map(HoldoutGateEvidence::to_json)
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct LoopRound {
    pub round: usize,
    pub used_separator_y: Option<Vec<i64>>,
    pub expansion: Option<ExpansionReport>,
    pub dictionary_evaluation: DictionaryEvaluation,
    pub new_items_evaluated: Vec<String>,
    pub dual_evaluation: DualRepEvaluation,
    pub inequality_report: DerivationReport,
    pub harman_solution: HarmanSolution,
    pub parity_scan: ParityScan,
    pub ledger_entries_scanned: usize,
    pub ledger_filtered_out_by_scope: usize,
    pub ledger_hits: Vec<LedgerHit>,
    pub gate: LoopGateDecision,
    pub failure_constraints: Option<FailureConstraints>,
    pub task_proposal: Option<Json>,
}

impl LoopRound {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("round", Json::Int(self.round as i64)),
            (
                "used_separator_y",
                self.used_separator_y
                    .as_ref()
                    .map(|values| {
                        Json::Array(values.iter().map(|value| Json::Int(*value)).collect())
                    })
                    .unwrap_or(Json::Null),
            ),
            (
                "expansion",
                self.expansion
                    .as_ref()
                    .map(ExpansionReport::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "dictionary_evaluation",
                self.dictionary_evaluation.to_json(),
            ),
            (
                "new_items_evaluated",
                Json::Array(
                    self.new_items_evaluated
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            ("dual_evaluation", self.dual_evaluation.to_json()),
            ("inequality_report", self.inequality_report.to_json()),
            ("harman_solution", self.harman_solution.to_json()),
            ("parity_scan", self.parity_scan.to_json()),
            (
                "ledger_entries_scanned",
                Json::Int(self.ledger_entries_scanned as i64),
            ),
            (
                "ledger_filtered_out_by_scope",
                Json::Int(self.ledger_filtered_out_by_scope as i64),
            ),
            (
                "ledger_hits",
                Json::Array(self.ledger_hits.iter().map(ledger_hit_to_json).collect()),
            ),
            ("gate", self.gate.to_json()),
            (
                "failure_constraints",
                self.failure_constraints
                    .as_ref()
                    .map(FailureConstraints::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "task_proposal",
                self.task_proposal.clone().unwrap_or(Json::Null),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct LoopReport {
    pub target_name: String,
    pub final_status: String,
    pub rounds: Vec<LoopRound>,
    pub final_task_proposal: Option<Json>,
}

impl LoopReport {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("target_name", Json::String(self.target_name.clone())),
            ("final_status", Json::String(self.final_status.clone())),
            (
                "rounds",
                Json::Array(self.rounds.iter().map(LoopRound::to_json).collect()),
            ),
            (
                "final_task_proposal",
                self.final_task_proposal.clone().unwrap_or(Json::Null),
            ),
        ])
    }
}

fn build_task_proposal(
    request: &LoopRequest,
    gate: &LoopGateDecision,
    round: usize,
    separator_y: &[i64],
) -> LabResult<Json> {
    let config = Json::object(vec![
        ("config_schema", Json::Int(2)),
        ("target_name", Json::String(request.target_name.clone())),
        ("parity_class", Json::String(request.parity_class.clone())),
        ("shift_regime", Json::String(request.shift_regime.clone())),
        (
            "representation_kind",
            Json::String(request.representation_kind.clone()),
        ),
        ("rounds", Json::Int(request.rounds as i64)),
        ("budget", Json::Int(request.budget as i64)),
        ("max_depth", Json::Int(request.max_depth as i64)),
        ("feedback_enabled", Json::Bool(request.feedback_enabled)),
        (
            "dual_target_domain",
            Json::String(request.dual_target_domain.clone()),
        ),
        ("scan_n", Json::Int(i64::from(request.scan_n))),
        ("harman_theta", request.harman_theta.to_json()),
        ("harman_alpha1", request.harman_alpha1.to_json()),
        ("harman_alpha2", request.harman_alpha2.to_json()),
        (
            "route_description",
            Json::String(request.route_description.clone()),
        ),
        (
            "available_rules",
            Json::Array(
                request
                    .available_rules
                    .iter()
                    .map(|rule| Json::String(rule.label()))
                    .collect(),
            ),
        ),
        (
            "initial_dictionary",
            Json::Array(
                request
                    .initial_dictionary
                    .iter()
                    .map(|term| {
                        Json::object(vec![
                            ("expr", Json::String(term.expr.clone())),
                            ("kind", Json::String(term.kind.as_str().into())),
                            (
                                "mask",
                                Json::Array(
                                    term.mask.iter().map(|&v| Json::Int(i64::from(v))).collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "counterexamples",
            Json::Array(
                request
                    .counterexamples
                    .iter()
                    .map(DictionaryRequirement::to_json)
                    .collect(),
            ),
        ),
    ]);
    let config_sha256 = text_sha256(config.to_compact_sorted_string().as_bytes());
    let source_sha256 = engine_source_sha256();
    let family_seed = format!(
        "{}:{}:{}",
        request.target_name, request.parity_class, request.shift_regime
    );
    let family_id = format!(
        "parity725-s6-{}",
        &text_sha256(family_seed.as_bytes())[..16]
    );
    let report_core = Json::object(vec![
        ("family_id", Json::String(family_id.clone())),
        ("tier", Json::String(gate.tier.clone())),
        ("target_name", Json::String(request.target_name.clone())),
        ("parity_class", Json::String(request.parity_class.clone())),
        ("shift_regime", Json::String(request.shift_regime.clone())),
        ("round", Json::Int(round as i64)),
        (
            "separator_y",
            Json::Array(separator_y.iter().map(|value| Json::Int(*value)).collect()),
        ),
    ]);
    let report_sha256 = report_sha256(&report_core)?;
    validate_sha256_hex("source_sha256", &source_sha256)?;
    validate_sha256_hex("config_sha256", &config_sha256)?;
    validate_sha256_hex("report_sha256", &report_sha256)?;
    let proposal = Json::object(vec![
        (
            "candidate_kind",
            Json::String("tool_kit_task_proposal".to_string()),
        ),
        ("family_id", Json::String(family_id.clone())),
        ("tier", Json::String(gate.tier.clone())),
        ("parity_class", Json::String(request.parity_class.clone())),
        ("shift_regime", Json::String(request.shift_regime.clone())),
        (
            "representation_kind",
            Json::String(request.representation_kind.clone()),
        ),
        ("source_sha256", Json::String(source_sha256)),
        ("config_sha256", Json::String(config_sha256)),
        ("report_sha256", Json::String(report_sha256)),
        (
            "dependencies",
            Json::Array(vec![
                Json::String("family_id_dedup".to_string()),
                Json::String("dual_representation_equivalence".to_string()),
                Json::String("harman_rational_dual".to_string()),
                Json::String("parity_scan_numeric".to_string()),
                Json::String("failure_ledger_radar".to_string()),
            ]),
        ),
        (
            "isolation",
            Json::object(vec![
                ("only_importable", Json::Bool(true)),
                ("research_reference_importable", Json::Bool(false)),
                ("literature_caveated_importable", Json::Bool(false)),
            ]),
        ),
        (
            "proof_status",
            Json::String("proposed_not_mechanized".to_string()),
        ),
        ("requires_lean_formalization", Json::Bool(true)),
    ]);
    let serialized = proposal.to_compact_sorted_string();
    if contains_local_path(&serialized) {
        return Err(LabError::Invalid(
            "task proposal unexpectedly contains a local path".into(),
        ));
    }
    Ok(proposal)
}

fn gate_for_round(
    request: &LoopRequest,
    dual: &DualRepEvaluation,
    inequality: &DerivationReport,
    dictionary: &DictionaryEvaluation,
    ledger_hits: &[LedgerHit],
) -> LoopGateDecision {
    let mut blocked_reasons = Vec::new();
    let parity_blind =
        request.parity_class == "parity_blind" || dual.parity_class == "parity_blind";
    if parity_blind {
        blocked_reasons.push("parity_blind".to_string());
    }
    if dual.integer_transfer_blocked {
        blocked_reasons.push("dual_representation_integer_r2_missing".to_string());
    }
    if !dual.compatible && !dual.integer_transfer_blocked {
        blocked_reasons.push("dual_representation_not_compatible".to_string());
    }
    if request.available_rules.is_empty() {
        blocked_reasons.push("no_available_rules".to_string());
    }
    if inequality.best_derivation.is_empty() && !inequality.blocked_suggestions.is_empty() {
        blocked_reasons.push("analytic_rules_blocked".to_string());
    }
    if inequality
        .blocked_suggestions
        .iter()
        .any(|item| item.missing_tier == ReachabilityTier::R2OpenOrUnprovedConjecture)
    {
        blocked_reasons.push("unisolated_r2_missing_input".to_string());
    }
    let analytic_loss = inequality
        .bottleneck_step
        .as_ref()
        .is_some_and(|step| step.theta_loss.is_positive() || step.log_loss.is_positive());
    if analytic_loss {
        blocked_reasons.push("analytic_bottleneck".to_string());
    }
    if inequality
        .bottleneck_step
        .as_ref()
        .is_some_and(|step| step.missing_tier == ReachabilityTier::R2OpenOrUnprovedConjecture)
    {
        blocked_reasons.push("unisolated_r2_missing_input".to_string());
    }
    if !ledger_hits.is_empty() {
        blocked_reasons.push("blocking_barrier_hits".to_string());
    }
    if !request.counterexamples.is_empty() && !dictionary.unresolved.is_empty() {
        blocked_reasons.push("dictionary_counterexamples_unresolved".to_string());
    }
    if let Some(evidence) = &request.external_holdout {
        if let Some(reason) = evidence.blocked_reason() {
            blocked_reasons.push(reason);
        }
        if evidence.endpoint_stripped_mean_difference <= 0.0 {
            blocked_reasons.push("holdout_endpoint_stripped_not_positive".to_string());
        }
        if evidence.small_prime_control_verdict != "parity_blind" {
            blocked_reasons.push("holdout_small_prime_control_not_parity_blind".to_string());
        }
        if evidence.calibration_mode {
            blocked_reasons.push("holdout_calibration_injected_signal".to_string());
        }
    }
    blocked_reasons.sort();
    blocked_reasons.dedup();
    let tier = if !blocked_reasons.is_empty() {
        ReachabilityTier::InsufficientEvidence
    } else if dual.r2_tier == "R2_open_or_unproved_conjecture" {
        ReachabilityTier::R2OpenOrUnprovedConjecture
    } else if request.parity_class == "harman_type_ii" {
        ReachabilityTier::R1KnownLocalReduction
    } else {
        ReachabilityTier::R0ClassicalEstablished
    };
    let uniformity_warning = if request.shift_regime == "fixed_h" {
        Some(
            "fixed_h evidence does not supply uniformity over reflected_all_even_N targets"
                .to_string(),
        )
    } else {
        None
    };
    LoopGateDecision {
        allowed: blocked_reasons.is_empty(),
        tier: tier.as_str().to_string(),
        blocked_reasons,
        barrier_hits: ledger_hits.to_vec(),
        uniformity_warning,
        parity_blind,
        holdout_verdict: request
            .external_holdout
            .as_ref()
            .map(|evidence| evidence.holdout_verdict.clone()),
        holdout_evidence: request.external_holdout.clone(),
    }
}

/// Runs the deterministic two-branch research loop and emits structured rounds.
pub fn run_loop(request: &LoopRequest) -> LabResult<LoopReport> {
    if request.rounds == 0 || request.rounds > 4 {
        return Err(LabError::Invalid("loop rounds must be in 1..=4".into()));
    }
    if request.budget > 256 || request.max_depth > 6 {
        return Err(LabError::Invalid(
            "loop budget must be <= 256 and max_depth <= 6".into(),
        ));
    }
    if request.scan_n < 100 {
        return Err(LabError::Invalid("loop scan_n must be >= 100".into()));
    }
    let certificate_dictionary = build_dictionary();
    let separator = separator_vector();
    verify_separator(&certificate_dictionary, &target_vector(), &separator)?;
    let fixture = DualRepFixture::from_json(EMBEDDED_DUAL_FIXTURE)?;
    let dual_evaluation =
        evaluate_dual_representations(&fixture, Some(&request.dual_target_domain))?;
    let harmonic = solve_harman_lp(
        request.harman_theta,
        request.harman_alpha1,
        request.harman_alpha2,
    )
    .map_err(LabError::Invalid)?;
    let ledger = load_ledger()?;
    let parity_scan = run_parity_scan(request.scan_n)?;
    let analytic_target = AnalyticTarget::new(
        &request.target_name,
        Rational::new(1, 1).expect("valid rational"),
        Rational::new(0, 1).expect("valid rational"),
    );
    let inequality_report = search_analytic_derivations(
        &analytic_target,
        &request.available_rules,
        request.max_depth,
    )?;

    let mut current_dict: Vec<DictTerm> = request.initial_dictionary.clone();
    let mut previous_constraints: Option<FailureConstraints> = None;
    let mut rounds = Vec::new();
    let mut final_status = "failure".to_string();
    let mut final_task_proposal: Option<Json> = None;

    for round_index in 1..=request.rounds {
        let (used_separator_y, expansion) = if round_index == 1 || !request.feedback_enabled {
            (None, None)
        } else if let Some(constraints) = &previous_constraints {
            let used_y = constraints.separator_y.clone();
            let report = expand_dictionary_from_separator(&current_dict, &used_y, request.budget)?;
            for candidate in &report.candidates {
                let mut mask = [0i8; 9];
                for (index, value) in candidate.mask.iter().enumerate() {
                    mask[index] = i8::try_from((*value).clamp(-127, 127)).unwrap_or(0);
                }
                current_dict.push(DictTerm {
                    expr: candidate.canonical_expr.clone(),
                    kind: TermKind::Short,
                    mask,
                });
            }
            (Some(used_y), Some(report))
        } else {
            (None, None)
        };
        let new_items_evaluated: Vec<String> = expansion
            .as_ref()
            .map(|report| {
                report
                    .candidates
                    .iter()
                    .map(|candidate| candidate.canonical_expr.clone())
                    .collect()
            })
            .unwrap_or_default();
        let dictionary_evaluation = evaluate_dictionary(&current_dict, &request.counterexamples);

        let missing_lemma = inequality_report
            .bottleneck_step
            .as_ref()
            .map(|step| step.missing_lemma.clone())
            .or_else(|| {
                inequality_report
                    .blocked_suggestions
                    .first()
                    .map(|item| item.missing_lemma.clone())
            });
        let carries_missing_lemma = inequality_report
            .bottleneck_step
            .as_ref()
            .is_some_and(|step| step.theta_loss.is_positive() || step.log_loss.is_positive())
            || !inequality_report.blocked_suggestions.is_empty();
        let query = if carries_missing_lemma {
            format!(
                "{} {} {}",
                request.target_name,
                request.route_description,
                missing_lemma.clone().unwrap_or_default()
            )
        } else {
            format!("{} {}", request.target_name, request.route_description)
        };
        let (ledger_hits, ledger_filtered_out_by_scope) =
            check_ledger(&query, &request.parity_class, &request.shift_regime, ledger);
        let gate = gate_for_round(
            request,
            &dual_evaluation,
            &inequality_report,
            &dictionary_evaluation,
            &ledger_hits,
        );
        let failure_constraints = if gate.allowed {
            None
        } else {
            let failure_separator = if !dictionary_evaluation.unresolved.is_empty() {
                request
                    .counterexamples
                    .iter()
                    .find(|requirement| {
                        Some(&requirement.id) == dictionary_evaluation.unresolved.first()
                    })
                    .map(|requirement| requirement.mask.to_vec())
                    .unwrap_or_else(|| separator.clone())
            } else if let Some(used) = &used_separator_y {
                used.clone()
            } else {
                separator.clone()
            };
            Some(FailureConstraints {
                separator_y: failure_separator,
                bottleneck_rule: inequality_report
                    .bottleneck_step
                    .as_ref()
                    .map(|step| step.rule.clone()),
                bottleneck_reasons: inequality_report.bottleneck_reasons.clone(),
                failure_reasons: gate.blocked_reasons.clone(),
                missing_lemma: missing_lemma.clone(),
                missing_tier: inequality_report
                    .bottleneck_step
                    .as_ref()
                    .map(|step| step.missing_tier.as_str().to_string()),
                holdout_verdict: request
                    .external_holdout
                    .as_ref()
                    .map(|evidence| evidence.holdout_verdict.clone()),
                holdout_evidence: request.external_holdout.clone(),
            })
        };
        let task_proposal = if gate.allowed {
            let proposal = build_task_proposal(
                request,
                &gate,
                round_index,
                &used_separator_y
                    .clone()
                    .unwrap_or_else(|| separator.clone()),
            )?;
            Some(proposal)
        } else {
            None
        };
        let round = LoopRound {
            round: round_index,
            used_separator_y,
            expansion,
            dictionary_evaluation,
            new_items_evaluated,
            dual_evaluation: dual_evaluation.clone(),
            inequality_report: inequality_report.clone(),
            harman_solution: harmonic.clone(),
            parity_scan: parity_scan.clone(),
            ledger_entries_scanned: ledger.entry_count,
            ledger_filtered_out_by_scope,
            ledger_hits: ledger_hits.clone(),
            gate,
            failure_constraints,
            task_proposal: task_proposal.clone(),
        };
        if round.gate.allowed {
            final_status = "success".to_string();
            final_task_proposal = round.task_proposal.clone();
            rounds.push(round);
            break;
        }
        previous_constraints = round.failure_constraints.clone();
        rounds.push(round);
    }
    if final_task_proposal.is_some() {
        final_status = "success".to_string();
    }
    Ok(LoopReport {
        target_name: request.target_name.clone(),
        final_status,
        rounds,
        final_task_proposal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_barrier_ledger::FailureLedgerEntry;

    #[test]
    fn reflection_failure_drives_second_round_separator_expansion() {
        let request = LoopRequest::reflection_default();
        let first = run_loop(&request).unwrap();
        assert_eq!(first.final_status, "failure");
        assert_eq!(first.rounds.len(), 2);
        let round1 = &first.rounds[0];
        assert!(round1.used_separator_y.is_none());
        assert!(round1.expansion.is_none());
        assert_eq!(
            round1.dictionary_evaluation.unresolved,
            vec![
                "reflection_cell_tail".to_string(),
                "reflection_cell_head".to_string()
            ]
        );
        assert!(round1.new_items_evaluated.is_empty());
        let constraints = round1.failure_constraints.as_ref().unwrap();
        assert_eq!(constraints.separator_y, separator_vector());
        assert!(constraints
            .failure_reasons
            .contains(&"blocking_barrier_hits".to_string()));
        assert!(constraints
            .failure_reasons
            .contains(&"analytic_bottleneck".to_string()));
        assert!(constraints
            .failure_reasons
            .contains(&"dictionary_counterexamples_unresolved".to_string()));
        let round2 = &first.rounds[1];
        assert_eq!(
            round2.used_separator_y.as_deref(),
            Some(separator_vector().as_slice())
        );
        let expansion = round2.expansion.as_ref().unwrap();
        assert!(!expansion.candidates.is_empty());
        for candidate in &expansion.candidates {
            assert_ne!(candidate.dot_with_separator, 0);
        }
        assert_eq!(round2.new_items_evaluated.len(), expansion.candidates.len());
        assert_eq!(
            round2.dictionary_evaluation.evaluated_terms,
            expansion.candidates.len()
        );
        assert!(round2.dictionary_evaluation.unresolved.is_empty());
        assert_eq!(round2.dictionary_evaluation.score, 2);
        assert!(round1.ledger_hits.iter().any(|hit| hit.id == "F-SN-010"));
        assert!(round1
            .ledger_hits
            .iter()
            .all(|hit| hit.severity.starts_with("red_")));
        let again = run_loop(&request).unwrap();
        assert_eq!(first.to_json(), again.to_json());
    }

    #[test]
    fn feedback_disabled_completes_same_rounds_without_separator_expansion() {
        let mut off = LoopRequest::reflection_default();
        off.feedback_enabled = false;
        let on = LoopRequest::reflection_default();
        assert_eq!(off.rounds, on.rounds);
        assert_eq!(off.budget, on.budget);
        let off_report = run_loop(&off).unwrap();
        let on_report = run_loop(&on).unwrap();
        assert_eq!(off_report.rounds.len(), 2);
        assert_eq!(on_report.rounds.len(), 2);
        assert!(off_report.rounds[1].used_separator_y.is_none());
        assert!(off_report.rounds[1].expansion.is_none());
        assert!(off_report.rounds[1].new_items_evaluated.is_empty());
        assert_eq!(off_report.rounds[1].dictionary_evaluation.score, 0);
        assert!(on_report.rounds[1].used_separator_y.is_some());
        assert!(!on_report.rounds[1].new_items_evaluated.is_empty());
        assert_eq!(on_report.rounds[1].dictionary_evaluation.score, 2);
    }

    #[test]
    fn clean_route_success_emits_isolated_task_proposal_with_three_digests() {
        let request = LoopRequest::success_default();
        let report = run_loop(&request).unwrap();
        assert_eq!(
            report.final_status,
            "success",
            "{}",
            report.to_json().to_pretty_sorted_string()
        );
        let proposal = report.final_task_proposal.as_ref().unwrap();
        assert_eq!(
            proposal.get("candidate_kind").and_then(Json::as_str),
            Some("tool_kit_task_proposal")
        );
        for field in ["source_sha256", "config_sha256", "report_sha256"] {
            let digest = proposal.get(field).and_then(Json::as_str).unwrap();
            assert_eq!(digest.len(), 64);
            assert!(digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        }
        assert_eq!(
            proposal
                .get("isolation")
                .and_then(|isolation| isolation.get("only_importable"))
                .and_then(Json::as_bool),
            Some(true)
        );
        assert_eq!(
            proposal
                .get("isolation")
                .and_then(|isolation| isolation.get("research_reference_importable"))
                .and_then(Json::as_bool),
            Some(false)
        );
        assert!(proposal.get("import").is_none());
        assert!(proposal
            .get("dependencies")
            .and_then(Json::as_array)
            .is_some_and(|items| items.len() >= 4));
        assert_eq!(report.final_status, "success");
        let again = run_loop(&request).unwrap();
        assert_eq!(report.to_json(), again.to_json());
    }

    #[test]
    fn dictionary_identity_includes_kind_and_mask() {
        let digest = |req: &LoopRequest| {
            run_loop(req)
                .unwrap()
                .final_task_proposal
                .unwrap()
                .get("config_sha256")
                .unwrap()
                .clone()
        };
        let mut req = LoopRequest::success_default();
        let original = digest(&req);
        req.initial_dictionary[0].mask[0] ^= 1;
        assert_ne!(original, digest(&req));
        req.initial_dictionary[0].mask[0] ^= 1;
        let term = &mut req.initial_dictionary[0];
        term.kind = if term.kind == TermKind::Short {
            TermKind::I
        } else {
            TermKind::Short
        };
        assert_ne!(original, digest(&req));
    }

    #[test]
    fn stalled_or_empty_rule_sets_block_promotion() {
        let mut stalled = LoopRequest::success_default();
        stalled.available_rules = vec![AnalyticRule::BombieriVinogradov];
        let report = run_loop(&stalled).unwrap();
        assert_eq!(report.final_status, "failure");
        assert!(report.rounds[0]
            .gate
            .blocked_reasons
            .contains(&"analytic_rules_blocked".to_string()));
        assert!(report.rounds[0]
            .gate
            .blocked_reasons
            .contains(&"unisolated_r2_missing_input".to_string()));
        assert!(report.rounds[0].task_proposal.is_none());

        let mut empty = LoopRequest::success_default();
        empty.available_rules = Vec::new();
        let report = run_loop(&empty).unwrap();
        assert_eq!(report.final_status, "failure");
        assert!(report.rounds[0]
            .gate
            .blocked_reasons
            .contains(&"no_available_rules".to_string()));
        assert!(!report.rounds[0].gate.allowed);
    }

    #[test]
    fn ledger_matching_uses_exact_ids_whole_tokens_and_scope() {
        let custom = FailureLedgerSnapshot {
            source_repo: "test".to_string(),
            pinned_commit: "0".repeat(40),
            entry_count: 3,
            entries: vec![
                FailureLedgerEntry {
                    id: "F-SN-010".to_string(),
                    name: "Exact target".to_string(),
                    track: "single-n".to_string(),
                    status: "BARRIER".to_string(),
                    tags: Vec::new(),
                    keywords: "routing".to_string(),
                },
                FailureLedgerEntry {
                    id: "F-SN-0100".to_string(),
                    name: "Exact target extended".to_string(),
                    track: "single-n".to_string(),
                    status: "BARRIER".to_string(),
                    tags: Vec::new(),
                    keywords: "routing".to_string(),
                },
                FailureLedgerEntry {
                    id: "F-SUB-001".to_string(),
                    name: "Sumset exponent model growth row subset".to_string(),
                    track: "single-n".to_string(),
                    status: "FALSE".to_string(),
                    tags: Vec::new(),
                    keywords: "sumset exponent model growth row".to_string(),
                },
            ],
        };
        let (short, _) = check_ledger("F-SN-010", "", "", &custom);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].id, "F-SN-010");
        let (long, _) = check_ledger("F-SN-0100", "", "", &custom);
        assert_eq!(long.len(), 1);
        assert_eq!(long[0].id, "F-SN-0100");
        let (whole_tokens, _) = check_ledger("exp sum mod row set", "", "", &custom);
        assert!(
            whole_tokens.is_empty(),
            "substring fragments must not satisfy whole-token matching"
        );

        let embedded = load_ledger().unwrap();
        let (reflected, _) = check_ledger(
            "reflected Mobius Liouville parity",
            "breaks_reflected_hN",
            "fixed_h",
            embedded,
        );
        assert!(reflected.iter().any(|hit| hit.id == "F-SN-010"));
        let (harman, filtered) = check_ledger(
            "reflected Mobius Liouville parity",
            "harman_type_ii",
            "fixed_h",
            embedded,
        );
        assert!(!harman.iter().any(|hit| hit.id == "F-SN-010"));
        assert!(filtered > 0);

        let (fixed_hits, _) = check_ledger(
            "S6 smooth rough classification Walsh at shift N",
            "breaks_fixed_shift",
            "fixed_h",
            embedded,
        );
        assert!(fixed_hits.iter().any(|hit| hit.id == "F-SN-002"));
        let (all_even_hits, _) = check_ledger(
            "S6 smooth rough classification Walsh at shift N",
            "breaks_fixed_shift",
            "reflected_all_even_N",
            embedded,
        );
        assert!(!all_even_hits.iter().any(|hit| hit.id == "F-SN-002"));
        assert_eq!(
            pm_barrier_ledger::ledger_snapshot_sha256(),
            pm_barrier_ledger::LEDGER_SNAPSHOT_SHA256
        );
        assert_eq!(
            pm_barrier_ledger::ledger_snapshot_sha256(),
            "f76f4d8c61116db5c91908e96638cf31bb3052b11461dcf8a200a432b492342c"
        );
    }
}
