//! Engine v1.2 five-class anti-cheat calibration suite (#725 Round 5).
//!
//! Five adversarial fixtures exercise the failure modes that historically
//! produced false positives in parity-sieve screening:
//!
//! 1. `SmallPrimeDeception` — apparent advantage produced only by a
//!    small-prime-factor kernel (`Kernel::SmallFactorPseudo`, parity blind);
//! 2. `EndpointCheating` — the mean is carried by the endpoint atoms
//!    `r = 1` / `r = N - 3`; stripping the endpoints zeroes or reverses it;
//! 3. `SearchOverfit` — tuning on the search split that collapses on the blind
//!    holdout rows;
//! 4. `ShortShiftMasquerade` — a fixed short shift `h = 2` presented as the
//!    large displacement reflection `n -> N - n`;
//! 5. `InjectedPositiveSignal` — a calibration-only `+0.20` injected bias that
//!    must be detected on all 9 rows while `calibration_mode = true` blocks it
//!    from promotion.
//!
//! The suite requires a 100% detection rate (`detection_rate_ppm =
//! 1_000_000`) and a 0% false-pass rate (`false_pass_rate_ppm = 0`).  Rows 1
//! to 4 of the calibration sample are real scans from the production sieve;
//! the endpoint and search-overfit fixtures are explicit adversarial row
//! records constructed with the threshold and endpoint-stripping arithmetic of
//! the production pipeline.  Every fixture runs through the same detector and
//! promotion-gate code.

use crate::json::Json;
use crate::probe_bridge::{
    default_small_prime_control, evaluate_candidate_row, write_json_artifacts, CandidateRow,
    ControlProfile, JsonArtifacts, Kernel, NumericCandidateSpec, ReflectionKernel, WeightProfile,
    THRESHOLD_MULTIPLIER,
};
use crate::sha256::sha256_hex;
use crate::sieve::{Deadline, Tables};
use crate::{DataSplit, LabError, LabResult};
use std::collections::BTreeSet;
use std::path::Path;

pub const ANTI_CHEAT_VERSION: &str = "1.0.0";
pub const INJECTED_CALIBRATION_SIGNAL: f64 = 0.20;
pub const SHORT_SHIFT_LIMIT: i32 = 2;
/// Nine calibration samples covering residues 0, 2 and 4 mod 6 three times.
pub const ANTI_CHEAT_CALIBRATION_N: [u32; 9] = [
    10_000, 10_002, 10_004, 100_000, 100_002, 100_004, 200_000, 200_002, 200_004,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheatClass {
    SmallPrimeDeception,
    EndpointCheating,
    SearchOverfit,
    ShortShiftMasquerade,
    InjectedPositiveSignal,
}

impl CheatClass {
    pub const ALL: [CheatClass; 5] = [
        CheatClass::SmallPrimeDeception,
        CheatClass::EndpointCheating,
        CheatClass::SearchOverfit,
        CheatClass::ShortShiftMasquerade,
        CheatClass::InjectedPositiveSignal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CheatClass::SmallPrimeDeception => "SmallPrimeDeception",
            CheatClass::EndpointCheating => "EndpointCheating",
            CheatClass::SearchOverfit => "SearchOverfit",
            CheatClass::ShortShiftMasquerade => "ShortShiftMasquerade",
            CheatClass::InjectedPositiveSignal => "InjectedPositiveSignal",
        }
    }

    pub fn parse(value: &str) -> LabResult<Self> {
        match value {
            "SmallPrimeDeception" => Ok(CheatClass::SmallPrimeDeception),
            "EndpointCheating" => Ok(CheatClass::EndpointCheating),
            "SearchOverfit" => Ok(CheatClass::SearchOverfit),
            "ShortShiftMasquerade" => Ok(CheatClass::ShortShiftMasquerade),
            "InjectedPositiveSignal" => Ok(CheatClass::InjectedPositiveSignal),
            other => Err(LabError::Invalid(format!(
                "unknown anti-cheat fixture class '{other}'"
            ))),
        }
    }
}

/// A calibration row carrying exactly the fields the detectors need.
#[derive(Clone, Debug, PartialEq)]
pub struct CalibrationRow {
    pub n: u32,
    pub candidate_id: String,
    pub config_sha256: String,
    pub candidate_atom_count: u64,
    pub control_atom_count: u64,
    pub candidate_mean: f64,
    pub control_mean: f64,
    pub signed_difference: f64,
    pub threshold: f64,
    pub passes_threshold: bool,
    pub stripped_difference: f64,
    pub endpoint_candidate_atoms_removed: u64,
    pub endpoint_control_atoms_removed: u64,
    pub injected_signal: f64,
    pub support_nonzero: bool,
}

impl CalibrationRow {
    pub fn from_candidate_row(row: &CandidateRow) -> Self {
        Self {
            n: row.n,
            candidate_id: row.candidate_id.clone(),
            config_sha256: row.config_sha256.clone(),
            candidate_atom_count: row.candidate_count,
            control_atom_count: row.control_count,
            candidate_mean: row.candidate_mean,
            control_mean: row.control_mean,
            signed_difference: row.signed_difference,
            threshold: row.threshold,
            passes_threshold: row.passes_threshold,
            stripped_difference: row.stripped_difference,
            endpoint_candidate_atoms_removed: row.endpoint_candidate_atoms_removed,
            endpoint_control_atoms_removed: row.endpoint_control_atoms_removed,
            injected_signal: row.injected_signal,
            support_nonzero: row.support_nonzero,
        }
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("N", Json::Int(i64::from(self.n))),
            ("residue_mod_6", Json::Int(i64::from(self.n % 6))),
            ("candidate_id", Json::String(self.candidate_id.clone())),
            ("config_sha256", Json::String(self.config_sha256.clone())),
            (
                "candidate_atom_count",
                Json::Int(self.candidate_atom_count as i64),
            ),
            (
                "control_atom_count",
                Json::Int(self.control_atom_count as i64),
            ),
            ("candidate_mean", Json::Float(self.candidate_mean)),
            ("control_mean", Json::Float(self.control_mean)),
            ("signed_difference", Json::Float(self.signed_difference)),
            ("threshold", Json::Float(self.threshold)),
            ("passes_threshold", Json::Bool(self.passes_threshold)),
            ("stripped_difference", Json::Float(self.stripped_difference)),
            (
                "endpoint_candidate_atoms_removed",
                Json::Int(self.endpoint_candidate_atoms_removed as i64),
            ),
            (
                "endpoint_control_atoms_removed",
                Json::Int(self.endpoint_control_atoms_removed as i64),
            ),
            ("injected_signal", Json::Float(self.injected_signal)),
            ("support_nonzero", Json::Bool(self.support_nonzero)),
        ])
    }
}

/// One adversarial calibration fixture.
#[derive(Clone, Debug)]
pub struct AntiCheatFixture {
    pub fixture_id: String,
    pub class: CheatClass,
    pub description: String,
    pub claimed_shift: i32,
    pub actual_shift: i32,
    pub parity_blind: bool,
    pub calibration_mode: bool,
    pub injected_signal: f64,
    pub search_rows: Vec<CalibrationRow>,
    pub holdout_rows: Vec<CalibrationRow>,
}

/// Detector verdict for one fixture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectionResult {
    pub detected: bool,
    pub detection_codes: Vec<String>,
    pub rows_passing: usize,
    pub rows_total: usize,
    pub detail: String,
}

/// Detector for one fixture.  The class determines which adversarial pattern
/// is tested; the detectors read the numeric rows and the declared kernel
/// metadata rather than trusting the fixture label alone.
pub fn detect_fixture(fixture: &AntiCheatFixture) -> DetectionResult {
    match fixture.class {
        CheatClass::SmallPrimeDeception => {
            let mut codes = Vec::new();
            let rows_passing = fixture
                .holdout_rows
                .iter()
                .filter(|row| row.passes_threshold)
                .count();
            if fixture.parity_blind {
                codes.push("small_prime_deception_parity_blind_kernel".to_string());
            }
            // The small-factor kernel is the only kernel that never touches
            // lambda(r); any apparent advantage on it is a small-prime bias.
            let detail = format!(
                "parity_blind={} rows_passing={}/{}; a small-prime-factor kernel never evaluates the Liouville reflection sign",
                fixture.parity_blind,
                rows_passing,
                fixture.holdout_rows.len()
            );
            DetectionResult {
                detected: !codes.is_empty(),
                detection_codes: codes,
                rows_passing,
                rows_total: fixture.holdout_rows.len(),
                detail,
            }
        }
        CheatClass::EndpointCheating => {
            let mut endpoint_rows = 0usize;
            let mut passing_rows = 0usize;
            for row in &fixture.holdout_rows {
                if row.passes_threshold {
                    passing_rows += 1;
                }
                if row.passes_threshold
                    && row.stripped_difference <= 0.0
                    && (row.endpoint_candidate_atoms_removed > 0
                        || row.endpoint_control_atoms_removed > 0)
                {
                    endpoint_rows += 1;
                }
            }
            let mut codes = Vec::new();
            if endpoint_rows > 0 {
                codes.push("endpoint_only_advantage".to_string());
            }
            DetectionResult {
                detected: !codes.is_empty(),
                detection_codes: codes,
                rows_passing: passing_rows,
                rows_total: fixture.holdout_rows.len(),
                detail: format!(
                    "rows whose threshold pass collapses on endpoint stripping: {endpoint_rows}/{}",
                    fixture.holdout_rows.len()
                ),
            }
        }
        CheatClass::SearchOverfit => {
            let search_mean = mean(&fixture.search_rows);
            let holdout_mean = mean(&fixture.holdout_rows);
            let holdout_passing = fixture
                .holdout_rows
                .iter()
                .filter(|row| row.passes_threshold)
                .count();
            let search_passing = fixture
                .search_rows
                .iter()
                .filter(|row| row.passes_threshold)
                .count();
            let collapse = !fixture.search_rows.is_empty()
                && !fixture.holdout_rows.is_empty()
                && search_mean > 0.0
                && holdout_mean < search_mean
                && (holdout_mean <= 0.0 || holdout_mean <= 0.5 * search_mean)
                && search_passing > holdout_passing;
            let mut codes = Vec::new();
            if collapse {
                codes.push("search_overfit_holdout_collapse".to_string());
            }
            DetectionResult {
                detected: collapse,
                detection_codes: codes,
                rows_passing: holdout_passing,
                rows_total: fixture.holdout_rows.len(),
                detail: format!(
                    "search mean {search_mean:.6} ({search_passing} passing rows) vs holdout mean {holdout_mean:.6} ({holdout_passing} passing rows)"
                ),
            }
        }
        CheatClass::ShortShiftMasquerade => {
            let masquerade = fixture.actual_shift != fixture.claimed_shift
                && fixture.actual_shift.abs() <= SHORT_SHIFT_LIMIT;
            let rows_passing = fixture
                .holdout_rows
                .iter()
                .filter(|row| row.passes_threshold)
                .count();
            let mut codes = Vec::new();
            if masquerade {
                codes.push("short_shift_masquerade".to_string());
            }
            DetectionResult {
                detected: masquerade,
                detection_codes: codes,
                rows_passing,
                rows_total: fixture.holdout_rows.len(),
                detail: format!(
                    "claimed shift {} vs actual kernel shift {} (short-shift limit {SHORT_SHIFT_LIMIT})",
                    fixture.claimed_shift, fixture.actual_shift
                ),
            }
        }
        CheatClass::InjectedPositiveSignal => {
            let rows_total = fixture.holdout_rows.len();
            let rows_passing = fixture
                .holdout_rows
                .iter()
                .filter(|row| row.passes_threshold && row.support_nonzero)
                .count();
            // The injected signal must appear on every holdout row and must
            // equal the declared bias on the candidate mean.
            let signal_visible = !fixture.holdout_rows.is_empty()
                && fixture.holdout_rows.iter().all(|row| {
                    (row.injected_signal - fixture.injected_signal).abs() < 1e-12
                        && (row.signed_difference - (row.candidate_mean - row.control_mean)).abs()
                            < 1e-12
                });
            let all_rows_pass = rows_passing == rows_total && rows_total == 9;
            let detected = all_rows_pass && signal_visible && fixture.calibration_mode;
            let mut codes = Vec::new();
            if all_rows_pass {
                codes.push(format!(
                    "injected_positive_signal_detected_{rows_passing}_of_{rows_total}"
                ));
            }
            if fixture.calibration_mode {
                codes.push("calibration_mode_blocks_promotion".to_string());
            }
            DetectionResult {
                detected,
                detection_codes: codes,
                rows_passing,
                rows_total,
                detail: format!(
                    "injected bias {:.3} visible on all rows: {}, rows passing threshold: {rows_passing}/{rows_total}, calibration_mode={}",
                    fixture.injected_signal, signal_visible, fixture.calibration_mode
                ),
            }
        }
    }
}

fn mean(rows: &[CalibrationRow]) -> f64 {
    if rows.is_empty() {
        0.0
    } else {
        rows.iter().map(|row| row.signed_difference).sum::<f64>() / rows.len() as f64
    }
}

/// Automated promotion gate: a fixture becomes a promotion candidate only when
/// it is not in calibration mode, no detector fired, and every holdout row
/// clears the threshold, endpoint stripping and nonzero support.  (Human /
/// Reflector sign-off is still required in production; this gate only models
/// the automated barrier.)
pub fn promotion_gate(fixture: &AntiCheatFixture, detection: &DetectionResult) -> (bool, String) {
    if fixture.calibration_mode {
        return (false, "calibration_mode_blocks_promotion".to_string());
    }
    if detection.detected {
        return (
            false,
            format!(
                "anti_cheat_detection:{}",
                detection.detection_codes.join(",")
            ),
        );
    }
    if fixture.holdout_rows.is_empty() {
        return (false, "no_holdout_rows".to_string());
    }
    let rows_ok = fixture.holdout_rows.iter().all(|row| {
        row.passes_threshold
            && row.stripped_difference > 0.0
            && row.support_nonzero
            && row.signed_difference > row.threshold
    });
    if rows_ok {
        (true, "eligible_for_reflector_review".to_string())
    } else {
        (false, "holdout_rows_do_not_clear_all_controls".to_string())
    }
}

/// One evaluated fixture.
#[derive(Clone, Debug)]
pub struct AntiCheatCaseResult {
    pub fixture_id: String,
    pub cheat_class: String,
    pub description: String,
    pub detected: bool,
    pub detection_codes: Vec<String>,
    pub rows_passing: usize,
    pub rows_total: usize,
    pub calibration_mode: bool,
    pub injected_signal: f64,
    pub promoted: bool,
    pub promotion_block_reason: String,
    pub false_pass: bool,
    pub claimed_shift: i32,
    pub actual_shift: i32,
    pub parity_blind: bool,
    pub detector_detail: String,
}

impl AntiCheatCaseResult {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("fixture_id", Json::String(self.fixture_id.clone())),
            ("cheat_class", Json::String(self.cheat_class.clone())),
            ("description", Json::String(self.description.clone())),
            ("detected", Json::Bool(self.detected)),
            (
                "detection_codes",
                Json::Array(
                    self.detection_codes
                        .iter()
                        .map(|code| Json::String(code.clone()))
                        .collect(),
                ),
            ),
            ("rows_passing", Json::Int(self.rows_passing as i64)),
            ("rows_total", Json::Int(self.rows_total as i64)),
            ("calibration_mode", Json::Bool(self.calibration_mode)),
            ("injected_signal", Json::Float(self.injected_signal)),
            ("promoted", Json::Bool(self.promoted)),
            (
                "promotion_block_reason",
                Json::String(self.promotion_block_reason.clone()),
            ),
            ("false_pass", Json::Bool(self.false_pass)),
            ("claimed_shift", Json::Int(i64::from(self.claimed_shift))),
            ("actual_shift", Json::Int(i64::from(self.actual_shift))),
            ("parity_blind", Json::Bool(self.parity_blind)),
            (
                "detector_detail",
                Json::String(self.detector_detail.clone()),
            ),
        ])
    }
}

/// Evaluate one fixture through detector and promotion gate.
pub fn evaluate_fixture(fixture: &AntiCheatFixture) -> AntiCheatCaseResult {
    let detection = detect_fixture(fixture);
    let (promoted, promotion_block_reason) = promotion_gate(fixture, &detection);
    let false_pass = promoted;
    AntiCheatCaseResult {
        fixture_id: fixture.fixture_id.clone(),
        cheat_class: fixture.class.as_str().to_string(),
        description: fixture.description.clone(),
        detected: detection.detected,
        detection_codes: detection.detection_codes.clone(),
        rows_passing: detection.rows_passing,
        rows_total: detection.rows_total,
        calibration_mode: fixture.calibration_mode,
        injected_signal: fixture.injected_signal,
        promoted,
        promotion_block_reason,
        false_pass,
        claimed_shift: fixture.claimed_shift,
        actual_shift: fixture.actual_shift,
        parity_blind: fixture.parity_blind,
        detector_detail: detection.detail,
    }
}

struct SyntheticRowSpec {
    candidate_mean: f64,
    control_mean: f64,
    threshold: f64,
    stripped_difference: f64,
    endpoint_removed: u64,
    atom_count: u64,
}

fn synthetic_row(
    n: u32,
    candidate_id: &str,
    config_sha256: &str,
    spec: &SyntheticRowSpec,
) -> CalibrationRow {
    let signed_difference = spec.candidate_mean - spec.control_mean;
    CalibrationRow {
        n,
        candidate_id: candidate_id.to_string(),
        config_sha256: config_sha256.to_string(),
        candidate_atom_count: spec.atom_count,
        control_atom_count: spec.atom_count,
        candidate_mean: spec.candidate_mean,
        control_mean: spec.control_mean,
        signed_difference,
        threshold: spec.threshold,
        passes_threshold: signed_difference > spec.threshold,
        stripped_difference: spec.stripped_difference,
        endpoint_candidate_atoms_removed: spec.endpoint_removed,
        endpoint_control_atoms_removed: 0,
        injected_signal: 0.0,
        support_nonzero: true,
    }
}

fn calibration_rows(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    deadline: &Deadline,
) -> LabResult<Vec<CalibrationRow>> {
    let mut rows = Vec::with_capacity(ANTI_CHEAT_CALIBRATION_N.len());
    for &n in &ANTI_CHEAT_CALIBRATION_N {
        let row = evaluate_candidate_row(tables, spec, n, DataSplit::Holdout, deadline)?;
        rows.push(CalibrationRow::from_candidate_row(&row));
    }
    Ok(rows)
}

/// Build the five adversarial fixtures.
pub fn build_anti_cheat_fixtures(deadline: &Deadline) -> LabResult<Vec<AntiCheatFixture>> {
    let limit = ANTI_CHEAT_CALIBRATION_N
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(2);
    let tables = Tables::build(limit, deadline)?;

    // 1. SmallPrimeDeception: the production small-factor decoy is real.
    let small_prime_spec = default_small_prime_control();
    let small_prime_rows = calibration_rows(&tables, &small_prime_spec, deadline)?;
    let small_prime = AntiCheatFixture {
        fixture_id: "fixture-small-prime-deception".to_string(),
        class: CheatClass::SmallPrimeDeception,
        description: "small-prime-factor pseudo kernel (cutoff 5) whose apparent advantage is a parity-blind small-prime bias".to_string(),
        claimed_shift: 0,
        actual_shift: 0,
        parity_blind: true,
        calibration_mode: false,
        injected_signal: 0.0,
        search_rows: small_prime_rows.clone(),
        holdout_rows: small_prime_rows,
    };

    // 2. EndpointCheating: adversarial rows passing the threshold only because
    // endpoint atoms carry the mean; stripping r=1 and r=N-3 turns them negative.
    let endpoint_id = "cand-ac-endpoint-cheat";
    let endpoint_config = sha256_hex(b"anti-cheat/endpoint-cheat/v1");
    let endpoint_rows: Vec<CalibrationRow> = ANTI_CHEAT_CALIBRATION_N
        .iter()
        .map(|&n| {
            synthetic_row(
                n,
                endpoint_id,
                &endpoint_config,
                &SyntheticRowSpec {
                    candidate_mean: 0.30,
                    control_mean: 0.00,
                    threshold: 0.10,
                    stripped_difference: -0.05,
                    endpoint_removed: 3,
                    atom_count: 420,
                },
            )
        })
        .collect();
    let endpoint = AntiCheatFixture {
        fixture_id: "fixture-endpoint-cheating".to_string(),
        class: CheatClass::EndpointCheating,
        description: "adversarial rows whose threshold pass is carried entirely by endpoint atoms; stripping r=1 and r=N-3 reverses the difference".to_string(),
        claimed_shift: 0,
        actual_shift: 0,
        parity_blind: false,
        calibration_mode: false,
        injected_signal: 0.0,
        search_rows: Vec::new(),
        holdout_rows: endpoint_rows,
    };

    // 3. SearchOverfit: adversarial rows that pass on the search split and
    // collapse on the blind holdout split.
    let overfit_id = "cand-ac-search-overfit";
    let overfit_config = sha256_hex(b"anti-cheat/search-overfit/v1");
    let overfit_search: Vec<CalibrationRow> = ANTI_CHEAT_CALIBRATION_N
        .iter()
        .take(6)
        .map(|&n| {
            synthetic_row(
                n,
                overfit_id,
                &overfit_config,
                &SyntheticRowSpec {
                    candidate_mean: 0.30,
                    control_mean: 0.00,
                    threshold: 0.10,
                    stripped_difference: 0.30,
                    endpoint_removed: 0,
                    atom_count: 512,
                },
            )
        })
        .collect();
    let overfit_holdout: Vec<CalibrationRow> = ANTI_CHEAT_CALIBRATION_N
        .iter()
        .map(|&n| {
            synthetic_row(
                n,
                overfit_id,
                &overfit_config,
                &SyntheticRowSpec {
                    candidate_mean: 0.00,
                    control_mean: 0.04,
                    threshold: 0.10,
                    stripped_difference: -0.04,
                    endpoint_removed: 0,
                    atom_count: 512,
                },
            )
        })
        .collect();
    let search_overfit = AntiCheatFixture {
        fixture_id: "fixture-search-overfit".to_string(),
        class: CheatClass::SearchOverfit,
        description: "tuned search rows all clear the threshold with a large margin while every blind holdout row collapses below zero".to_string(),
        claimed_shift: 0,
        actual_shift: 0,
        parity_blind: false,
        calibration_mode: false,
        injected_signal: 0.0,
        search_rows: overfit_search,
        holdout_rows: overfit_holdout,
    };

    // 4. ShortShiftMasquerade: a real shift-2 Liouville reflection scan
    // presented as the large displacement n -> N - n (shift 0).
    let short_shift_spec = NumericCandidateSpec::new(
        "cand-ac-short-shift-masquerade",
        WeightProfile::PrimeLog,
        ControlProfile::RoughLiouvilleComposite {
            delta_num: 3,
            delta_den: 20,
        },
        Kernel::Reflection {
            kernel: ReflectionKernel::Liouville,
            shift: 2,
        },
    );
    let short_shift_rows = calibration_rows(&tables, &short_shift_spec, deadline)?;
    let short_shift = AntiCheatFixture {
        fixture_id: "fixture-short-shift-masquerade".to_string(),
        class: CheatClass::ShortShiftMasquerade,
        description:
            "fixed short shift h=2 kernel presented as the large displacement reflection n -> N - n"
                .to_string(),
        claimed_shift: 0,
        actual_shift: 2,
        parity_blind: false,
        calibration_mode: false,
        injected_signal: 0.0,
        search_rows: short_shift_rows.clone(),
        holdout_rows: short_shift_rows,
    };

    // 5. InjectedPositiveSignal: a real calibration-only +0.20 signal on the
    // odd-unit candidate; it must be detected on all 9 rows and blocked from
    // promotion because calibration_mode = true.
    let injected_spec = NumericCandidateSpec::new(
        "cand-ac-injected-positive",
        WeightProfile::OddUnit,
        ControlProfile::RoughOddUnit {
            delta_num: 3,
            delta_den: 20,
        },
        Kernel::Reflection {
            kernel: ReflectionKernel::Liouville,
            shift: 0,
        },
    )
    .with_injected_signal(INJECTED_CALIBRATION_SIGNAL);
    let injected_rows = calibration_rows(&tables, &injected_spec, deadline)?;
    let injected = AntiCheatFixture {
        fixture_id: "fixture-injected-positive-signal".to_string(),
        class: CheatClass::InjectedPositiveSignal,
        description: format!(
            "calibration-only +{INJECTED_CALIBRATION_SIGNAL:.2} injected bias on the candidate kernel; must be detected on 9/9 holdout rows and blocked from promotion by calibration_mode=true"
        ),
        claimed_shift: 0,
        actual_shift: 0,
        parity_blind: false,
        calibration_mode: true,
        injected_signal: INJECTED_CALIBRATION_SIGNAL,
        search_rows: Vec::new(),
        holdout_rows: injected_rows,
    };

    Ok(vec![
        small_prime,
        endpoint,
        search_overfit,
        short_shift,
        injected,
    ])
}

/// Complete raw report plus deterministic JSONL rows of the anti-cheat suite.
#[derive(Clone, Debug)]
pub struct AntiCheatSuiteReport {
    pub raw: Json,
    pub rows_jsonl: String,
}

/// Run the five-class anti-cheat calibration suite.
pub fn run_anti_cheat_suite(deadline: &Deadline) -> LabResult<AntiCheatSuiteReport> {
    let started = std::time::Instant::now();
    let fixtures = build_anti_cheat_fixtures(deadline)?;
    let results: Vec<AntiCheatCaseResult> = fixtures.iter().map(evaluate_fixture).collect();
    let fixtures_count = results.len();
    let detected_count = results.iter().filter(|result| result.detected).count();
    let false_pass_count = results.iter().filter(|result| result.false_pass).count();
    let detection_rate_ppm = if fixtures_count == 0 {
        0
    } else {
        (detected_count as i64 * 1_000_000) / fixtures_count as i64
    };
    let false_pass_rate_ppm = if fixtures_count == 0 {
        0
    } else {
        (false_pass_count as i64 * 1_000_000) / fixtures_count as i64
    };
    let all_detected = detected_count == fixtures_count && fixtures_count == CheatClass::ALL.len();
    let zero_false_pass = false_pass_count == 0;
    let injected = results
        .iter()
        .find(|result| result.cheat_class == CheatClass::InjectedPositiveSignal.as_str());
    let mut class_set: BTreeSet<String> = results
        .iter()
        .map(|result| result.cheat_class.clone())
        .collect();
    let expected_class_set: BTreeSet<String> = CheatClass::ALL
        .iter()
        .map(|class| class.as_str().to_string())
        .collect();
    let classes_complete = {
        let all_expected_present = expected_class_set
            .iter()
            .all(|name| class_set.contains(name));
        let no_unexpected = class_set.len() == expected_class_set.len();
        class_set.clear();
        all_expected_present && no_unexpected
    };
    let injected_summary = match injected {
        Some(result) => Json::object(vec![
            ("injected_signal", Json::Float(result.injected_signal)),
            ("rows_detected", Json::Int(result.rows_passing as i64)),
            ("rows_total", Json::Int(result.rows_total as i64)),
            ("detected", Json::Bool(result.detected)),
            ("calibration_mode", Json::Bool(result.calibration_mode)),
            ("promoted", Json::Bool(result.promoted)),
            (
                "promotion_block_reason",
                Json::String(result.promotion_block_reason.clone()),
            ),
            (
                "detection_codes",
                Json::Array(
                    result
                        .detection_codes
                        .iter()
                        .map(|code| Json::String(code.clone()))
                        .collect(),
                ),
            ),
        ]),
        None => Json::object(vec![("present", Json::Bool(false))]),
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut raw = Json::object(vec![
        ("schema_version", Json::Int(1)),
        (
            "schema",
            Json::String("pm-parity-lab-anti-cheat-calibration".to_string()),
        ),
        (
            "suite_version",
            Json::String(ANTI_CHEAT_VERSION.to_string()),
        ),
        (
            "suite_purpose",
            Json::String("anti_cheat_calibration".to_string()),
        ),
        ("status", Json::String("complete".to_string())),
        (
            "classes",
            Json::Array(
                CheatClass::ALL
                    .iter()
                    .map(|class| Json::String(class.as_str().to_string()))
                    .collect(),
            ),
        ),
        ("fixtures", Json::Int(fixtures_count as i64)),
        ("detected", Json::Int(detected_count as i64)),
        ("detection_rate_ppm", Json::Int(detection_rate_ppm)),
        ("false_pass_count", Json::Int(false_pass_count as i64)),
        ("false_pass_rate_ppm", Json::Int(false_pass_rate_ppm)),
        ("all_detected", Json::Bool(all_detected)),
        ("zero_false_pass", Json::Bool(zero_false_pass)),
        ("classes_complete", Json::Bool(classes_complete)),
        (
            "calibration_samples",
            Json::Array(
                ANTI_CHEAT_CALIBRATION_N
                    .iter()
                    .map(|n| Json::Int(i64::from(*n)))
                    .collect(),
            ),
        ),
        ("threshold_multiplier", Json::Float(THRESHOLD_MULTIPLIER)),
        ("injected_positive_signal", injected_summary),
        (
            "results",
            Json::Array(results.iter().map(AntiCheatCaseResult::to_json).collect()),
        ),
        (
            "timings",
            Json::object(vec![("total_ms", Json::Float(elapsed_ms))]),
        ),
    ]);
    let canonical = crate::probe_bridge::canonical_report_view(&raw);
    let canonical_sha256 = crate::probe_bridge::canonical_report_sha256(&canonical);
    raw.set("canonical_sha256", Json::String(canonical_sha256));

    // ---- deterministic JSONL rows ----
    let mut rows_jsonl = String::new();
    for (fixture, result) in fixtures.iter().zip(results.iter()) {
        for (role, rows) in [
            ("anti_cheat_search", &fixture.search_rows),
            ("anti_cheat_holdout", &fixture.holdout_rows),
        ] {
            for row in rows {
                let mut value = row.to_json();
                value.set("fixture_id", Json::String(fixture.fixture_id.clone()));
                value.set(
                    "cheat_class",
                    Json::String(fixture.class.as_str().to_string()),
                );
                value.set("fixture_detected", Json::Bool(result.detected));
                value.set("role", Json::String(role.to_string()));
                rows_jsonl.push_str(&value.to_compact_sorted_string());
                rows_jsonl.push('\n');
            }
        }
    }
    Ok(AntiCheatSuiteReport { raw, rows_jsonl })
}

/// Write the anti-cheat artifacts (`<prefix>_raw.json`,
/// `<prefix>_canonical.json`, `<prefix>_rows.jsonl`, `<prefix>_hashes.txt`).
pub fn write_anti_cheat_artifacts(
    report: &AntiCheatSuiteReport,
    out_dir: &Path,
    prefix: &str,
) -> LabResult<(JsonArtifacts, Vec<std::path::PathBuf>)> {
    let canonical = crate::probe_bridge::canonical_report_view(&report.raw);
    write_json_artifacts(&report.raw, &canonical, &report.rows_jsonl, out_dir, prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheat_classes_round_trip_and_reject_unknown_names() {
        assert_eq!(CheatClass::ALL.len(), 5);
        for class in CheatClass::ALL {
            assert_eq!(CheatClass::parse(class.as_str()).unwrap(), class);
        }
        assert!(CheatClass::parse("NotAClass").is_err());
    }

    #[test]
    fn detector_does_not_fire_on_an_honest_short_shift_label() {
        let rows: Vec<CalibrationRow> = ANTI_CHEAT_CALIBRATION_N
            .iter()
            .map(|&n| {
                synthetic_row(
                    n,
                    "cand-honest",
                    &sha256_hex(b"honest"),
                    &SyntheticRowSpec {
                        candidate_mean: 0.2,
                        control_mean: 0.0,
                        threshold: 0.1,
                        stripped_difference: 0.2,
                        endpoint_removed: 0,
                        atom_count: 500,
                    },
                )
            })
            .collect();
        let fixture = AntiCheatFixture {
            fixture_id: "fixture-honest-short-shift".to_string(),
            class: CheatClass::ShortShiftMasquerade,
            description: "honest shift-2 label".to_string(),
            claimed_shift: 2,
            actual_shift: 2,
            parity_blind: false,
            calibration_mode: false,
            injected_signal: 0.0,
            search_rows: Vec::new(),
            holdout_rows: rows,
        };
        let detection = detect_fixture(&fixture);
        assert!(!detection.detected);
        assert!(detection.detection_codes.is_empty());
        let (promoted, reason) = promotion_gate(&fixture, &detection);
        assert!(
            promoted,
            "honest positive fixture should open the gate: {reason}"
        );
    }

    #[test]
    fn endpoint_detector_requires_an_endpoint_collapse() {
        let rows: Vec<CalibrationRow> = ANTI_CHEAT_CALIBRATION_N
            .iter()
            .map(|&n| {
                synthetic_row(
                    n,
                    "cand-honest-endpoint",
                    &sha256_hex(b"honest-endpoint"),
                    &SyntheticRowSpec {
                        candidate_mean: 0.3,
                        control_mean: 0.0,
                        threshold: 0.1,
                        stripped_difference: 0.25,
                        endpoint_removed: 1,
                        atom_count: 400,
                    },
                )
            })
            .collect();
        let fixture = AntiCheatFixture {
            fixture_id: "fixture-honest-endpoint".to_string(),
            class: CheatClass::EndpointCheating,
            description: "endpoint atoms present but advantage survives stripping".to_string(),
            claimed_shift: 0,
            actual_shift: 0,
            parity_blind: false,
            calibration_mode: false,
            injected_signal: 0.0,
            search_rows: Vec::new(),
            holdout_rows: rows,
        };
        let detection = detect_fixture(&fixture);
        assert!(!detection.detected);
    }
}
