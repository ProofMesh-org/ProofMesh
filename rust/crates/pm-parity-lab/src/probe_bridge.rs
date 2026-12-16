//! Real numeric bridge from the `probes` engine to `loop_runner` (#725 Slice 7).
//!
//! Slice 6 exposed experiment B as an engine baseline only: `probes::run_probe`
//! produced `ProbeReport` rows while `loop_runner::run_loop` consumed abstract
//! dictionaries, and nothing connected the two.  This module defines the
//! missing adapter:
//!
//! * [`NumericCandidateSpec`] maps an operator-grammar weight label, a weight
//!   function, a matched rough control, a reflection/bilinear kernel and a
//!   bilinear split into a concrete numeric weight function over the odd
//!   support.  Atoms with zero weight never enter any denominator (the
//!   "zero-weight-out-of-denominator" rule), and even arguments always receive
//!   weight zero.
//! * [`run_bridged_experiment`] scores multiple candidates on a frozen search
//!   split (`N in {10^4, 10^5}`, residues `0, 2, 4 mod 6` at both scales),
//!   freezes the winning `config_sha256`, and only then evaluates the winner on
//!   an independent holdout split (`N in {5*10^5, 10^6, 5*10^6}`, explicitly
//!   including `500004`, `999996`, `5000004` so every scale has a 6-divisible
//!   sample).  Holdout results are written back into `loop_runner`'s gate and
//!   failure constraints as real numbers, including honest
//!   `negative_finding` / `no_holdout_improvement` verdicts.
//! * Endpoint stripping (`r = 1, N-3`), `N mod 6` strata, and a deliberately
//!   parity-blind small-prime-factor control are reported with real values;
//!   no field is `null` or `not_evaluated`.
//!
//! `injected_signal` is a calibration-only additive bias on the candidate
//! kernel (never on its control).  It is `0.0` for every production candidate;
//! the dual-sided calibration test uses it to prove the same verdict pipeline
//! can detect a true positive, while the real candidate set stays negative.

use crate::calibration::{validate_split_config, FrozenHoldout};
use crate::json::Json;
use crate::loop_runner::{run_loop, HoldoutGateEvidence, LoopRequest};
use crate::provenance::{engine_source_sha256, text_sha256, validate_candidate_id};
use crate::sha256::{is_sha256_hex, sha256_hex};
use crate::sieve::{dirichlet_character, floor_pow_rational, Deadline, Tables, MAX_SUPPORTED_N};
use crate::{DataSplit, LabError, LabResult};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Frozen search split: two scales, each covering residues 0, 2 and 4 mod 6.
pub const SEARCH_N: [u32; 6] = [10_000, 10_002, 10_004, 100_000, 100_002, 100_004];
/// Frozen holdout split: three scales, each covering residues 0, 2 and 4 mod 6,
/// including the explicit 6-divisible samples 500004, 999996 and 5000004.
pub const HOLDOUT_N: [u32; 9] = [
    500_000, 500_002, 500_004, 999_996, 999_998, 1_000_000, 5_000_000, 5_000_002, 5_000_004,
];
/// The holdout samples that close the residue-0 gap at each holdout scale.
pub const EXPLICIT_ZERO_RESIDUE_SAMPLES: [u32; 3] = [500_004, 999_996, 5_000_004];
/// Hypothesis-test multiplier shared with the probe triage rule.
pub const THRESHOLD_MULTIPLIER: f64 = 5.0;
/// Calibration bias used by the dual-sided positive-control test.
pub const CALIBRATION_INJECTED_SIGNAL: f64 = 0.25;

pub const SELECTION_RULE: &str = "frozen before holdout: exclude parity_blind and zero-support candidates; rank eligible candidates by mean normalized_advantage over the six search rows (N in {10000,10002,10004,100000,100002,100004}, residues 0,2,4 mod 6 at both scales), then search_pass_count, then search_mean_difference, then candidate id lexicographically; the rank-1 candidate is the winner and its config_sha256 is frozen before any holdout table is built";
pub const THRESHOLD_RULE: &str = "row threshold = 5*sqrt(1/candidate_atom_count + 1/control_atom_count), where atoms with zero weight are excluded from counts and masses; normalized_advantage = signed_difference/threshold; pass = signed_difference > threshold; means are 0.0 when mass is zero with support_nonzero=false";
pub const HOLDOUT_VERDICT_RULE: &str = "candidate_positive iff every one of the nine frozen holdout rows has signed_difference > threshold and every endpoint-stripped difference (r=1 and r=N-3 removed) is positive; otherwise no_holdout_improvement when the holdout mean difference is <= 0 or <= the frozen search mean difference, else negative_finding; parity_blind kernels are reported as parity_blind and are never eligible for selection";
/// Character-support alignment policy for reflection kernels (#725 R6-1).
///
/// For a character reflection kernel `chi_q(N + shift - k)` the candidate
/// weight and the matched rough control are both restricted to the atoms
/// `k` (with reflected argument `r = N + shift - k`) that lie in the
/// character support on *both* sides: `gcd(k, q) = 1` and `gcd(r, q) = 1`.
/// Before this rule the rough control excluded every multiple of `q` whenever
/// `z = floor(N^delta) >= q`, while the candidate still counted them, so the
/// control mean carried a deterministic `-chi_q(N + shift)/(q - 1)` bias
/// (the documented mod-5 `+0.25/-0.25` artifact).  With the aligned support
/// the candidate and the control see exactly the same residue classes modulo
/// `q`; both means share the restricted-character average
/// `-chi_q(N + shift)/(q - 2)` (or `0` when `q | N + shift`) and the
/// candidate-minus-control contrast is an O(N^-1/2) fluctuation.  The
/// per-row audit is reported as `modulus_support_symmetry_ok`.
pub const CHARACTER_SUPPORT_POLICY: &str = "for ReflectionKernel::Character(q) the candidate weight and the matched rough control are both restricted to atoms k with gcd(k, q) = 1 and gcd(N + shift - k, q) = 1; candidate and control character supports modulo q are identical by construction and modulus_support_symmetry_ok audits that the effective support class sets coincide (vacuously true for non-character kernels)";

/// Numeric semantics of the operator-grammar weight labels used by the bridge.
///
/// * `log` -- `ln(k)` on prime odd arguments (operator `Log`);
/// * `one_plus_lambda_composite` -- weight `2` on composite odd arguments with
///   `lambda(k) = 1` (the probe's global `nu_+` control support, operator `One`);
/// * `one` -- weight `1` on every odd argument (operator `One` on the full
///   odd support);
/// * `log+one_plus_lambda_composite` -- the sum of the first two supports.
///
/// Every function returns exactly `0.0` for even `x`, for `x < 3`, and for
/// arguments outside its support; such atoms never enter a denominator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeightProfile {
    PrimeLog,
    LiouvilleComposite,
    OddUnit,
    PrimeLogPlusComposite,
}

impl WeightProfile {
    pub fn operator_label(self) -> &'static str {
        match self {
            WeightProfile::PrimeLog => "log",
            WeightProfile::LiouvilleComposite => "one_plus_lambda_composite",
            WeightProfile::OddUnit => "one",
            WeightProfile::PrimeLogPlusComposite => "log+one_plus_lambda_composite",
        }
    }

    pub fn weight(self, tables: &Tables, x: u32) -> f64 {
        if x < 3 || x.is_multiple_of(2) || x > tables.limit() {
            return 0.0;
        }
        let prime_log = if tables.is_prime(x) {
            f64::from(x).ln()
        } else {
            0.0
        };
        let composite_lambda_one = if x >= 2 && !tables.is_prime(x) && tables.lambda_at(x) == 1 {
            2.0
        } else {
            0.0
        };
        match self {
            WeightProfile::PrimeLog => prime_log,
            WeightProfile::LiouvilleComposite => composite_lambda_one,
            WeightProfile::OddUnit => 1.0,
            WeightProfile::PrimeLogPlusComposite => prime_log + composite_lambda_one,
        }
    }
}

/// Matched rough controls on the same odd support as the candidate weight.
///
/// `z(N) = floor(N^(delta_num/delta_den))` is computed with the pure-integer
/// root, and an atom is in the control only when its smallest prime factor
/// exceeds `max(2, z)`; zero-weight atoms never enter the denominator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlProfile {
    RoughLiouvilleComposite { delta_num: u32, delta_den: u32 },
    RoughOddUnit { delta_num: u32, delta_den: u32 },
}

impl ControlProfile {
    pub fn delta(self) -> (u32, u32) {
        match self {
            ControlProfile::RoughLiouvilleComposite {
                delta_num,
                delta_den,
            }
            | ControlProfile::RoughOddUnit {
                delta_num,
                delta_den,
            } => (delta_num, delta_den),
        }
    }

    pub fn label(self) -> String {
        let (num, den) = self.delta();
        match self {
            ControlProfile::RoughLiouvilleComposite { .. } => {
                format!("rough_lambda_plus_composite_{num}/{den}")
            }
            ControlProfile::RoughOddUnit { .. } => format!("rough_odd_unit_{num}/{den}"),
        }
    }

    pub fn threshold_z(self, n: u32) -> u32 {
        let (num, den) = self.delta();
        floor_pow_rational(u64::from(n), num, den).min(u64::from(u32::MAX)) as u32
    }

    pub fn weight(self, tables: &Tables, x: u32, z: u32) -> f64 {
        if x < 3 || x.is_multiple_of(2) || x > tables.limit() {
            return 0.0;
        }
        if tables.smallest_prime_factor(x) <= z.max(2) {
            return 0.0;
        }
        match self {
            ControlProfile::RoughLiouvilleComposite { .. } => {
                if !tables.is_prime(x) && tables.lambda_at(x) == 1 {
                    2.0
                } else {
                    0.0
                }
            }
            ControlProfile::RoughOddUnit { .. } => 1.0,
        }
    }

    pub fn to_json(self) -> Json {
        let (num, den) = self.delta();
        match self {
            ControlProfile::RoughLiouvilleComposite { .. } => Json::object(vec![
                ("label", Json::String(self.label())),
                ("kind", Json::String("rough_lambda_plus_composite".to_string())),
                ("delta_num", Json::Int(i64::from(num))),
                ("delta_den", Json::Int(i64::from(den))),
                ("z_rule", Json::String("z = floor(N^(delta_num/delta_den)) by integer binary search; keep atoms with smallest_prime_factor > max(2, z)".to_string())),
            ]),
            ControlProfile::RoughOddUnit { .. } => Json::object(vec![
                ("label", Json::String(self.label())),
                ("kind", Json::String("rough_odd_unit".to_string())),
                ("delta_num", Json::Int(i64::from(num))),
                ("delta_den", Json::Int(i64::from(den))),
                ("z_rule", Json::String("z = floor(N^(delta_num/delta_den)) by integer binary search; keep atoms with smallest_prime_factor > max(2, z)".to_string())),
            ]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReflectionKernel {
    Liouville,
    Mobius,
    Character(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BilinearAlpha {
    Mod3,
    Liouville,
    One,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BilinearBeta {
    Liouville,
    One,
}

/// Sign kernel applied to the candidate support.
///
/// * Reflection kernels use `sign = kernel(N + shift - k)` with weight applied
///   to `k` (the probe's reflection convention).
/// * `Bilinear` scans the probe's bilinear dyadic window
///   `m in [N^m_exp, 2*N^m_exp)`, `k in [N/(2m), (N+shift-3)/m]`, uses
///   `sign = alpha(m)*beta(k)` and applies the weight and rough control to the
///   odd shifted target `r = N + shift - m*k`.
/// * `SmallFactorPseudo` is the parity-blind false discriminator: it uses
///   `sign = +1` when `spf(k) <= cutoff` and `-1` otherwise, never touching
///   `lambda(r)`.  It is reported as a control and excluded from selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kernel {
    Reflection {
        kernel: ReflectionKernel,
        shift: i32,
    },
    Bilinear {
        shift: i32,
        m_exp_num: u32,
        m_exp_den: u32,
        alpha: BilinearAlpha,
        beta: BilinearBeta,
    },
    SmallFactorPseudo {
        cutoff: u32,
    },
}

impl Kernel {
    pub fn shift(self) -> i32 {
        match self {
            Kernel::Reflection { shift, .. } | Kernel::Bilinear { shift, .. } => shift,
            Kernel::SmallFactorPseudo { .. } => 0,
        }
    }

    pub fn is_parity_blind(self) -> bool {
        matches!(self, Kernel::SmallFactorPseudo { .. })
    }

    pub fn to_json(self) -> Json {
        match self {
            Kernel::Reflection { kernel, shift } => {
                let (kind, detail) = match kernel {
                    ReflectionKernel::Liouville => ("liouville", "lambda(r)"),
                    ReflectionKernel::Mobius => ("mobius", "mu(r)"),
                    ReflectionKernel::Character(modulus) => {
                        ("character", match modulus {
                            3 => "chi3(r)",
                            4 => "chi4(r)",
                            5 => "chi5(r)",
                            8 => "chi8(r)",
                            _ => "chi(r)",
                        })
                    }
                };
                Json::object(vec![
                    ("kind", Json::String("reflection".to_string())),
                    ("kernel", Json::String(kind.to_string())),
                    ("sign", Json::String(format!("{detail} with r = N + shift - k"))),
                    ("shift", Json::Int(i64::from(shift))),
                    ("weight_argument", Json::String("k".to_string())),
                ])
            }
            Kernel::Bilinear {
                shift,
                m_exp_num,
                m_exp_den,
                alpha,
                beta,
            } => {
                let alpha_label = match alpha {
                    BilinearAlpha::Mod3 => "mod3",
                    BilinearAlpha::Liouville => "liouville",
                    BilinearAlpha::One => "one",
                };
                let beta_label = match beta {
                    BilinearBeta::Liouville => "liouville",
                    BilinearBeta::One => "one",
                };
                Json::object(vec![
                    ("kind", Json::String("bilinear".to_string())),
                    ("sign", Json::String(format!("{alpha_label}(m)*{beta_label}(k)"))),
                    ("shift", Json::Int(i64::from(shift))),
                    ("m_exp_num", Json::Int(i64::from(m_exp_num))),
                    ("m_exp_den", Json::Int(i64::from(m_exp_den))),
                    ("weight_argument", Json::String("r".to_string())),
                ])
            }
            Kernel::SmallFactorPseudo { cutoff } => Json::object(vec![
                ("kind", Json::String("small_factor_pseudo".to_string())),
                (
                    "sign",
                    Json::String(format!(
                        "+1 if smallest_prime_factor(k) <= {cutoff}, else -1; lambda(r) is never used"
                    )),
                ),
                ("cutoff", Json::Int(i64::from(cutoff))),
                ("weight_argument", Json::String("k".to_string())),
            ]),
        }
    }
}

/// Full numeric candidate specification for the bridge.
#[derive(Clone, Debug, PartialEq)]
pub struct NumericCandidateSpec {
    pub id: String,
    pub operator_expression: String,
    pub weight: WeightProfile,
    pub control: ControlProfile,
    pub kernel: Kernel,
    /// Calibration-only additive bias on the candidate kernel; `0.0` for all
    /// production candidates.
    pub injected_signal: f64,
}

impl NumericCandidateSpec {
    pub fn new(id: &str, weight: WeightProfile, control: ControlProfile, kernel: Kernel) -> Self {
        Self {
            id: id.to_string(),
            operator_expression: weight.operator_label().to_string(),
            weight,
            control,
            kernel,
            injected_signal: 0.0,
        }
    }

    /// Mark a calibration candidate.  Never used by [`default_candidates`].
    pub fn with_injected_signal(mut self, bias: f64) -> Self {
        self.injected_signal = bias;
        self
    }

    pub fn parity_blind(&self) -> bool {
        self.kernel.is_parity_blind()
    }

    pub fn validate(&self) -> LabResult<()> {
        validate_candidate_id(&self.id)?;
        if self.operator_expression != self.weight.operator_label() {
            return Err(LabError::Invalid(format!(
                "candidate {} operator_expression '{}' does not match weight profile '{}'",
                self.id,
                self.operator_expression,
                self.weight.operator_label()
            )));
        }
        if !self.injected_signal.is_finite() || self.injected_signal.abs() > 2.0 {
            return Err(LabError::Invalid(format!(
                "candidate {} injected_signal must be finite with |bias| <= 2",
                self.id
            )));
        }
        let (delta_num, delta_den) = self.control.delta();
        if delta_den == 0
            || delta_den > 1000
            || delta_num == 0
            || delta_num > delta_den
            || u64::from(delta_num) * 2 > u64::from(delta_den)
        {
            return Err(LabError::Invalid(format!(
                "candidate {} control delta must be a rational in (0, 1/2] with denominator <= 1000",
                self.id
            )));
        }
        match self.kernel {
            Kernel::Reflection { kernel, shift } => {
                if !(-64..=64).contains(&shift) {
                    return Err(LabError::Invalid(format!(
                        "candidate {} reflection shift must be in -64..=64",
                        self.id
                    )));
                }
                if let ReflectionKernel::Character(modulus) = kernel {
                    if !matches!(modulus, 3 | 4 | 5 | 8) {
                        return Err(LabError::Invalid(format!(
                            "candidate {} character kernel supports moduli 3, 4, 5 and 8",
                            self.id
                        )));
                    }
                }
            }
            Kernel::Bilinear {
                shift,
                m_exp_num,
                m_exp_den,
                ..
            } => {
                if !(-64..=64).contains(&shift) {
                    return Err(LabError::Invalid(format!(
                        "candidate {} bilinear shift must be in -64..=64",
                        self.id
                    )));
                }
                if m_exp_den == 0
                    || m_exp_den > 1000
                    || m_exp_num == 0
                    || m_exp_num > m_exp_den
                    || u64::from(m_exp_num) * 4 < u64::from(m_exp_den)
                    || u64::from(m_exp_num) * 2 > u64::from(m_exp_den)
                {
                    return Err(LabError::Invalid(format!(
                        "candidate {} bilinear m_exp must be a rational in [1/4, 1/2]",
                        self.id
                    )));
                }
            }
            Kernel::SmallFactorPseudo { cutoff } => {
                if !(2..=100).contains(&cutoff) {
                    return Err(LabError::Invalid(format!(
                        "candidate {} small-prime cutoff must be in 2..=100",
                        self.id
                    )));
                }
            }
        }
        Ok(())
    }

    /// Canonical configuration (the calibration bias is part of the identity).
    pub fn config_json(&self) -> Json {
        Json::object(vec![
            ("id", Json::String(self.id.clone())),
            (
                "operator_expression",
                Json::String(self.operator_expression.clone()),
            ),
            (
                "weight",
                Json::String(self.weight.operator_label().to_string()),
            ),
            ("control", self.control.to_json()),
            ("kernel", self.kernel.to_json()),
            ("injected_signal", Json::Float(self.injected_signal)),
        ])
    }

    pub fn config_sha256(&self) -> String {
        text_sha256(self.config_json().to_compact_sorted_string().as_bytes())
    }
}

pub fn default_small_prime_control() -> NumericCandidateSpec {
    NumericCandidateSpec::new(
        "cand-pseudo-small-factor-5",
        WeightProfile::PrimeLog,
        ControlProfile::RoughLiouvilleComposite {
            delta_num: 3,
            delta_den: 20,
        },
        Kernel::SmallFactorPseudo { cutoff: 5 },
    )
}

/// Production candidate set.  All candidates have `injected_signal = 0.0`.
pub fn default_candidates() -> Vec<NumericCandidateSpec> {
    let liouville = |shift: i32| Kernel::Reflection {
        kernel: ReflectionKernel::Liouville,
        shift,
    };
    let delta_015 = ControlProfile::RoughLiouvilleComposite {
        delta_num: 3,
        delta_den: 20,
    };
    let delta_025 = ControlProfile::RoughLiouvilleComposite {
        delta_num: 1,
        delta_den: 4,
    };
    vec![
        NumericCandidateSpec::new(
            "cand-prime-log-liouville-d015",
            WeightProfile::PrimeLog,
            delta_015,
            liouville(0),
        ),
        NumericCandidateSpec::new(
            "cand-prime-log-liouville-d025",
            WeightProfile::PrimeLog,
            delta_025,
            liouville(0),
        ),
        NumericCandidateSpec::new(
            "cand-prime-log-mobius",
            WeightProfile::PrimeLog,
            delta_015,
            Kernel::Reflection {
                kernel: ReflectionKernel::Mobius,
                shift: 0,
            },
        ),
        NumericCandidateSpec::new(
            "cand-prime-log-chi3",
            WeightProfile::PrimeLog,
            delta_015,
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(3),
                shift: 0,
            },
        ),
        NumericCandidateSpec::new(
            "cand-liouville-composite-d015",
            WeightProfile::LiouvilleComposite,
            delta_015,
            liouville(0),
        ),
        NumericCandidateSpec::new(
            "cand-odd-unit-d015",
            WeightProfile::OddUnit,
            ControlProfile::RoughOddUnit {
                delta_num: 3,
                delta_den: 20,
            },
            liouville(0),
        ),
        NumericCandidateSpec::new(
            "cand-prime-plus-composite-d015",
            WeightProfile::PrimeLogPlusComposite,
            delta_015,
            liouville(0),
        ),
        NumericCandidateSpec::new(
            "cand-prime-log-shift2",
            WeightProfile::PrimeLog,
            delta_015,
            liouville(2),
        ),
        default_small_prime_control(),
        NumericCandidateSpec::new(
            "cand-bilinear-prime-log-m035",
            WeightProfile::PrimeLog,
            delta_015,
            Kernel::Bilinear {
                shift: 0,
                m_exp_num: 7,
                m_exp_den: 20,
                alpha: BilinearAlpha::Mod3,
                beta: BilinearBeta::Liouville,
            },
        ),
    ]
}

fn mobius_at(tables: &Tables, x: u32) -> i8 {
    if x < 2 {
        return if x == 1 { 1 } else { 0 };
    }
    let mut value = 1i8;
    let mut remainder = x;
    while remainder > 1 {
        let prime = tables.smallest_prime_factor(remainder);
        if prime < 2 || prime > remainder {
            return 0;
        }
        let mut exponent = 0u32;
        while remainder.is_multiple_of(prime) {
            remainder /= prime;
            exponent += 1;
        }
        if exponent > 1 {
            return 0;
        }
        value = -value;
    }
    value
}

fn reflection_sign(tables: &Tables, kernel: ReflectionKernel, r: u32) -> f64 {
    match kernel {
        ReflectionKernel::Liouville => f64::from(tables.lambda_at(r)),
        ReflectionKernel::Mobius => f64::from(mobius_at(tables, r)),
        ReflectionKernel::Character(modulus) => {
            f64::from(dirichlet_character(modulus, r).unwrap_or(0))
        }
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// Modulus of a character reflection kernel; `None` for every other kernel.
fn character_support_modulus(kernel: Kernel) -> Option<u32> {
    match kernel {
        Kernel::Reflection {
            kernel: ReflectionKernel::Character(modulus),
            ..
        } => Some(modulus),
        _ => None,
    }
}

/// Aligned character support predicate: the weight argument `k` and the
/// reflected argument `r = N + shift - k` must both be units modulo `q`.
fn in_character_support(k: u32, r: u32, modulus: u32) -> bool {
    gcd_u32(k, modulus) == 1 && gcd_u32(r, modulus) == 1
}

/// Per-row audit of the effective character supports modulo `q`.
///
/// The bitsets record which residue classes `k mod q` actually contribute a
/// non-zero candidate weight / control weight.  `modulus_support_symmetry_ok`
/// is true when the candidate and control class supports are identical and
/// non-empty.  Non-character kernels carry no modulus and report `true`.
#[derive(Clone, Debug, Default)]
struct CharacterSupportAudit {
    modulus: Option<u32>,
    candidate_classes: u16,
    control_classes: u16,
}

impl CharacterSupportAudit {
    fn new(modulus: Option<u32>) -> Self {
        Self {
            modulus,
            candidate_classes: 0,
            control_classes: 0,
        }
    }

    fn record(&mut self, k: u32, candidate_weight: f64, control_weight: f64) {
        let Some(modulus) = self.modulus else {
            return;
        };
        let class = k % modulus;
        assert!(
            class < 16,
            "character modulus residue class exceeds audit bitset"
        );
        if candidate_weight > 0.0 {
            self.candidate_classes |= 1u16 << class;
        }
        if control_weight > 0.0 {
            self.control_classes |= 1u16 << class;
        }
    }

    fn symmetry_ok(&self) -> bool {
        match self.modulus {
            None => true,
            Some(_) => {
                self.candidate_classes == self.control_classes && self.candidate_classes != 0
            }
        }
    }

    fn classes(mask: u16, modulus: Option<u32>) -> Vec<u32> {
        let Some(modulus) = modulus else {
            return Vec::new();
        };
        (0..modulus)
            .filter(|class| mask & (1u16 << class) != 0)
            .collect()
    }

    fn candidate_class_list(&self) -> Vec<u32> {
        Self::classes(self.candidate_classes, self.modulus)
    }

    fn control_class_list(&self) -> Vec<u32> {
        Self::classes(self.control_classes, self.modulus)
    }
}

fn mean_of(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn ratio(signed: f64, mass: f64) -> f64 {
    if mass > 0.0 {
        signed / mass
    } else {
        0.0
    }
}

fn threshold_for(candidate_count: u64, control_count: u64) -> f64 {
    if candidate_count == 0 || control_count == 0 {
        return f64::MAX;
    }
    THRESHOLD_MULTIPLIER * (1.0 / candidate_count as f64 + 1.0 / control_count as f64).sqrt()
}

#[derive(Default)]
struct Accumulator {
    candidate_count: u64,
    control_count: u64,
    candidate_mass: f64,
    control_mass: f64,
    candidate_signed: f64,
    control_signed: f64,
    stripped_candidate_mass: f64,
    stripped_control_mass: f64,
    stripped_candidate_signed: f64,
    stripped_control_signed: f64,
    endpoint_candidate_atoms: u64,
    endpoint_control_atoms: u64,
}

impl Accumulator {
    fn add(
        &mut self,
        candidate_weight: f64,
        control_weight: f64,
        sign: f64,
        endpoint: bool,
        injected_signal: f64,
    ) {
        if candidate_weight != 0.0 {
            self.candidate_count += 1;
            self.candidate_mass += candidate_weight;
            let contribution = candidate_weight * (sign + injected_signal);
            self.candidate_signed += contribution;
            if endpoint {
                self.endpoint_candidate_atoms += 1;
            } else {
                self.stripped_candidate_mass += candidate_weight;
                self.stripped_candidate_signed += contribution;
            }
        }
        if control_weight != 0.0 {
            self.control_count += 1;
            self.control_mass += control_weight;
            let contribution = control_weight * sign;
            self.control_signed += contribution;
            if endpoint {
                self.endpoint_control_atoms += 1;
            } else {
                self.stripped_control_mass += control_weight;
                self.stripped_control_signed += contribution;
            }
        }
    }

    fn into_row(
        self,
        n: u32,
        split: DataSplit,
        spec: &NumericCandidateSpec,
        support: &CharacterSupportAudit,
    ) -> CandidateRow {
        let candidate_mean = ratio(self.candidate_signed, self.candidate_mass);
        let control_mean = ratio(self.control_signed, self.control_mass);
        let signed_difference = candidate_mean - control_mean;
        let threshold = threshold_for(self.candidate_count, self.control_count);
        let normalized_advantage = if threshold.is_finite() && threshold > 0.0 {
            signed_difference / threshold
        } else {
            0.0
        };
        let stripped_candidate_mean =
            ratio(self.stripped_candidate_signed, self.stripped_candidate_mass);
        let stripped_control_mean = ratio(self.stripped_control_signed, self.stripped_control_mass);
        CandidateRow {
            n,
            split,
            candidate_id: spec.id.clone(),
            config_sha256: spec.config_sha256(),
            residue_mod_6: n % 6,
            candidate_count: self.candidate_count,
            control_count: self.control_count,
            candidate_mass: self.candidate_mass,
            control_mass: self.control_mass,
            candidate_signed_sum: self.candidate_signed,
            control_signed_sum: self.control_signed,
            candidate_mean,
            control_mean,
            signed_difference,
            threshold,
            normalized_advantage,
            passes_threshold: signed_difference > threshold,
            support_nonzero: self.candidate_mass > 0.0
                && self.control_mass > 0.0
                && self.candidate_count > 0
                && self.control_count > 0,
            endpoint_candidate_atoms_removed: self.endpoint_candidate_atoms,
            endpoint_control_atoms_removed: self.endpoint_control_atoms,
            stripped_candidate_mass: self.stripped_candidate_mass,
            stripped_control_mass: self.stripped_control_mass,
            stripped_candidate_signed_sum: self.stripped_candidate_signed,
            stripped_control_signed_sum: self.stripped_control_signed,
            stripped_candidate_mean,
            stripped_control_mean,
            stripped_difference: stripped_candidate_mean - stripped_control_mean,
            injected_signal: spec.injected_signal,
            modulus_support_symmetry_ok: support.symmetry_ok(),
            character_modulus: support.modulus,
            candidate_character_support: support.candidate_class_list(),
            control_character_support: support.control_class_list(),
        }
    }
}

/// One real numeric evaluation of a candidate at a single even `N`.
#[derive(Clone, Debug)]
pub struct CandidateRow {
    pub n: u32,
    pub split: DataSplit,
    pub candidate_id: String,
    pub config_sha256: String,
    pub residue_mod_6: u32,
    pub candidate_count: u64,
    pub control_count: u64,
    pub candidate_mass: f64,
    pub control_mass: f64,
    pub candidate_signed_sum: f64,
    pub control_signed_sum: f64,
    pub candidate_mean: f64,
    pub control_mean: f64,
    pub signed_difference: f64,
    pub threshold: f64,
    pub normalized_advantage: f64,
    pub passes_threshold: bool,
    pub support_nonzero: bool,
    pub endpoint_candidate_atoms_removed: u64,
    pub endpoint_control_atoms_removed: u64,
    pub stripped_candidate_mass: f64,
    pub stripped_control_mass: f64,
    pub stripped_candidate_signed_sum: f64,
    pub stripped_control_signed_sum: f64,
    pub stripped_candidate_mean: f64,
    pub stripped_control_mean: f64,
    pub stripped_difference: f64,
    pub injected_signal: f64,
    /// Whether candidate and matched-control character supports modulo the
    /// kernel's conductor are strictly aligned (true for non-character kernels).
    pub modulus_support_symmetry_ok: bool,
    /// Conductor `q` of a `Character(q)` reflection kernel; `None` otherwise.
    pub character_modulus: Option<u32>,
    /// Residue classes `k mod q` carrying a non-zero candidate weight.
    pub candidate_character_support: Vec<u32>,
    /// Residue classes `k mod q` carrying a non-zero control weight.
    pub control_character_support: Vec<u32>,
}

impl CandidateRow {
    pub fn split_label(&self) -> &'static str {
        match self.split {
            DataSplit::Explore => "search",
            DataSplit::Holdout => "holdout",
        }
    }

    pub fn to_json(&self) -> Json {
        let mut fields = vec![
            ("candidate_id", Json::String(self.candidate_id.clone())),
            ("config_sha256", Json::String(self.config_sha256.clone())),
            ("split", Json::String(self.split_label().to_string())),
            ("N", Json::Int(i64::from(self.n))),
            ("residue_mod_6", Json::Int(i64::from(self.residue_mod_6))),
            (
                "candidate_atom_count",
                Json::Int(self.candidate_count as i64),
            ),
            ("control_atom_count", Json::Int(self.control_count as i64)),
            ("candidate_mass", Json::Float(self.candidate_mass)),
            ("control_mass", Json::Float(self.control_mass)),
            (
                "candidate_signed_sum",
                Json::Float(self.candidate_signed_sum),
            ),
            ("control_signed_sum", Json::Float(self.control_signed_sum)),
            ("candidate_mean", Json::Float(self.candidate_mean)),
            ("control_mean", Json::Float(self.control_mean)),
            ("signed_difference", Json::Float(self.signed_difference)),
            ("threshold", Json::Float(self.threshold)),
            (
                "normalized_advantage",
                Json::Float(self.normalized_advantage),
            ),
            ("passes_threshold", Json::Bool(self.passes_threshold)),
            ("support_nonzero", Json::Bool(self.support_nonzero)),
            (
                "endpoint_stripped",
                Json::object(vec![
                    (
                        "endpoint_candidate_atoms_removed",
                        Json::Int(self.endpoint_candidate_atoms_removed as i64),
                    ),
                    (
                        "endpoint_control_atoms_removed",
                        Json::Int(self.endpoint_control_atoms_removed as i64),
                    ),
                    ("candidate_mass", Json::Float(self.stripped_candidate_mass)),
                    ("control_mass", Json::Float(self.stripped_control_mass)),
                    (
                        "candidate_signed_sum",
                        Json::Float(self.stripped_candidate_signed_sum),
                    ),
                    (
                        "control_signed_sum",
                        Json::Float(self.stripped_control_signed_sum),
                    ),
                    ("candidate_mean", Json::Float(self.stripped_candidate_mean)),
                    ("control_mean", Json::Float(self.stripped_control_mean)),
                    ("signed_difference", Json::Float(self.stripped_difference)),
                ]),
            ),
            ("injected_signal", Json::Float(self.injected_signal)),
            (
                "modulus_support_symmetry_ok",
                Json::Bool(self.modulus_support_symmetry_ok),
            ),
            (
                "candidate_character_support",
                Json::Array(
                    self.candidate_character_support
                        .iter()
                        .map(|class| Json::Int(i64::from(*class)))
                        .collect(),
                ),
            ),
            (
                "control_character_support",
                Json::Array(
                    self.control_character_support
                        .iter()
                        .map(|class| Json::Int(i64::from(*class)))
                        .collect(),
                ),
            ),
        ];
        if let Some(modulus) = self.character_modulus {
            fields.push(("character_modulus", Json::Int(i64::from(modulus))));
        }
        Json::object(fields)
    }
}

/// Evaluate one candidate at one `N` using real sieve tables.
pub fn evaluate_candidate_row(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    n: u32,
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<CandidateRow> {
    evaluate_row_modes(tables, spec, n, split, deadline, &[false])?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::Invalid("sign-mode evaluation returned no row".into()))
}

/// Evaluate the Liouville-reversal control of one candidate at one `N`.
///
/// The control repeats the full scan with every kernel sign negated
/// (`sign_rev = -sign`), keeping the candidate weight, the rough control and
/// `injected_signal` unchanged.  For production candidates (`injected_signal =
/// 0.0`) candidate and control means both negate, so the reversed signed
/// difference is exactly the negative of the normal signed difference; a
/// one-sided bias would break that identity.
pub fn evaluate_liouville_reversal_row(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    n: u32,
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<CandidateRow> {
    evaluate_row_modes(tables, spec, n, split, deadline, &[true])?
        .into_iter()
        .next()
        .ok_or_else(|| LabError::Invalid("sign-mode evaluation returned no row".into()))
}

/// Evaluate the normal row and the Liouville-reversal row in a single scan of
/// the sieve tables.  The two accumulators see identical weights and kernel
/// signs of opposite orientation, so the result is bit-identical to running
/// [`evaluate_candidate_row`] and [`evaluate_liouville_reversal_row`]
/// separately while touching every table entry only once.
pub fn evaluate_candidate_row_with_reversal(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    n: u32,
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<(CandidateRow, CandidateRow)> {
    let rows = evaluate_row_modes(tables, spec, n, split, deadline, &[false, true])?;
    match rows.as_slice() {
        [normal, reversal] => Ok((normal.clone(), reversal.clone())),
        _ => Err(LabError::Invalid(
            "paired evaluation must return exactly two rows".into(),
        )),
    }
}

/// Kernel-sign mode for [`evaluate_row_modes`]: `false` is the production
/// orientation, `true` negates every kernel sign (Liouville reversal).
fn evaluate_row_modes(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    n: u32,
    split: DataSplit,
    deadline: &Deadline,
    modes: &[bool],
) -> LabResult<Vec<CandidateRow>> {
    if modes.is_empty() {
        return Err(LabError::Invalid(
            "sign-mode evaluation requires at least one mode".into(),
        ));
    }
    spec.validate()?;
    if n < 100 || !n.is_multiple_of(2) {
        return Err(LabError::Invalid(format!(
            "bridge row requires even N >= 100, got {n}"
        )));
    }
    let limit = tables.limit();
    let shift = i64::from(spec.kernel.shift());
    // Any reflected target must stay inside the sieve table.
    if i64::from(n) + shift.max(0) > i64::from(limit) || i64::from(n) + shift < 1 {
        return Err(LabError::Invalid(format!(
            "bridge reflection target for N={n} shift={shift} exceeds sieve limit {limit}"
        )));
    }
    let z = spec.control.threshold_z(n);
    let mut accumulators: Vec<Accumulator> = modes.iter().map(|_| Accumulator::default()).collect();
    let character_modulus = character_support_modulus(spec.kernel);
    let mut support_audit = CharacterSupportAudit::new(character_modulus);
    match spec.kernel {
        Kernel::Reflection { kernel, .. } => {
            let mut ticks = 0usize;
            for k in (3..n).step_by(2) {
                ticks += 1;
                if ticks & 0x3fff == 0 {
                    deadline.check("bridge reflection evaluation")?;
                }
                let reflected = i64::from(n) + shift - i64::from(k);
                if reflected < 1 || reflected > i64::from(limit) {
                    continue;
                }
                let r = reflected as u32;
                let sign = reflection_sign(tables, kernel, r);
                let endpoint = r == 1 || r == n - 3;
                let candidate_weight = spec.weight.weight(tables, k);
                let control_weight = spec.control.weight(tables, k, z);
                if let Some(modulus) = character_modulus {
                    // #725 R6-1: align the character support of the
                    // candidate and its matched rough control.  Atoms with
                    // q | k or q | r are outside the character support on
                    // both sides and must not enter either mean.
                    if !in_character_support(k, r, modulus) {
                        continue;
                    }
                }
                support_audit.record(k, candidate_weight, control_weight);
                for (accumulator, reversed) in accumulators.iter_mut().zip(modes) {
                    accumulator.add(
                        candidate_weight,
                        control_weight,
                        if *reversed { -sign } else { sign },
                        endpoint,
                        spec.injected_signal,
                    );
                }
            }
        }
        Kernel::SmallFactorPseudo { cutoff } => {
            let mut ticks = 0usize;
            for k in (3..n).step_by(2) {
                ticks += 1;
                if ticks & 0x3fff == 0 {
                    deadline.check("bridge pseudo evaluation")?;
                }
                let reflected = i64::from(n) + shift - i64::from(k);
                if reflected < 1 || reflected > i64::from(limit) {
                    continue;
                }
                let sign = if tables.smallest_prime_factor(k) <= cutoff {
                    1.0
                } else {
                    -1.0
                };
                let endpoint = reflected == 1 || reflected == i64::from(n) - 3;
                let candidate_weight = spec.weight.weight(tables, k);
                let control_weight = spec.control.weight(tables, k, z);
                for (accumulator, reversed) in accumulators.iter_mut().zip(modes) {
                    accumulator.add(
                        candidate_weight,
                        control_weight,
                        if *reversed { -sign } else { sign },
                        endpoint,
                        spec.injected_signal,
                    );
                }
            }
        }
        Kernel::Bilinear {
            m_exp_num,
            m_exp_den,
            alpha,
            beta,
            ..
        } => {
            let lower = floor_pow_rational(u64::from(n), m_exp_num, m_exp_den)
                .max(2)
                .min(u64::from(n)) as u32;
            let upper = (n / 2).min(lower.saturating_mul(2));
            for m in lower..upper {
                deadline.check("bridge bilinear evaluation")?;
                let alpha_sign = match alpha {
                    BilinearAlpha::Mod3 => match m % 3 {
                        1 => 1i32,
                        2 => -1i32,
                        _ => 0i32,
                    },
                    BilinearAlpha::Liouville => i32::from(tables.lambda_at(m)),
                    BilinearAlpha::One => 1,
                };
                if alpha_sign == 0 {
                    continue;
                }
                let k_low = (n / (2 * m)).max(2);
                let k_high_signed = (i64::from(n) + shift - 3) / i64::from(m);
                if k_high_signed < i64::from(k_low) {
                    continue;
                }
                let k_high = k_high_signed.min(i64::from(n)) as u32;
                for k in k_low..=k_high {
                    let target = i64::from(n) + shift - i64::from(m) * i64::from(k);
                    if target < 3 || target > i64::from(limit) {
                        continue;
                    }
                    let r = target as u32;
                    if r.is_multiple_of(2) {
                        continue;
                    }
                    let beta_sign = match beta {
                        BilinearBeta::Liouville => i32::from(tables.lambda_at(k)),
                        BilinearBeta::One => 1,
                    };
                    let sign = f64::from(alpha_sign * beta_sign);
                    let endpoint = r == 1 || r == n - 3;
                    let candidate_weight = spec.weight.weight(tables, r);
                    let control_weight = spec.control.weight(tables, r, z);
                    for (accumulator, reversed) in accumulators.iter_mut().zip(modes) {
                        accumulator.add(
                            candidate_weight,
                            control_weight,
                            if *reversed { -sign } else { sign },
                            endpoint,
                            spec.injected_signal,
                        );
                    }
                }
            }
        }
    }
    Ok(accumulators
        .into_iter()
        .map(|accumulator| accumulator.into_row(n, split, spec, &support_audit))
        .collect())
}

fn evaluate_rows(
    tables: &Tables,
    spec: &NumericCandidateSpec,
    samples: &[u32],
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<Vec<CandidateRow>> {
    let mut rows = Vec::with_capacity(samples.len());
    for &n in samples {
        rows.push(evaluate_candidate_row(tables, spec, n, split, deadline)?);
    }
    Ok(rows)
}

fn max_positive_shift(specs: &[NumericCandidateSpec]) -> u32 {
    specs
        .iter()
        .map(|spec| spec.kernel.shift().max(0) as u32)
        .max()
        .unwrap_or(0)
}

fn prepare_specs(candidates: &[NumericCandidateSpec]) -> LabResult<Vec<NumericCandidateSpec>> {
    if candidates.is_empty() {
        return Err(LabError::Invalid(
            "bridged experiment requires at least one numeric candidate".into(),
        ));
    }
    let mut specs = candidates.to_vec();
    for spec in &specs {
        spec.validate()?;
    }
    let mut seen = BTreeSet::new();
    for spec in &specs {
        if !seen.insert(spec.id.clone()) {
            return Err(LabError::Invalid(format!(
                "duplicate numeric candidate id {}",
                spec.id
            )));
        }
    }
    if !specs.iter().any(|spec| spec.parity_blind()) {
        let mut control = default_small_prime_control();
        if seen.contains(&control.id) {
            control.id = format!("{}-diagnostic", control.id);
            control.validate()?;
        }
        specs.push(control);
    }
    Ok(specs)
}

#[derive(Clone, Debug)]
struct CandidateScore {
    search_score: f64,
    search_mean_difference: f64,
    search_pass_count: usize,
    search_sign_consistent: bool,
    eligible: bool,
    rank: usize,
}

fn score_search(rows: &[CandidateRow], parity_blind: bool) -> CandidateScore {
    let search_mean_difference = mean_of(
        &rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let search_score = mean_of(
        &rows
            .iter()
            .map(|row| row.normalized_advantage)
            .collect::<Vec<_>>(),
    );
    let search_pass_count = rows.iter().filter(|row| row.passes_threshold).count();
    let search_sign_consistent = rows.iter().all(|row| row.signed_difference > 0.0);
    let eligible = !parity_blind && rows.iter().all(|row| row.support_nonzero);
    CandidateScore {
        search_score,
        search_mean_difference,
        search_pass_count,
        search_sign_consistent,
        eligible,
        rank: 0,
    }
}

fn classify_holdout(
    search_mean_difference: f64,
    search_pass_count: usize,
    rows: &[CandidateRow],
) -> (&'static str, String) {
    let holdout_mean = mean_of(
        &rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let pass_count = rows.iter().filter(|row| row.passes_threshold).count();
    let stripped_mean = mean_of(
        &rows
            .iter()
            .map(|row| row.stripped_difference)
            .collect::<Vec<_>>(),
    );
    let all_support = rows.iter().all(|row| row.support_nonzero);
    let all_stripped_positive = rows.iter().all(|row| row.stripped_difference > 0.0);
    if all_support && pass_count == rows.len() && all_stripped_positive {
        (
            "candidate_positive",
            format!(
                "all {} frozen holdout rows clear the threshold in the candidate>control direction (mean difference {holdout_mean:.12}) and endpoint-stripped differences stay positive (mean {stripped_mean:.12})",
                rows.len()
            ),
        )
    } else if holdout_mean <= 0.0 || holdout_mean <= search_mean_difference {
        (
            "no_holdout_improvement",
            format!(
                "holdout mean difference {holdout_mean:.12} does not improve on the frozen search mean {search_mean_difference:.12} (holdout pass rows {pass_count}/{}, search pass rows {search_pass_count}/6, endpoint-stripped mean {stripped_mean:.12}, all stripped positive {all_stripped_positive}, all support nonzero {all_support})",
                rows.len()
            ),
        )
    } else {
        (
            "negative_finding",
            format!(
                "holdout mean difference {holdout_mean:.12} exceeds the frozen search mean {search_mean_difference:.12} but only {pass_count}/{} rows clear the threshold or endpoint stripping is not positive (stripped mean {stripped_mean:.12}, all stripped positive {all_stripped_positive}, all support nonzero {all_support})",
                rows.len()
            ),
        )
    }
}

fn residue_counts(samples: &[u32]) -> Json {
    let mut counts = [0i64; 3];
    for &n in samples {
        match n % 6 {
            0 => counts[0] += 1,
            2 => counts[1] += 1,
            4 => counts[2] += 1,
            _ => {}
        }
    }
    Json::object(vec![
        ("0", Json::Int(counts[0])),
        ("2", Json::Int(counts[1])),
        ("4", Json::Int(counts[2])),
    ])
}

fn mod6_strata(rows: &[CandidateRow]) -> Json {
    let mut entries: Vec<(String, Json)> = Vec::new();
    for residue in [0u32, 2, 4] {
        let group: Vec<&CandidateRow> = rows.iter().filter(|row| row.n % 6 == residue).collect();
        let count = group.len();
        let mean_difference = if count > 0 {
            group.iter().map(|row| row.signed_difference).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let mean_candidate = if count > 0 {
            group.iter().map(|row| row.candidate_mean).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let mean_control = if count > 0 {
            group.iter().map(|row| row.control_mean).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let mean_threshold = if count > 0 {
            group.iter().map(|row| row.threshold).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let mean_stripped = if count > 0 {
            group.iter().map(|row| row.stripped_difference).sum::<f64>() / count as f64
        } else {
            0.0
        };
        let pass_count = group.iter().filter(|row| row.passes_threshold).count();
        let positive_count = group
            .iter()
            .filter(|row| row.signed_difference > 0.0)
            .count();
        entries.push((
            residue.to_string(),
            Json::object(vec![
                ("count", Json::Int(count as i64)),
                ("mean_signed_difference", Json::Float(mean_difference)),
                ("mean_candidate_mean", Json::Float(mean_candidate)),
                ("mean_control_mean", Json::Float(mean_control)),
                ("mean_threshold", Json::Float(mean_threshold)),
                (
                    "mean_endpoint_stripped_difference",
                    Json::Float(mean_stripped),
                ),
                ("pass_count", Json::Int(pass_count as i64)),
                ("positive_count", Json::Int(positive_count as i64)),
                (
                    "samples",
                    Json::Array(
                        group
                            .iter()
                            .map(|row| Json::Int(i64::from(row.n)))
                            .collect(),
                    ),
                ),
            ]),
        ));
    }
    Json::Object(entries)
}

fn endpoint_diagnostics(rows: &[CandidateRow]) -> Json {
    Json::Array(
        rows.iter()
            .map(|row| {
                Json::object(vec![
                    ("N", Json::Int(i64::from(row.n))),
                    ("residue_mod_6", Json::Int(i64::from(row.residue_mod_6))),
                    (
                        "endpoint_candidate_atoms_removed",
                        Json::Int(row.endpoint_candidate_atoms_removed as i64),
                    ),
                    (
                        "endpoint_control_atoms_removed",
                        Json::Int(row.endpoint_control_atoms_removed as i64),
                    ),
                    ("full_candidate_mean", Json::Float(row.candidate_mean)),
                    ("full_control_mean", Json::Float(row.control_mean)),
                    ("full_difference", Json::Float(row.signed_difference)),
                    (
                        "endpoint_stripped_candidate_mean",
                        Json::Float(row.stripped_candidate_mean),
                    ),
                    (
                        "endpoint_stripped_control_mean",
                        Json::Float(row.stripped_control_mean),
                    ),
                    (
                        "endpoint_stripped_difference",
                        Json::Float(row.stripped_difference),
                    ),
                    (
                        "stripped_minus_full_difference",
                        Json::Float(row.stripped_difference - row.signed_difference),
                    ),
                ])
            })
            .collect(),
    )
}

fn row_list_json(rows: &[CandidateRow]) -> Json {
    Json::Array(rows.iter().map(CandidateRow::to_json).collect())
}

fn spec_summary_json(spec: &NumericCandidateSpec) -> Vec<(&'static str, Json)> {
    vec![
        ("id", Json::String(spec.id.clone())),
        (
            "operator_expression",
            Json::String(spec.operator_expression.clone()),
        ),
        (
            "weight",
            Json::String(spec.weight.operator_label().to_string()),
        ),
        ("control", spec.control.to_json()),
        ("kernel", spec.kernel.to_json()),
        ("injected_signal", Json::Float(spec.injected_signal)),
        ("parity_blind", Json::Bool(spec.parity_blind())),
        ("config_sha256", Json::String(spec.config_sha256())),
    ]
}

fn summarize_loop(loop_json: &Json) -> Json {
    let rounds = loop_json
        .get("rounds")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .map(|round| {
                    Json::object(vec![
                        ("round", round.get("round").cloned().unwrap_or(Json::Null)),
                        ("gate", round.get("gate").cloned().unwrap_or(Json::Null)),
                        (
                            "failure_constraints",
                            round
                                .get("failure_constraints")
                                .cloned()
                                .unwrap_or(Json::Null),
                        ),
                    ])
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Json::object(vec![
        (
            "target_name",
            loop_json.get("target_name").cloned().unwrap_or(Json::Null),
        ),
        (
            "final_status",
            loop_json.get("final_status").cloned().unwrap_or(Json::Null),
        ),
        ("rounds", Json::Array(rounds)),
    ])
}

/// Run the full two-stage bridged experiment with the production candidate set.
pub fn run_bridged_experiment(deadline: &Deadline) -> LabResult<Json> {
    let candidates = default_candidates();
    run_bridged_experiment_with_candidates(&candidates, deadline)
}

/// Run the two-stage experiment with an explicit candidate list.
///
/// A missing parity-blind control is appended automatically so every run
/// carries the small-prime false-discriminator diagnostic.
pub fn run_bridged_experiment_with_candidates(
    candidates: &[NumericCandidateSpec],
    deadline: &Deadline,
) -> LabResult<Json> {
    let specs = prepare_specs(candidates)?;
    let calibration_mode = specs.iter().any(|spec| spec.injected_signal != 0.0);

    // ---- search split (frozen before any holdout table exists) ----
    let search_limit = SEARCH_N
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(max_positive_shift(&specs));
    if search_limit > MAX_SUPPORTED_N {
        return Err(LabError::Invalid(format!(
            "search sieve limit {search_limit} exceeds {MAX_SUPPORTED_N}"
        )));
    }
    let search_tables = Tables::build(search_limit, deadline)?;
    let mut search_rows: Vec<Vec<CandidateRow>> = Vec::with_capacity(specs.len());
    for spec in &specs {
        search_rows.push(evaluate_rows(
            &search_tables,
            spec,
            &SEARCH_N,
            DataSplit::Explore,
            deadline,
        )?);
    }
    let mut scores: Vec<CandidateScore> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| score_search(&search_rows[index], spec.parity_blind()))
        .collect();

    let mut eligible_indices: Vec<usize> = scores
        .iter()
        .enumerate()
        .filter(|(_, score)| score.eligible)
        .map(|(index, _)| index)
        .collect();
    eligible_indices.sort_by(|&left, &right| {
        scores[right]
            .search_score
            .total_cmp(&scores[left].search_score)
            .then_with(|| {
                scores[right]
                    .search_pass_count
                    .cmp(&scores[left].search_pass_count)
            })
            .then_with(|| {
                scores[right]
                    .search_mean_difference
                    .total_cmp(&scores[left].search_mean_difference)
            })
            .then_with(|| specs[left].id.cmp(&specs[right].id))
    });
    if eligible_indices.is_empty() {
        return Err(LabError::Invalid(
            "no eligible (non parity-blind, nonzero-support) candidate in the search split".into(),
        ));
    }
    for (rank, &index) in eligible_indices.iter().enumerate() {
        scores[index].rank = rank + 1;
    }
    let winner_index = eligible_indices[0];
    let runner_up_index = eligible_indices.get(1).copied();
    let winner_config = specs[winner_index].config_sha256();
    // Freeze isolation through the existing holdout allow-list machinery.
    let frozen = FrozenHoldout::from_manifest(&format!("{winner_config}\n"))?;
    validate_split_config(DataSplit::Holdout, &winner_config, Some(&frozen))?;

    // ---- holdout split (winner digest is already frozen) ----
    let small_prime_index = specs
        .iter()
        .position(|spec| spec.parity_blind())
        .ok_or_else(|| LabError::Invalid("bridge requires a parity-blind control".into()))?;
    let mut holdout_specs: Vec<usize> = vec![winner_index, small_prime_index];
    if let Some(index) = runner_up_index {
        holdout_specs.push(index);
    }
    let holdout_specs: Vec<NumericCandidateSpec> =
        holdout_specs.iter().map(|&i| specs[i].clone()).collect();
    let holdout_limit = HOLDOUT_N
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(max_positive_shift(&holdout_specs));
    if holdout_limit > MAX_SUPPORTED_N {
        return Err(LabError::Invalid(format!(
            "holdout sieve limit {holdout_limit} exceeds {MAX_SUPPORTED_N}"
        )));
    }
    let holdout_tables = Tables::build(holdout_limit, deadline)?;
    let winner_holdout_rows = evaluate_rows(
        &holdout_tables,
        &holdout_specs[0],
        &HOLDOUT_N,
        DataSplit::Holdout,
        deadline,
    )?;
    let small_prime_holdout_rows = evaluate_rows(
        &holdout_tables,
        &holdout_specs[1],
        &HOLDOUT_N,
        DataSplit::Holdout,
        deadline,
    )?;
    let runner_up_holdout = match holdout_specs.get(2) {
        Some(spec) => Some((
            spec.clone(),
            evaluate_rows(
                &holdout_tables,
                spec,
                &HOLDOUT_N,
                DataSplit::Holdout,
                deadline,
            )?,
        )),
        None => None,
    };

    let winner_score = &scores[winner_index];
    let (verdict, verdict_reason) = classify_holdout(
        winner_score.search_mean_difference,
        winner_score.search_pass_count,
        &winner_holdout_rows,
    );
    let holdout_mean_difference = mean_of(
        &winner_holdout_rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let holdout_pass_count = winner_holdout_rows
        .iter()
        .filter(|row| row.passes_threshold)
        .count();
    let endpoint_stripped_mean_difference = mean_of(
        &winner_holdout_rows
            .iter()
            .map(|row| row.stripped_difference)
            .collect::<Vec<_>>(),
    );
    let all_endpoint_stripped_positive = winner_holdout_rows
        .iter()
        .all(|row| row.stripped_difference > 0.0);

    let small_prime_spec = &holdout_specs[1];
    let small_prime_verdict = if small_prime_spec.parity_blind() {
        "parity_blind"
    } else {
        "not_parity_blind"
    };
    let small_prime_mean_difference = mean_of(
        &small_prime_holdout_rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let small_prime_pass_count = small_prime_holdout_rows
        .iter()
        .filter(|row| row.passes_threshold)
        .count();

    // ---- write the holdout evaluation back into loop_runner ----
    let evidence = HoldoutGateEvidence {
        experiment: "B_bridged_probe_to_loop_runner".to_string(),
        winner_candidate_id: specs[winner_index].id.clone(),
        winner_config_sha256: winner_config.clone(),
        holdout_verdict: verdict.to_string(),
        holdout_rows: winner_holdout_rows.len(),
        holdout_pass_count,
        holdout_mean_difference,
        search_mean_difference: winner_score.search_mean_difference,
        endpoint_stripped_mean_difference,
        holdout_samples: HOLDOUT_N.to_vec(),
        small_prime_control_verdict: small_prime_verdict.to_string(),
        calibration_mode,
    };
    let mut loop_request = LoopRequest::reflection_default();
    loop_request.external_holdout = Some(evidence);
    let loop_report = run_loop(&loop_request)?;
    let loop_writeback = summarize_loop(&loop_report.to_json());

    // ---- assemble raw JSON (no null or not_evaluated fields) ----
    let ordered_indices: Vec<usize> = eligible_indices
        .iter()
        .copied()
        .chain(
            (0..specs.len())
                .filter(|index| scores[*index].rank == 0)
                .collect::<Vec<_>>(),
        )
        .collect();
    let ranking = Json::Array(
        ordered_indices
            .iter()
            .map(|&index| {
                let spec = &specs[index];
                let score = &scores[index];
                Json::object(vec![
                    ("id", Json::String(spec.id.clone())),
                    ("config_sha256", Json::String(spec.config_sha256())),
                    ("rank", Json::Int(score.rank as i64)),
                    ("eligible", Json::Bool(score.eligible)),
                    ("parity_blind", Json::Bool(spec.parity_blind())),
                    ("search_score", Json::Float(score.search_score)),
                    (
                        "search_mean_difference",
                        Json::Float(score.search_mean_difference),
                    ),
                    (
                        "search_pass_count",
                        Json::Int(score.search_pass_count as i64),
                    ),
                    (
                        "search_sign_consistent",
                        Json::Bool(score.search_sign_consistent),
                    ),
                ])
            })
            .collect(),
    );
    let candidate_entries = Json::Array(
        ordered_indices
            .iter()
            .map(|&index| {
                let spec = &specs[index];
                let score = &scores[index];
                let mut entries = spec_summary_json(spec);
                entries.extend(vec![
                    ("eligible", Json::Bool(score.eligible)),
                    ("rank", Json::Int(score.rank as i64)),
                    ("search_score", Json::Float(score.search_score)),
                    (
                        "search_mean_difference",
                        Json::Float(score.search_mean_difference),
                    ),
                    (
                        "search_pass_count",
                        Json::Int(score.search_pass_count as i64),
                    ),
                    (
                        "search_sign_consistent",
                        Json::Bool(score.search_sign_consistent),
                    ),
                    ("rows", row_list_json(&search_rows[index])),
                ]);
                Json::object(entries)
            })
            .collect(),
    );
    let winner_json = Json::object(vec![
        ("id", Json::String(specs[winner_index].id.clone())),
        ("config_sha256", Json::String(winner_config.clone())),
        ("selection_rank", Json::Int(1)),
        ("search_score", Json::Float(winner_score.search_score)),
        (
            "search_mean_difference",
            Json::Float(winner_score.search_mean_difference),
        ),
        (
            "search_pass_count",
            Json::Int(winner_score.search_pass_count as i64),
        ),
        ("frozen_config_sha256", Json::String(winner_config.clone())),
    ]);
    let search_json = Json::object(vec![
        (
            "samples",
            Json::Array(SEARCH_N.iter().map(|n| Json::Int(i64::from(*n))).collect()),
        ),
        (
            "scales",
            Json::Array(vec![Json::Int(10_000), Json::Int(100_000)]),
        ),
        ("residue_coverage", residue_counts(&SEARCH_N)),
        ("candidate_count", Json::Int(specs.len() as i64)),
        ("selection_rule", Json::String(SELECTION_RULE.to_string())),
        ("ranking", ranking),
        ("winner", winner_json),
        ("candidates", candidate_entries),
        ("mod6_strata", mod6_strata(&search_rows[winner_index])),
    ]);

    let runner_up_json = match &runner_up_holdout {
        Some((spec, rows)) => Json::object(vec![
            ("available", Json::Bool(true)),
            ("id", Json::String(spec.id.clone())),
            ("config_sha256", Json::String(spec.config_sha256())),
            (
                "mean_difference",
                Json::Float(mean_of(
                    &rows
                        .iter()
                        .map(|row| row.signed_difference)
                        .collect::<Vec<_>>(),
                )),
            ),
            (
                "pass_count",
                Json::Int(rows.iter().filter(|row| row.passes_threshold).count() as i64),
            ),
            ("rows", row_list_json(rows)),
        ]),
        None => Json::object(vec![("available", Json::Bool(false))]),
    };
    let holdout_json = Json::object(vec![
        (
            "samples",
            Json::Array(
                HOLDOUT_N
                    .iter()
                    .map(|n| Json::Int(i64::from(*n)))
                    .collect(),
            ),
        ),
        (
            "scales",
            Json::Array(vec![
                Json::Int(500_000),
                Json::Int(1_000_000),
                Json::Int(5_000_000),
            ]),
        ),
        ("residue_coverage", residue_counts(&HOLDOUT_N)),
        (
            "explicit_zero_residue_samples",
            Json::Array(
                EXPLICIT_ZERO_RESIDUE_SAMPLES
                    .iter()
                    .map(|n| Json::Int(i64::from(*n)))
                    .collect(),
            ),
        ),
        ("holdout_used_for_tuning", Json::Bool(false)),
        ("frozen_before_holdout", Json::Bool(true)),
        ("frozen_config_sha256", Json::String(winner_config.clone())),
        (
            "winner",
            Json::object(vec![
                ("id", Json::String(specs[winner_index].id.clone())),
                ("config_sha256", Json::String(winner_config.clone())),
                ("search_score", Json::Float(winner_score.search_score)),
                (
                    "search_mean_difference",
                    Json::Float(winner_score.search_mean_difference),
                ),
                (
                    "search_pass_count",
                    Json::Int(winner_score.search_pass_count as i64),
                ),
            ]),
        ),
        ("verdict", Json::String(verdict.to_string())),
        ("verdict_reason", Json::String(verdict_reason)),
        ("holdout_verdict_rule", Json::String(HOLDOUT_VERDICT_RULE.to_string())),
        ("threshold_rule", Json::String(THRESHOLD_RULE.to_string())),
        (
            "holdout_row_count",
            Json::Int(winner_holdout_rows.len() as i64),
        ),
        (
            "holdout_pass_count",
            Json::Int(holdout_pass_count as i64),
        ),
        (
            "holdout_mean_difference",
            Json::Float(holdout_mean_difference),
        ),
        (
            "endpoint_stripped_mean_difference",
            Json::Float(endpoint_stripped_mean_difference),
        ),
        (
            "all_endpoint_stripped_positive",
            Json::Bool(all_endpoint_stripped_positive),
        ),
        ("rows", row_list_json(&winner_holdout_rows)),
        ("endpoint_diagnostics", endpoint_diagnostics(&winner_holdout_rows)),
        ("mod6_strata", mod6_strata(&winner_holdout_rows)),
        (
            "small_prime_control",
            Json::object(vec![
                ("id", Json::String(small_prime_spec.id.clone())),
                (
                    "config_sha256",
                    Json::String(small_prime_spec.config_sha256()),
                ),
                ("verdict", Json::String(small_prime_verdict.to_string())),
                (
                    "mean_difference",
                    Json::Float(small_prime_mean_difference),
                ),
                (
                    "pass_count",
                    Json::Int(small_prime_pass_count as i64),
                ),
                ("rows", row_list_json(&small_prime_holdout_rows)),
            ]),
        ),
        ("runner_up", runner_up_json),
        (
            "calibration",
            Json::object(vec![
                ("calibration_mode", Json::Bool(calibration_mode)),
                (
                    "winner_injected_signal",
                    Json::Float(specs[winner_index].injected_signal),
                ),
                ("rule", Json::String("injected_signal is a calibration-only additive bias on the candidate kernel; production candidates all have 0.0 and calibration runs are marked calibration_mode=true".to_string())),
            ]),
        ),
    ]);

    let mut raw = Json::object(vec![
        ("schema_version", Json::Int(1)),
        (
            "experiment",
            Json::String("B_bridged_probe_to_loop_runner".to_string()),
        ),
        (
            "engine_source_sha256",
            Json::String(engine_source_sha256()),
        ),
        ("status", Json::String("complete".to_string())),
        ("calibration_mode", Json::Bool(calibration_mode)),
        ("threshold_rule", Json::String(THRESHOLD_RULE.to_string())),
        ("raw_number_policy", Json::String("every numeric field is a finite real produced by the scans above; zero-mass means are reported as 0.0 with explicit support flags; no null or not_evaluated placeholders".to_string())),
        ("search", search_json),
        ("holdout", holdout_json),
        ("loop_writeback", loop_writeback),
    ]);
    let canonical = canonical_view(&raw);
    let canonical_text = canonical.to_compact_sorted_string() + "\n";
    let canonical_sha256 = sha256_hex(canonical_text.as_bytes());
    raw.set("canonical_sha256", Json::String(canonical_sha256.clone()));
    Ok(raw)
}

fn round_fixed(value: f64, decimals: i32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let factor = 10f64.powi(decimals);
    if !factor.is_finite() || value.abs() >= 1e15 {
        return if value == 0.0 { 0.0 } else { value };
    }
    let rounded = (value * factor).round() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn round_floats(value: &Json) -> Json {
    match value {
        Json::Null => Json::Null,
        Json::Bool(flag) => Json::Bool(*flag),
        Json::Int(number) => Json::Int(*number),
        Json::Float(number) => Json::Float(round_fixed(*number, 9)),
        Json::String(text) => Json::String(text.clone()),
        Json::Array(items) => Json::Array(items.iter().map(round_floats).collect()),
        Json::Object(entries) => Json::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), round_floats(item)))
                .collect(),
        ),
    }
}

fn canonical_view(raw: &Json) -> Json {
    let mut copy = raw.clone();
    if copy.as_object().is_some() {
        copy.remove_key("canonical_sha256");
    }
    round_floats(&copy)
}

fn tag_row(row: &Json, role: &str) -> Json {
    let mut copy = row.clone();
    copy.set("role", Json::String(role.to_string()));
    copy
}

fn collect_row_lines(raw: &Json) -> LabResult<Vec<Json>> {
    let mut lines = Vec::new();
    let search_candidates = raw
        .get("search")
        .and_then(|search| search.get("candidates"))
        .and_then(Json::as_array)
        .ok_or_else(|| LabError::Invalid("raw experiment lacks search.candidates".into()))?;
    for candidate in search_candidates {
        let rows = candidate
            .get("rows")
            .and_then(Json::as_array)
            .ok_or_else(|| LabError::Invalid("search candidate lacks rows".into()))?;
        for row in rows {
            lines.push(tag_row(row, "search_candidate"));
        }
    }
    let holdout = raw
        .get("holdout")
        .ok_or_else(|| LabError::Invalid("raw experiment lacks holdout".into()))?;
    let push_rows = |section: &Json, role: &str, lines: &mut Vec<Json>| -> LabResult<()> {
        let rows = section
            .get("rows")
            .and_then(Json::as_array)
            .ok_or_else(|| LabError::Invalid(format!("{role} section lacks rows")))?;
        for row in rows {
            lines.push(tag_row(row, role));
        }
        Ok(())
    };
    push_rows(holdout, "holdout_winner", &mut lines)?;
    let small_prime = holdout.get("small_prime_control").ok_or_else(|| {
        LabError::Invalid("raw experiment lacks holdout.small_prime_control".into())
    })?;
    push_rows(small_prime, "small_prime_control", &mut lines)?;
    if let Some(runner_up) = holdout.get("runner_up") {
        if runner_up.get("available").and_then(Json::as_bool) == Some(true) {
            let rows = runner_up
                .get("rows")
                .and_then(Json::as_array)
                .ok_or_else(|| LabError::Invalid("runner_up lacks rows".into()))?;
            for row in rows {
                lines.push(tag_row(row, "runner_up"));
            }
        }
    }
    Ok(lines)
}

/// Deterministic text artifacts derived from one raw experiment JSON.
#[derive(Clone, Debug)]
pub struct ExperimentArtifacts {
    pub raw_json: String,
    pub canonical_json: String,
    pub rows_jsonl: String,
    pub hashes_txt: String,
    pub canonical_sha256: String,
}

/// Render the four experiment-B artifacts.  The canonical hash is the SHA-256
/// of the exact canonical JSON file bytes (compact sorted keys, floats rounded
/// to 9 decimals so cross-platform `ln` last-ulp differences cannot change it).
pub fn experiment_artifacts(raw: &Json, prefix: &str) -> LabResult<ExperimentArtifacts> {
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(LabError::Invalid(
            "artifact prefix must be non-empty ASCII alphanumeric, '_' or '-'".into(),
        ));
    }
    let recorded = raw
        .get("canonical_sha256")
        .and_then(Json::as_str)
        .ok_or_else(|| LabError::Invalid("raw experiment lacks canonical_sha256".into()))?;
    if !is_sha256_hex(recorded) {
        return Err(LabError::Invalid(
            "raw experiment canonical_sha256 is not 64 lowercase hex characters".into(),
        ));
    }
    let canonical = canonical_view(raw);
    let canonical_text = canonical.to_compact_sorted_string() + "\n";
    let canonical_sha256 = sha256_hex(canonical_text.as_bytes());
    if canonical_sha256 != recorded {
        return Err(LabError::Invalid(
            "raw experiment canonical_sha256 does not match its canonical view".into(),
        ));
    }
    let raw_json = raw.to_pretty_sorted_string() + "\n";
    let rows = collect_row_lines(raw)?;
    let mut rows_jsonl = String::new();
    for row in &rows {
        rows_jsonl.push_str(&row.to_compact_sorted_string());
        rows_jsonl.push('\n');
    }
    let raw_sha256 = sha256_hex(raw_json.as_bytes());
    let rows_sha256 = sha256_hex(rows_jsonl.as_bytes());
    let hashes_txt = format!(
        "# SHA-256 of the exact file bytes (newline-terminated)\n{raw_sha256}  {prefix}_raw.json\n{canonical_sha256}  {prefix}_canonical.json\n{rows_sha256}  {prefix}_rows.jsonl\ncanonical_sha256={canonical_sha256}\n"
    );
    Ok(ExperimentArtifacts {
        raw_json,
        canonical_json: canonical_text,
        rows_jsonl,
        hashes_txt,
        canonical_sha256,
    })
}

/// Write the four artifacts into `out_dir` and return their paths.
pub fn write_experiment_artifacts(
    raw: &Json,
    out_dir: &Path,
    prefix: &str,
) -> LabResult<(ExperimentArtifacts, Vec<std::path::PathBuf>)> {
    let artifacts = experiment_artifacts(raw, prefix)?;
    std::fs::create_dir_all(out_dir)?;
    let raw_path = out_dir.join(format!("{prefix}_raw.json"));
    let canonical_path = out_dir.join(format!("{prefix}_canonical.json"));
    let rows_path = out_dir.join(format!("{prefix}_rows.jsonl"));
    let hashes_path = out_dir.join(format!("{prefix}_hashes.txt"));
    std::fs::write(&raw_path, &artifacts.raw_json)?;
    std::fs::write(&canonical_path, &artifacts.canonical_json)?;
    std::fs::write(&rows_path, &artifacts.rows_jsonl)?;
    std::fs::write(&hashes_path, &artifacts.hashes_txt)?;
    Ok((
        artifacts,
        vec![raw_path, canonical_path, rows_path, hashes_path],
    ))
}

/// Deterministic canonical view used by the v1.2 reports: removes the recorded
/// digest and real timings, rounds floats to nine decimals so cross-platform
/// `ln` last-ulp differences cannot change the bytes.
pub fn canonical_report_view(raw: &Json) -> Json {
    let mut copy = raw.clone();
    if copy.as_object().is_some() {
        copy.remove_key("canonical_sha256");
        copy.remove_key("timings");
    }
    round_floats(&copy)
}

/// SHA-256 of the exact bytes of a canonical report file (compact sorted keys
/// plus a trailing newline).
pub fn canonical_report_sha256(canonical: &Json) -> String {
    sha256_hex((canonical.to_compact_sorted_string() + "\n").as_bytes())
}

/// Deterministic text artifacts for a v1.2 report (raw JSON, canonical JSON,
/// raw row JSONL and SHA-256 manifest).
#[derive(Clone, Debug)]
pub struct JsonArtifacts {
    pub raw_json: String,
    pub canonical_json: String,
    pub rows_jsonl: String,
    pub hashes_txt: String,
    pub canonical_sha256: String,
}

/// Render and write the four v1.2 artifacts into `out_dir`.
///
/// `canonical` must be the deterministic view of `raw` produced by
/// [`canonical_report_view`]; `raw` must carry the matching `canonical_sha256`
/// field.  Any mismatch fails closed before a single file is written.
pub fn write_json_artifacts(
    raw: &Json,
    canonical: &Json,
    rows_jsonl: &str,
    out_dir: &Path,
    prefix: &str,
) -> LabResult<(JsonArtifacts, Vec<std::path::PathBuf>)> {
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(LabError::Invalid(
            "artifact prefix must be non-empty ASCII alphanumeric, '_' or '-'".into(),
        ));
    }
    let recorded = raw
        .get("canonical_sha256")
        .and_then(Json::as_str)
        .ok_or_else(|| LabError::Invalid("raw report lacks canonical_sha256".into()))?;
    if !is_sha256_hex(recorded) {
        return Err(LabError::Invalid(
            "raw report canonical_sha256 is not 64 lowercase hex characters".into(),
        ));
    }
    let canonical_text = canonical.to_compact_sorted_string() + "\n";
    let canonical_sha256 = sha256_hex(canonical_text.as_bytes());
    if canonical_sha256 != recorded {
        return Err(LabError::Invalid(
            "raw report canonical_sha256 does not match its canonical view".into(),
        ));
    }
    let raw_json = raw.to_pretty_sorted_string() + "\n";
    let raw_sha256 = sha256_hex(raw_json.as_bytes());
    let rows_sha256 = sha256_hex(rows_jsonl.as_bytes());
    let hashes_txt = format!(
        "# SHA-256 of the exact file bytes (newline-terminated)\n{raw_sha256}  {prefix}_raw.json\n{canonical_sha256}  {prefix}_canonical.json\n{rows_sha256}  {prefix}_rows.jsonl\ncanonical_sha256={canonical_sha256}\n"
    );
    let artifacts = JsonArtifacts {
        raw_json: raw_json.clone(),
        canonical_json: canonical_text.clone(),
        rows_jsonl: rows_jsonl.to_string(),
        hashes_txt: hashes_txt.clone(),
        canonical_sha256,
    };
    std::fs::create_dir_all(out_dir)?;
    let raw_path = out_dir.join(format!("{prefix}_raw.json"));
    let canonical_path = out_dir.join(format!("{prefix}_canonical.json"));
    let rows_path = out_dir.join(format!("{prefix}_rows.jsonl"));
    let hashes_path = out_dir.join(format!("{prefix}_hashes.txt"));
    std::fs::write(&raw_path, &raw_json)?;
    std::fs::write(&canonical_path, &canonical_text)?;
    std::fs::write(&rows_path, rows_jsonl)?;
    std::fs::write(&hashes_path, &hashes_txt)?;
    Ok((
        artifacts,
        vec![raw_path, canonical_path, rows_path, hashes_path],
    ))
}

// ---------------------------------------------------------------------------
// Experiment C (#725 Round 5): dynamic-grammar candidate grid, frozen
// six-point holdout with Liouville-reversal / endpoint / small-prime controls
// and one large-scale champion check.
// ---------------------------------------------------------------------------

/// Experiment C engine version.  1.2.1 (#725 R6-1) aligns the candidate and
/// rough-control character supports modulo the reflection kernel conductor.
pub const EXPERIMENT_C_ENGINE_VERSION: &str = "1.2.1";
/// Stage 1 search split (mod 6 fully covered, two scales).
pub const EXPERIMENT_C_SEARCH_N: [u32; 6] = [10_000, 10_002, 10_004, 100_000, 100_002, 100_004];
/// Stage 2 blind holdout split (mod 6 fully covered, two scales).
pub const EXPERIMENT_C_HOLDOUT_N: [u32; 6] = [
    5_000_000, 5_000_002, 5_000_004, 10_000_000, 10_000_002, 10_000_004,
];
/// The single large-scale check for the Top-1 champion.
pub const EXPERIMENT_C_LARGE_N: u32 = 50_000_000;
pub const EXPERIMENT_C_TOP_K: usize = 10;
pub const EXPERIMENT_C_MIN_UNIQUE_CANDIDATES: usize = 500;
pub const EXPERIMENT_C_GRAMMAR_MAPPING: &str = "kernels are read off the six v1.1 dynamic constructors: DirichletTwist(modulus in {3,4,5,8}, char_index in {0,1}) yields Character(modulus) reflection kernels with shift 2*char_index (8); TrilinearSlice denominator triples {(2,2,2),(2,3,2),(2,2,3)} yield Liouville/Mobius reflection kernels (parity of u_den+v_den chooses the kernel and parity of w_den chooses shift 0 or 2; 3); BilinearSlice exponents u_exp over 16 reduced fractions in [1/4,1/2] crossed with v selectors {1/2,2/3,3/4} yield bilinear kernels alpha/beta in {(mod3,liouville),(liouville,liouville),(liouville,one)} with m_exp = u_exp (48); RamanujanWeight(modulus in {3,5,7,11}) yields the small-prime decoy cutoffs (4). SmoothWeight degrees 1..=4 select the four weight profiles and the threshold grid {3/20,1/4,1/8} (from the TruncMuPower/Ramanujan parameter domains) selects the rough control, giving 12 weight/control templates. The candidate grid is the 12 x 63 product (756 raw structures), deduplicated by the (weight, control, kernel, injected_signal) structure key and identified by a structure SHA-256";
pub const EXPERIMENT_C_SELECTION_RULE: &str = "frozen before holdout: one slot of Top-K is reserved for the best small-prime (parity-blind) decoy; among eligible non-parity-blind candidates with nonzero support on all six search rows, rank-1 is champion and rank-2 is runner-up; the best eligible candidates from families not yet represented are then added as cross-family representatives; the remaining eligible slots are filled by search rank; the decoy is appended last; all selected config_sha256 are frozen (FrozenHoldout) before any holdout table exists";
pub const EXPERIMENT_C_HOLDOUT_VERDICT_RULE: &str = "candidate_positive iff the candidate is not parity-blind, every one of the six frozen holdout rows clears the threshold, its endpoint-stripped difference is positive and its Liouville-reversed difference is negative (all controls pass); the parity-blind decoy is always reported as parity_blind; otherwise no_holdout_improvement when the holdout mean difference is <= 0 or <= the frozen search mean difference, else negative_finding; large_scale_confirmed additionally requires the champion's single large-N row to pass the same controls";

/// Configuration of one Experiment C run.  `full(seed)` is the specification
/// used by the CLI; the fields are public so tests can run a reduced grid
/// without weakening any assertion about the full-scale run.
#[derive(Clone, Debug)]
pub struct ExperimentCConfig {
    pub seed: u64,
    pub search_n: Vec<u32>,
    pub holdout_n: Vec<u32>,
    pub large_n: Option<u32>,
    pub top_k: usize,
    pub min_unique_candidates: usize,
}

impl ExperimentCConfig {
    pub fn full(seed: u64) -> Self {
        Self {
            seed,
            search_n: EXPERIMENT_C_SEARCH_N.to_vec(),
            holdout_n: EXPERIMENT_C_HOLDOUT_N.to_vec(),
            large_n: Some(EXPERIMENT_C_LARGE_N),
            top_k: EXPERIMENT_C_TOP_K,
            min_unique_candidates: EXPERIMENT_C_MIN_UNIQUE_CANDIDATES,
        }
    }

    pub fn validate(&self) -> LabResult<()> {
        if self.search_n.is_empty() || self.holdout_n.is_empty() {
            return Err(LabError::Invalid(
                "Experiment C requires non-empty search and holdout sample lists".into(),
            ));
        }
        for (label, samples) in [("search", &self.search_n), ("holdout", &self.holdout_n)] {
            for &n in samples {
                if n < 100 || !n.is_multiple_of(2) || n > MAX_SUPPORTED_N {
                    return Err(LabError::Invalid(format!(
                        "Experiment C {label} sample N={n} must be even, >= 100 and <= {MAX_SUPPORTED_N}"
                    )));
                }
            }
        }
        if let Some(large_n) = self.large_n {
            if large_n < 100 || !large_n.is_multiple_of(2) || large_n > MAX_SUPPORTED_N {
                return Err(LabError::Invalid(format!(
                    "Experiment C large-N sample {large_n} must be even, >= 100 and <= {MAX_SUPPORTED_N}"
                )));
            }
        }
        if self.top_k < 2 {
            return Err(LabError::Invalid(
                "Experiment C requires Top-K >= 2 (champion + runner-up)".into(),
            ));
        }
        if self.top_k > 64 {
            return Err(LabError::Invalid(
                "Experiment C Top-K is capped at 64".into(),
            ));
        }
        if self.min_unique_candidates == 0 {
            return Err(LabError::Invalid(
                "Experiment C min_unique_candidates must be positive".into(),
            ));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("seed", Json::String(self.seed.to_string())),
            (
                "search_n",
                Json::Array(
                    self.search_n
                        .iter()
                        .map(|n| Json::Int(i64::from(*n)))
                        .collect(),
                ),
            ),
            (
                "holdout_n",
                Json::Array(
                    self.holdout_n
                        .iter()
                        .map(|n| Json::Int(i64::from(*n)))
                        .collect(),
                ),
            ),
            (
                "large_n",
                self.large_n
                    .map(|n| Json::Int(i64::from(n)))
                    .unwrap_or(Json::Null),
            ),
            ("top_k", Json::Int(self.top_k as i64)),
            (
                "min_unique_candidates",
                Json::Int(self.min_unique_candidates as i64),
            ),
        ])
    }
}

/// One grammar-derived numeric kernel with its constructor provenance.
struct GrammarKernel {
    kernel: Kernel,
    family: &'static str,
    origin_operator_kind: &'static str,
    origin_parameters: Json,
}

fn grammar_kernels() -> Vec<GrammarKernel> {
    let mut kernels = Vec::new();
    // DirichletTwist -> character reflection kernels.
    for modulus in [3u32, 4, 5, 8] {
        for char_index in [0u32, 1] {
            let shift = (2 * char_index) as i32;
            kernels.push(GrammarKernel {
                kernel: Kernel::Reflection {
                    kernel: ReflectionKernel::Character(modulus),
                    shift,
                },
                family: "reflection_character",
                origin_operator_kind: "DirichletTwist",
                origin_parameters: Json::object(vec![
                    ("modulus", Json::Int(i64::from(modulus))),
                    ("char_index", Json::Int(i64::from(char_index))),
                    ("twist_shift", Json::Int(i64::from(shift))),
                ]),
            });
        }
    }
    // TrilinearSlice -> Liouville/Mobius reflection kernels.
    for (u_den, v_den, w_den) in [(2u32, 2u32, 2u32), (2, 3, 2), (2, 2, 3)] {
        let reflection = if (u_den + v_den) % 2 == 0 {
            ReflectionKernel::Liouville
        } else {
            ReflectionKernel::Mobius
        };
        let shift = if w_den % 2 == 0 { 0 } else { 2 };
        let family = match reflection {
            ReflectionKernel::Liouville => "reflection_liouville",
            ReflectionKernel::Mobius => "reflection_mobius",
            ReflectionKernel::Character(_) => "reflection_character",
        };
        kernels.push(GrammarKernel {
            kernel: Kernel::Reflection {
                kernel: reflection,
                shift,
            },
            family,
            origin_operator_kind: "TrilinearSlice",
            origin_parameters: Json::object(vec![
                ("u_den", Json::Int(i64::from(u_den))),
                ("v_den", Json::Int(i64::from(v_den))),
                ("w_den", Json::Int(i64::from(w_den))),
                ("shift", Json::Int(i64::from(shift))),
            ]),
        });
    }
    // BilinearSlice -> bilinear kernels with 16 reduced m-exp fractions.
    let fractions: [(u32, u32); 16] = [
        (1, 4),
        (2, 7),
        (3, 10),
        (5, 16),
        (1, 3),
        (5, 14),
        (3, 8),
        (2, 5),
        (5, 12),
        (7, 16),
        (4, 9),
        (3, 7),
        (7, 15),
        (11, 23),
        (9, 20),
        (1, 2),
    ];
    let selectors: [(u32, u32, BilinearAlpha, BilinearBeta, &'static str); 3] = [
        (
            1,
            2,
            BilinearAlpha::Mod3,
            BilinearBeta::Liouville,
            "bilinear_mod3_liouville",
        ),
        (
            2,
            3,
            BilinearAlpha::Liouville,
            BilinearBeta::Liouville,
            "bilinear_liouville_liouville",
        ),
        (
            3,
            4,
            BilinearAlpha::Liouville,
            BilinearBeta::One,
            "bilinear_liouville_one",
        ),
    ];
    for (num, den) in fractions {
        for (v_num, v_den, alpha, beta, family) in selectors {
            kernels.push(GrammarKernel {
                kernel: Kernel::Bilinear {
                    shift: 0,
                    m_exp_num: num,
                    m_exp_den: den,
                    alpha,
                    beta,
                },
                family,
                origin_operator_kind: "BilinearSlice",
                origin_parameters: Json::object(vec![
                    ("u_exp", Json::String(format!("{num}/{den}"))),
                    ("v_exp", Json::String(format!("{v_num}/{v_den}"))),
                ]),
            });
        }
    }
    // RamanujanWeight -> small-prime decoy cutoffs.
    for cutoff in [3u32, 5, 7, 11] {
        kernels.push(GrammarKernel {
            kernel: Kernel::SmallFactorPseudo { cutoff },
            family: "small_prime_pseudo",
            origin_operator_kind: "RamanujanWeight",
            origin_parameters: Json::object(vec![
                ("modulus", Json::Int(i64::from(cutoff))),
                ("cutoff", Json::Int(i64::from(cutoff))),
            ]),
        });
    }
    kernels
}

struct WeightControlTemplate {
    weight: WeightProfile,
    control: ControlProfile,
    label: String,
}

fn weight_control_templates() -> Vec<WeightControlTemplate> {
    // SmoothWeight degrees 1..=4 select the four weight profiles.
    let weights = [
        WeightProfile::PrimeLog,
        WeightProfile::PrimeLogPlusComposite,
        WeightProfile::LiouvilleComposite,
        WeightProfile::OddUnit,
    ];
    // Threshold grid read off the TruncMuPower/Ramanujan parameter domains.
    let thresholds = [(3u32, 20u32), (1, 4), (1, 8)];
    let mut templates = Vec::new();
    for (weight_index, weight) in weights.iter().enumerate() {
        for (num, den) in thresholds {
            let control = match weight {
                WeightProfile::OddUnit => ControlProfile::RoughOddUnit {
                    delta_num: num,
                    delta_den: den,
                },
                _ => ControlProfile::RoughLiouvilleComposite {
                    delta_num: num,
                    delta_den: den,
                },
            };
            templates.push(WeightControlTemplate {
                weight: *weight,
                control,
                label: format!(
                    "smooth_weight(degree={}) x threshold={num}/{den}",
                    weight_index + 1
                ),
            });
        }
    }
    templates
}

/// Metadata of one Experiment C candidate (the numeric spec itself is a
/// [`NumericCandidateSpec`]).
#[derive(Clone, Debug)]
pub struct ExperimentCCandidateMeta {
    pub candidate_id: String,
    pub family: String,
    pub origin_operator_kind: String,
    pub origin_parameters: Json,
    pub weight_control_template: String,
    pub structure_sha256: String,
}

/// Deduplicated Experiment C candidate pool.
#[derive(Clone, Debug)]
pub struct ExperimentCCandidateSet {
    pub raw_generated: usize,
    pub unique: usize,
    pub duplicates: usize,
    pub kernel_count: usize,
    pub weight_control_template_count: usize,
    pub families: Vec<(String, usize)>,
    pub specs: Vec<NumericCandidateSpec>,
    pub metas: Vec<ExperimentCCandidateMeta>,
}

/// Generate the Experiment C candidate grid from the six dynamic constructors
/// and deduplicate by structure.  The function is deterministic.
pub fn generate_experiment_c_candidates() -> LabResult<ExperimentCCandidateSet> {
    let kernels = grammar_kernels();
    let templates = weight_control_templates();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut specs: Vec<NumericCandidateSpec> = Vec::new();
    let mut metas: Vec<ExperimentCCandidateMeta> = Vec::new();
    let mut family_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut raw_generated = 0usize;
    let mut duplicates = 0usize;
    for template in &templates {
        for kernel in &kernels {
            raw_generated += 1;
            let structure = Json::object(vec![
                (
                    "weight",
                    Json::String(template.weight.operator_label().to_string()),
                ),
                ("control", template.control.to_json()),
                ("kernel", kernel.kernel.to_json()),
                ("injected_signal", Json::Float(0.0)),
            ]);
            let structure_key = structure.to_compact_sorted_string();
            let structure_sha256 = sha256_hex(structure_key.as_bytes());
            if !seen.insert(structure_sha256.clone()) {
                duplicates += 1;
                continue;
            }
            let candidate_id = format!("expc-{}", &structure_sha256[..16]);
            let spec = NumericCandidateSpec::new(
                &candidate_id,
                template.weight,
                template.control,
                kernel.kernel,
            );
            spec.validate()?;
            *family_counts.entry(kernel.family.to_string()).or_insert(0) += 1;
            metas.push(ExperimentCCandidateMeta {
                candidate_id,
                family: kernel.family.to_string(),
                origin_operator_kind: kernel.origin_operator_kind.to_string(),
                origin_parameters: kernel.origin_parameters.clone(),
                weight_control_template: template.label.clone(),
                structure_sha256,
            });
            specs.push(spec);
        }
    }
    let unique = specs.len();
    if unique != metas.len() {
        return Err(LabError::Invalid(
            "Experiment C candidate metadata drifted from the spec list".into(),
        ));
    }
    Ok(ExperimentCCandidateSet {
        raw_generated,
        unique,
        duplicates,
        kernel_count: kernels.len(),
        weight_control_template_count: templates.len(),
        families: family_counts.into_iter().collect(),
        specs,
        metas,
    })
}

fn experiment_c_compare_scores(
    scores: &[CandidateScore],
    specs: &[NumericCandidateSpec],
    left: usize,
    right: usize,
) -> std::cmp::Ordering {
    scores[right]
        .search_score
        .total_cmp(&scores[left].search_score)
        .then_with(|| {
            scores[right]
                .search_pass_count
                .cmp(&scores[left].search_pass_count)
        })
        .then_with(|| {
            scores[right]
                .search_mean_difference
                .total_cmp(&scores[left].search_mean_difference)
        })
        .then_with(|| specs[left].id.cmp(&specs[right].id))
}

fn experiment_c_row_with_controls(
    normal: &CandidateRow,
    reversal: &CandidateRow,
    role: &str,
) -> Json {
    let controls_pass = normal.passes_threshold
        && normal.stripped_difference > 0.0
        && reversal.signed_difference < 0.0
        && normal.support_nonzero;
    let mut row = normal.to_json();
    row.set("role", Json::String(role.to_string()));
    row.set(
        "liouville_reversal_signed_difference",
        Json::Float(reversal.signed_difference),
    );
    row.set(
        "liouville_reversal_candidate_mean",
        Json::Float(reversal.candidate_mean),
    );
    row.set(
        "liouville_reversal_control_mean",
        Json::Float(reversal.control_mean),
    );
    row.set(
        "liouville_reversal_negative",
        Json::Bool(reversal.signed_difference < 0.0),
    );
    row.set("all_controls_pass", Json::Bool(controls_pass));
    row
}

/// Raw JSON plus the exact JSONL row bytes produced by one Experiment C run.
#[derive(Clone, Debug)]
pub struct ExperimentCArtifacts {
    pub raw: Json,
    pub rows_jsonl: String,
}

fn string_array(values: &[String]) -> Json {
    Json::Array(
        values
            .iter()
            .map(|value| Json::String(value.clone()))
            .collect(),
    )
}

fn int_array(values: &[u32]) -> Json {
    Json::Array(
        values
            .iter()
            .map(|value| Json::Int(i64::from(*value)))
            .collect(),
    )
}

fn family_frequencies(families: &[(String, usize)]) -> Json {
    Json::Array(
        families
            .iter()
            .map(|(family, count)| {
                Json::object(vec![
                    ("family", Json::String(family.clone())),
                    ("candidates", Json::Int(*count as i64)),
                ])
            })
            .collect(),
    )
}

/// Run the real Experiment C: generate the dynamic-grammar candidate grid,
/// score every candidate on the six search points, freeze the Top-K
/// `config_sha256` digests, then evaluate the blind holdout points with full
/// controls and the single large-scale champion check.
pub fn run_experiment_c(
    config: &ExperimentCConfig,
    deadline: &Deadline,
) -> LabResult<ExperimentCArtifacts> {
    config.validate()?;
    let overall_start = std::time::Instant::now();

    // ---- CEGIS v1.2 + six-representation audit ----
    let cegis_start = std::time::Instant::now();
    let cegis = crate::cegis_v12::run_cegis_v12(config.seed)?;
    let dual_limit = cegis.high_priority_candidates.len().min(8);
    let dual_audits = if dual_limit == 0 {
        Vec::new()
    } else {
        crate::dual_rep::evaluate_cegis_high_priority(&cegis, dual_limit)?
    };
    let cegis_digests = crate::cegis_v12::barrier_breaking_digest(&cegis)?;
    let mut cegis_json = crate::cegis_v12::cegis_summary_json(&cegis);
    cegis_json.set(
        "barrier_breaking_fingerprint_digests",
        string_array(&cegis_digests),
    );
    cegis_json.set(
        "high_priority_dual_rep_audit",
        Json::Array(dual_audits.iter().map(|audit| audit.to_json()).collect()),
    );
    cegis_json.set(
        "dual_rep_pairing_count",
        Json::Int(crate::dual_rep::CEGIS_REPRESENTATION_PAIR_COUNT as i64),
    );
    cegis_json.set("dual_rep_note", Json::String(
        "every high-priority CEGIS candidate is scored under all 15 unordered pairs of the six representations; the integer strong Goldbach migration audit forces the R2 circuit breaker and reports the exact three missing theorems".to_string(),
    ));
    let cegis_ms = cegis_start.elapsed().as_secs_f64() * 1000.0;

    // ---- candidate generation ----
    let generation_start = std::time::Instant::now();
    let candidate_set = generate_experiment_c_candidates()?;
    if candidate_set.unique < config.min_unique_candidates {
        return Err(LabError::Invalid(format!(
            "Experiment C generated {} unique candidates, below the required minimum {}",
            candidate_set.unique, config.min_unique_candidates
        )));
    }
    let specs = &candidate_set.specs;
    let metas = &candidate_set.metas;
    let candidate_generation_ms = generation_start.elapsed().as_secs_f64() * 1000.0;

    // ---- Stage 1: search split, every candidate scored and ranked ----
    let stage1_start = std::time::Instant::now();
    let search_limit = config
        .search_n
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(max_positive_shift(specs));
    if search_limit > MAX_SUPPORTED_N {
        return Err(LabError::Invalid(format!(
            "Experiment C search sieve limit {search_limit} exceeds {MAX_SUPPORTED_N}"
        )));
    }
    let mut search_rows: Vec<Vec<CandidateRow>> = Vec::with_capacity(specs.len());
    let mut scores: Vec<CandidateScore> = Vec::with_capacity(specs.len());
    {
        let search_tables = Tables::build(search_limit, deadline)?;
        for spec in specs {
            let rows = evaluate_rows(
                &search_tables,
                spec,
                &config.search_n,
                DataSplit::Explore,
                deadline,
            )?;
            scores.push(score_search(&rows, spec.parity_blind()));
            search_rows.push(rows);
        }
    }
    let stage1_ms = stage1_start.elapsed().as_secs_f64() * 1000.0;
    let mut ranked_eligible: Vec<usize> = (0..specs.len())
        .filter(|&index| scores[index].eligible)
        .collect();
    ranked_eligible
        .sort_by(|&left, &right| experiment_c_compare_scores(&scores, specs, left, right));
    if ranked_eligible.len() < 2 {
        return Err(LabError::Invalid(
            "Experiment C needs at least two eligible candidates for champion and runner-up".into(),
        ));
    }
    for (rank, &index) in ranked_eligible.iter().enumerate() {
        scores[index].rank = rank + 1;
    }
    let mut ineligible: Vec<usize> = (0..specs.len())
        .filter(|&index| !scores[index].eligible)
        .collect();
    ineligible.sort_by(|&left, &right| experiment_c_compare_scores(&scores, specs, left, right));
    let ordered: Vec<usize> = ranked_eligible
        .iter()
        .copied()
        .chain(ineligible.iter().copied())
        .collect();

    // ---- Top-K selection (frozen before any holdout table exists) ----
    let mut pseudo_indices: Vec<usize> = (0..specs.len())
        .filter(|&index| specs[index].parity_blind())
        .collect();
    pseudo_indices
        .sort_by(|&left, &right| experiment_c_compare_scores(&scores, specs, left, right));
    let decoy_index = pseudo_indices.first().copied();
    let eligible_slots = config
        .top_k
        .saturating_sub(usize::from(decoy_index.is_some()));
    if eligible_slots == 0 {
        return Err(LabError::Invalid(
            "Experiment C Top-K leaves no slot for eligible candidates".into(),
        ));
    }
    let mut selected: Vec<(usize, String)> = Vec::new();
    let mut selected_families: BTreeSet<String> = BTreeSet::new();
    for (slot, role) in [(0usize, "champion"), (1usize, "runner_up")] {
        if slot < eligible_slots {
            if let Some(&index) = ranked_eligible.get(slot) {
                selected.push((index, role.to_string()));
                selected_families.insert(metas[index].family.clone());
            }
        }
    }
    for &index in ranked_eligible.iter().skip(2) {
        if selected.len() >= eligible_slots {
            break;
        }
        let family = &metas[index].family;
        if !selected_families.contains(family) {
            selected.push((index, format!("cross_family_{family}")));
            selected_families.insert(family.clone());
        }
    }
    for &index in &ranked_eligible {
        if selected.len() >= eligible_slots {
            break;
        }
        if !selected.iter().any(|(existing, _)| *existing == index) {
            selected.push((index, "rank_fill".to_string()));
        }
    }
    if let Some(index) = decoy_index {
        if selected.len() < config.top_k {
            selected.push((index, "small_prime_decoy".to_string()));
        }
    }
    let selected_configs: Vec<String> = selected
        .iter()
        .map(|&(index, _)| specs[index].config_sha256())
        .collect();
    let mut manifest = String::new();
    for digest in &selected_configs {
        manifest.push_str(digest);
        manifest.push('\n');
    }
    let frozen = FrozenHoldout::from_manifest(&manifest)?;
    for digest in &selected_configs {
        validate_split_config(DataSplit::Holdout, digest, Some(&frozen))?;
    }
    let selected_specs: Vec<NumericCandidateSpec> = selected
        .iter()
        .map(|&(index, _)| specs[index].clone())
        .collect();

    // ---- Stage 2: blind holdout with Liouville-reversal + endpoint + small-prime controls ----
    let stage2_start = std::time::Instant::now();
    let holdout_limit = config
        .holdout_n
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(max_positive_shift(&selected_specs));
    if holdout_limit > MAX_SUPPORTED_N {
        return Err(LabError::Invalid(format!(
            "Experiment C holdout sieve limit {holdout_limit} exceeds {MAX_SUPPORTED_N}"
        )));
    }
    let mut holdout_entries: Vec<Json> = Vec::new();
    let mut holdout_jsonl_rows: Vec<Json> = Vec::new();
    let mut holdout_support_diagnostics: Vec<Json> = Vec::new();
    let mut small_prime_control_json = Json::object(vec![("available", Json::Bool(false))]);
    let mut total_holdout_rows = 0usize;
    let mut total_holdout_pass_rows = 0usize;
    let mut total_holdout_controls_rows = 0usize;
    let mut positive_candidates: Vec<String> = Vec::new();
    {
        let holdout_tables = Tables::build(holdout_limit, deadline)?;
        for (slot, &(index, ref role)) in selected.iter().enumerate() {
            let spec = &specs[index];
            let search_mean = scores[index].search_mean_difference;
            let search_pass_count = scores[index].search_pass_count;
            let mut rows_json: Vec<Json> = Vec::new();
            let mut differences: Vec<f64> = Vec::new();
            let mut stripped_differences: Vec<f64> = Vec::new();
            let mut reversal_differences: Vec<f64> = Vec::new();
            let mut pass_count = 0usize;
            let mut controls_count = 0usize;
            let mut all_stripped_positive = true;
            let mut all_reversal_negative = true;
            let mut all_support = true;
            for &n in &config.holdout_n {
                let (normal, reversal) = evaluate_candidate_row_with_reversal(
                    &holdout_tables,
                    spec,
                    n,
                    DataSplit::Holdout,
                    deadline,
                )?;
                let row =
                    experiment_c_row_with_controls(&normal, &reversal, &format!("holdout_{role}"));
                if normal.passes_threshold {
                    pass_count += 1;
                }
                if normal.passes_threshold
                    && normal.stripped_difference > 0.0
                    && reversal.signed_difference < 0.0
                    && normal.support_nonzero
                {
                    controls_count += 1;
                }
                all_stripped_positive &= normal.stripped_difference > 0.0;
                all_reversal_negative &= reversal.signed_difference < 0.0;
                all_support &= normal.support_nonzero;
                differences.push(normal.signed_difference);
                stripped_differences.push(normal.stripped_difference);
                reversal_differences.push(reversal.signed_difference);
                rows_json.push(row.clone());
                holdout_jsonl_rows.push(row);
            }
            let row_count = config.holdout_n.len();
            let all_controls_pass = controls_count == row_count && row_count > 0;
            let mean_difference = mean_of(&differences);
            let stripped_mean = mean_of(&stripped_differences);
            let reversal_mean = mean_of(&reversal_differences);
            let verdict = if spec.parity_blind() {
                "parity_blind"
            } else if all_controls_pass {
                "candidate_positive"
            } else if mean_difference <= 0.0 || mean_difference <= search_mean {
                "no_holdout_improvement"
            } else {
                "negative_finding"
            };
            let verdict_reason = format!(
                "holdout mean difference {mean_difference:.12} vs frozen search mean {search_mean:.12}; threshold pass rows {pass_count}/{row_count}, all-controls rows {controls_count}/{row_count} (endpoint-stripped mean {stripped_mean:.12}, all stripped positive {all_stripped_positive}, Liouville-reversal mean {reversal_mean:.12}, all reversal negative {all_reversal_negative}, all support nonzero {all_support})"
            );
            if verdict == "candidate_positive" {
                positive_candidates.push(spec.id.clone());
            }
            total_holdout_rows += row_count;
            total_holdout_pass_rows += pass_count;
            total_holdout_controls_rows += controls_count;
            // #725 R6-1: character-support alignment audit for this candidate.
            let symmetric_rows = rows_json
                .iter()
                .filter(|row| {
                    row.get("modulus_support_symmetry_ok")
                        .and_then(Json::as_bool)
                        == Some(true)
                })
                .count();
            let symmetry_ok = symmetric_rows == row_count && row_count > 0;
            let character_modulus = character_support_modulus(spec.kernel);
            let row_support = rows_json
                .iter()
                .map(|row| {
                    Json::object(vec![
                        ("N", row.get("N").cloned().unwrap_or(Json::Null)),
                        (
                            "character_modulus",
                            row.get("character_modulus").cloned().unwrap_or(Json::Null),
                        ),
                        (
                            "candidate_character_support",
                            row.get("candidate_character_support")
                                .cloned()
                                .unwrap_or(Json::Null),
                        ),
                        (
                            "control_character_support",
                            row.get("control_character_support")
                                .cloned()
                                .unwrap_or(Json::Null),
                        ),
                        (
                            "modulus_support_symmetry_ok",
                            Json::Bool(
                                row.get("modulus_support_symmetry_ok")
                                    .and_then(Json::as_bool)
                                    == Some(true),
                            ),
                        ),
                    ])
                })
                .collect::<Vec<_>>();
            holdout_support_diagnostics.push(Json::object(vec![
                ("slot", Json::Int(slot as i64 + 1)),
                ("id", Json::String(spec.id.clone())),
                ("family", Json::String(metas[index].family.clone())),
                (
                    "character_modulus",
                    character_modulus
                        .map(|modulus| Json::Int(i64::from(modulus)))
                        .unwrap_or(Json::Null),
                ),
                ("rows", Json::Int(row_count as i64)),
                ("symmetric_rows", Json::Int(symmetric_rows as i64)),
                ("modulus_support_symmetry_ok", Json::Bool(symmetry_ok)),
                ("row_support", Json::Array(row_support)),
            ]));
            let mut entry = Json::object(vec![
                ("slot", Json::Int(slot as i64 + 1)),
                ("role", Json::String(role.to_string())),
                ("id", Json::String(spec.id.clone())),
                ("family", Json::String(metas[index].family.clone())),
                (
                    "config_sha256",
                    Json::String(selected_configs[slot].clone()),
                ),
                ("parity_blind", Json::Bool(spec.parity_blind())),
                ("verdict", Json::String(verdict.to_string())),
                ("verdict_reason", Json::String(verdict_reason)),
                ("search_mean_difference", Json::Float(search_mean)),
                ("search_pass_count", Json::Int(search_pass_count as i64)),
                ("search_score", Json::Float(scores[index].search_score)),
                ("holdout_mean_difference", Json::Float(mean_difference)),
                ("holdout_pass_count", Json::Int(pass_count as i64)),
                (
                    "endpoint_stripped_mean_difference",
                    Json::Float(stripped_mean),
                ),
                (
                    "all_endpoint_stripped_positive",
                    Json::Bool(all_stripped_positive),
                ),
                (
                    "liouville_reversal_mean_difference",
                    Json::Float(reversal_mean),
                ),
                (
                    "all_liouville_reversal_negative",
                    Json::Bool(all_reversal_negative),
                ),
                ("all_controls_pass", Json::Bool(all_controls_pass)),
                ("modulus_support_symmetry_ok", Json::Bool(symmetry_ok)),
                ("rows", Json::Array(rows_json.clone())),
            ]);
            if role.as_str() == "small_prime_decoy" {
                small_prime_control_json = Json::object(vec![
                    ("available", Json::Bool(true)),
                    ("id", Json::String(spec.id.clone())),
                    (
                        "config_sha256",
                        Json::String(selected_configs[slot].clone()),
                    ),
                    ("verdict", Json::String("parity_blind".to_string())),
                    ("mean_difference", Json::Float(mean_difference)),
                    ("pass_count", Json::Int(pass_count as i64)),
                    ("rows", Json::Array(rows_json.clone())),
                ]);
                entry.set("small_prime_control", Json::Bool(true));
            }
            holdout_entries.push(entry);
        }
        // Fallback: a fixed small-prime control if the selected pool had no
        // parity-blind decoy.
        if small_prime_control_json
            .get("available")
            .and_then(Json::as_bool)
            != Some(true)
        {
            let control = default_small_prime_control();
            let rows = evaluate_rows(
                &holdout_tables,
                &control,
                &config.holdout_n,
                DataSplit::Holdout,
                deadline,
            )?;
            let mean_difference = mean_of(
                &rows
                    .iter()
                    .map(|row| row.signed_difference)
                    .collect::<Vec<_>>(),
            );
            let pass_count = rows.iter().filter(|row| row.passes_threshold).count();
            small_prime_control_json = Json::object(vec![
                ("available", Json::Bool(true)),
                ("id", Json::String(control.id.clone())),
                ("config_sha256", Json::String(control.config_sha256())),
                ("verdict", Json::String("parity_blind".to_string())),
                ("mean_difference", Json::Float(mean_difference)),
                ("pass_count", Json::Int(pass_count as i64)),
                ("rows", row_list_json(&rows)),
            ]);
        }
    }
    let stage2_ms = stage2_start.elapsed().as_secs_f64() * 1000.0;

    // ---- single large-scale champion check ----
    let large_start = std::time::Instant::now();
    let mut large_scale_all_controls = false;
    let mut large_scale_evaluated = false;
    let mut large_scale_limit = 0u32;
    let mut large_scale_symmetry_ok = true;
    let mut large_scale_character = false;
    let mut large_scale_json = Json::object(vec![("evaluated", Json::Bool(false))]);
    if let (Some(large_n), Some(&(champion_index, _))) = (config.large_n, selected.first()) {
        let spec = &specs[champion_index];
        let limit = large_n.saturating_add(max_positive_shift(std::slice::from_ref(spec)));
        if limit > MAX_SUPPORTED_N {
            return Err(LabError::Invalid(format!(
                "Experiment C large-scale sieve limit {limit} exceeds {MAX_SUPPORTED_N}"
            )));
        }
        large_scale_limit = limit;
        let large_tables = Tables::build(limit, deadline)?;
        let (normal, reversal) = evaluate_candidate_row_with_reversal(
            &large_tables,
            spec,
            large_n,
            DataSplit::Holdout,
            deadline,
        )?;
        let row = experiment_c_row_with_controls(&normal, &reversal, "holdout_large_scale");
        let controls_pass = normal.passes_threshold
            && normal.stripped_difference > 0.0
            && reversal.signed_difference < 0.0
            && normal.support_nonzero;
        large_scale_evaluated = true;
        large_scale_all_controls = controls_pass;
        large_scale_symmetry_ok = normal.modulus_support_symmetry_ok;
        large_scale_character = normal.character_modulus.is_some();
        let verdict = if spec.parity_blind() {
            "parity_blind"
        } else if controls_pass {
            "candidate_positive"
        } else if normal.signed_difference <= 0.0 {
            "no_holdout_improvement"
        } else {
            "negative_finding"
        };
        large_scale_json = Json::object(vec![
            ("evaluated", Json::Bool(true)),
            ("id", Json::String(spec.id.clone())),
            ("role", Json::String("champion".to_string())),
            ("config_sha256", Json::String(spec.config_sha256())),
            ("N", Json::Int(i64::from(large_n))),
            ("residue_mod_6", Json::Int(i64::from(large_n % 6))),
            ("verdict", Json::String(verdict.to_string())),
            ("all_controls_pass", Json::Bool(controls_pass)),
            (
                "modulus_support_symmetry_ok",
                Json::Bool(normal.modulus_support_symmetry_ok),
            ),
            ("signed_difference", Json::Float(normal.signed_difference)),
            (
                "endpoint_stripped_difference",
                Json::Float(normal.stripped_difference),
            ),
            (
                "liouville_reversal_signed_difference",
                Json::Float(reversal.signed_difference),
            ),
            ("row", row.clone()),
        ]);
        holdout_jsonl_rows.push(row);
    }
    let large_ms = large_start.elapsed().as_secs_f64() * 1000.0;

    // ---- assemble raw JSON ----
    let champion_index = selected[0].0;
    let champion_config = &selected_configs[0];
    let large_scale_confirmed = positive_candidates.contains(&specs[champion_index].id)
        && large_scale_evaluated
        && large_scale_all_controls;
    let selection_role = |index: usize| -> String {
        selected
            .iter()
            .find(|(selected_index, _)| *selected_index == index)
            .map(|(_, role)| role.to_string())
            .unwrap_or_default()
    };
    let selected_bools: BTreeSet<usize> = selected.iter().map(|(index, _)| *index).collect();
    let ranking_json = Json::Array(
        ordered
            .iter()
            .map(|&index| {
                let spec = &specs[index];
                let score = &scores[index];
                Json::object(vec![
                    ("id", Json::String(spec.id.clone())),
                    ("config_sha256", Json::String(spec.config_sha256())),
                    ("family", Json::String(metas[index].family.clone())),
                    ("rank", Json::Int(score.rank as i64)),
                    ("eligible", Json::Bool(score.eligible)),
                    ("parity_blind", Json::Bool(spec.parity_blind())),
                    ("search_score", Json::Float(score.search_score)),
                    (
                        "search_mean_difference",
                        Json::Float(score.search_mean_difference),
                    ),
                    (
                        "search_pass_count",
                        Json::Int(score.search_pass_count as i64),
                    ),
                    (
                        "search_sign_consistent",
                        Json::Bool(score.search_sign_consistent),
                    ),
                    (
                        "selected_for_holdout",
                        Json::Bool(selected_bools.contains(&index)),
                    ),
                    ("holdout_role", Json::String(selection_role(index))),
                ])
            })
            .collect(),
    );
    let search_candidates_json = Json::Array(
        ordered
            .iter()
            .map(|&index| {
                let spec = &specs[index];
                let meta = &metas[index];
                let score = &scores[index];
                Json::object(vec![
                    ("id", Json::String(spec.id.clone())),
                    ("config_sha256", Json::String(spec.config_sha256())),
                    ("family", Json::String(meta.family.clone())),
                    (
                        "origin_operator_kind",
                        Json::String(meta.origin_operator_kind.clone()),
                    ),
                    ("origin_parameters", meta.origin_parameters.clone()),
                    (
                        "weight_control_template",
                        Json::String(meta.weight_control_template.clone()),
                    ),
                    (
                        "weight",
                        Json::String(spec.weight.operator_label().to_string()),
                    ),
                    ("control", spec.control.to_json()),
                    ("kernel", spec.kernel.to_json()),
                    ("parity_blind", Json::Bool(spec.parity_blind())),
                    ("injected_signal", Json::Float(spec.injected_signal)),
                    ("eligible", Json::Bool(score.eligible)),
                    ("rank", Json::Int(score.rank as i64)),
                    ("search_score", Json::Float(score.search_score)),
                    (
                        "search_mean_difference",
                        Json::Float(score.search_mean_difference),
                    ),
                    (
                        "search_pass_count",
                        Json::Int(score.search_pass_count as i64),
                    ),
                    (
                        "search_sign_consistent",
                        Json::Bool(score.search_sign_consistent),
                    ),
                    ("rows", row_list_json(&search_rows[index])),
                ])
            })
            .collect(),
    );
    let frozen_entries_json = Json::Array(
        selected
            .iter()
            .enumerate()
            .map(|(slot, &(index, ref role))| {
                let spec = &specs[index];
                Json::object(vec![
                    ("slot", Json::Int(slot as i64 + 1)),
                    ("role", Json::String(role.to_string())),
                    ("id", Json::String(spec.id.clone())),
                    ("family", Json::String(metas[index].family.clone())),
                    (
                        "config_sha256",
                        Json::String(selected_configs[slot].clone()),
                    ),
                    ("parity_blind", Json::Bool(spec.parity_blind())),
                ])
            })
            .collect(),
    );
    let search_json = Json::object(vec![
        ("samples", int_array(&config.search_n)),
        (
            "scales",
            Json::Array(
                config
                    .search_n
                    .iter()
                    .copied()
                    .max()
                    .map(|n| vec![Json::Int(i64::from(n))])
                    .unwrap_or_default(),
            ),
        ),
        ("residue_coverage", residue_counts(&config.search_n)),
        ("candidate_count", Json::Int(specs.len() as i64)),
        ("eligible_count", Json::Int(ranked_eligible.len() as i64)),
        (
            "selection_rule",
            Json::String(EXPERIMENT_C_SELECTION_RULE.to_string()),
        ),
        ("threshold_rule", Json::String(THRESHOLD_RULE.to_string())),
        ("ranking", ranking_json),
        ("candidates", search_candidates_json),
        (
            "winner",
            Json::object(vec![
                ("id", Json::String(specs[champion_index].id.clone())),
                ("config_sha256", Json::String(champion_config.clone())),
                ("selection_rank", Json::Int(1)),
                ("family", Json::String(metas[champion_index].family.clone())),
                (
                    "search_score",
                    Json::Float(scores[champion_index].search_score),
                ),
                (
                    "search_mean_difference",
                    Json::Float(scores[champion_index].search_mean_difference),
                ),
                (
                    "search_pass_count",
                    Json::Int(scores[champion_index].search_pass_count as i64),
                ),
                (
                    "frozen_config_sha256",
                    Json::String(champion_config.clone()),
                ),
            ]),
        ),
        ("mod6_strata", mod6_strata(&search_rows[champion_index])),
    ]);
    let frozen_json = Json::object(vec![
        ("top_k_requested", Json::Int(config.top_k as i64)),
        ("top_k_selected", Json::Int(selected.len() as i64)),
        ("frozen_before_holdout", Json::Bool(true)),
        ("holdout_used_for_tuning", Json::Bool(false)),
        ("entries", frozen_entries_json),
        ("frozen_config_sha256", string_array(&selected_configs)),
        (
            "frozen_manifest_sha256",
            Json::String(sha256_hex(manifest.as_bytes())),
        ),
    ]);
    // ---- character-support diagnostics (#725 R6-1) ----
    let mut rows_checked = 0usize;
    let mut rows_symmetric = 0usize;
    let mut character_rows_checked = 0usize;
    let mut character_rows_symmetric = 0usize;
    for row in search_rows.iter().flatten() {
        rows_checked += 1;
        if row.modulus_support_symmetry_ok {
            rows_symmetric += 1;
        }
        if row.character_modulus.is_some() {
            character_rows_checked += 1;
            if row.modulus_support_symmetry_ok {
                character_rows_symmetric += 1;
            }
        }
    }
    for entry in &holdout_entries {
        if let Some(rows) = entry.get("rows").and_then(Json::as_array) {
            for row in rows {
                rows_checked += 1;
                let ok = row
                    .get("modulus_support_symmetry_ok")
                    .and_then(Json::as_bool)
                    == Some(true);
                if ok {
                    rows_symmetric += 1;
                }
                if row
                    .get("character_modulus")
                    .and_then(Json::as_i64)
                    .is_some()
                {
                    character_rows_checked += 1;
                    if ok {
                        character_rows_symmetric += 1;
                    }
                }
            }
        }
    }
    if large_scale_evaluated {
        rows_checked += 1;
        if large_scale_symmetry_ok {
            rows_symmetric += 1;
        }
        if large_scale_character {
            character_rows_checked += 1;
            if large_scale_symmetry_ok {
                character_rows_symmetric += 1;
            }
        }
    }
    let diagnostics_json = Json::object(vec![
        (
            "modulus_support_symmetry_ok",
            Json::Bool(rows_checked == rows_symmetric),
        ),
        (
            "character_support_policy",
            Json::String(CHARACTER_SUPPORT_POLICY.to_string()),
        ),
        ("rows_checked", Json::Int(rows_checked as i64)),
        ("rows_symmetric", Json::Int(rows_symmetric as i64)),
        (
            "character_rows_checked",
            Json::Int(character_rows_checked as i64),
        ),
        (
            "character_rows_symmetric",
            Json::Int(character_rows_symmetric as i64),
        ),
        (
            "holdout_candidates",
            Json::Array(holdout_support_diagnostics),
        ),
    ]);
    let holdout_json = Json::object(vec![
        ("samples", int_array(&config.holdout_n)),
        (
            "scales",
            Json::Array(
                config
                    .holdout_n
                    .iter()
                    .copied()
                    .max()
                    .map(|n| vec![Json::Int(i64::from(n))])
                    .unwrap_or_default(),
            ),
        ),
        ("residue_coverage", residue_counts(&config.holdout_n)),
        ("holdout_used_for_tuning", Json::Bool(false)),
        ("frozen_before_holdout", Json::Bool(true)),
        ("threshold_rule", Json::String(THRESHOLD_RULE.to_string())),
        (
            "holdout_verdict_rule",
            Json::String(EXPERIMENT_C_HOLDOUT_VERDICT_RULE.to_string()),
        ),
        ("top_k", Json::Array(holdout_entries)),
        ("small_prime_control", small_prime_control_json),
        ("diagnostics", diagnostics_json.clone()),
        (
            "control_note",
            Json::String(
                "every holdout row carries the frozen threshold test, endpoint stripping (r = 1 and r = N-3 removed) and a full Liouville-reversal rescan (kernel sign negated); the parity-blind small-prime decoy is never eligible for a positive verdict"
                    .to_string(),
            ),
        ),
        (
            "positive_candidates",
            string_array(&positive_candidates),
        ),
    ]);
    let funnel_json = Json::object(vec![
        (
            "candidates_generated_raw",
            Json::Int(candidate_set.raw_generated as i64),
        ),
        ("candidates_unique", Json::Int(candidate_set.unique as i64)),
        (
            "candidates_eligible",
            Json::Int(ranked_eligible.len() as i64),
        ),
        ("candidates_scored_stage1", Json::Int(specs.len() as i64)),
        (
            "search_rows_evaluated",
            Json::Int((specs.len() * config.search_n.len()) as i64),
        ),
        ("top_k_frozen", Json::Int(selected.len() as i64)),
        (
            "holdout_rows_evaluated",
            Json::Int(total_holdout_rows as i64),
        ),
        (
            "holdout_rows_passing_threshold",
            Json::Int(total_holdout_pass_rows as i64),
        ),
        (
            "holdout_rows_all_controls_pass",
            Json::Int(total_holdout_controls_rows as i64),
        ),
        (
            "holdout_positive_candidates",
            Json::Int(positive_candidates.len() as i64),
        ),
        ("large_scale_evaluated", Json::Bool(large_scale_evaluated)),
        (
            "large_scale_all_controls_pass",
            Json::Bool(large_scale_all_controls),
        ),
        ("large_scale_confirmed", Json::Bool(large_scale_confirmed)),
        (
            "min_unique_candidates",
            Json::Int(config.min_unique_candidates as i64),
        ),
    ]);
    let generation_json = Json::object(vec![
        (
            "raw_generated",
            Json::Int(candidate_set.raw_generated as i64),
        ),
        ("unique", Json::Int(candidate_set.unique as i64)),
        ("duplicates", Json::Int(candidate_set.duplicates as i64)),
        ("kernels", Json::Int(candidate_set.kernel_count as i64)),
        (
            "weight_control_templates",
            Json::Int(candidate_set.weight_control_template_count as i64),
        ),
        (
            "families",
            family_frequencies(&candidate_set.families),
        ),
        (
            "grammar_mapping",
            Json::String(EXPERIMENT_C_GRAMMAR_MAPPING.to_string()),
        ),
        (
            "dedup_rule",
            Json::String(
                "deduplicate by SHA-256 of the compact sorted (weight, control, kernel, injected_signal) structure key; the candidate id is expc-<first 16 hex>"
                    .to_string(),
            ),
        ),
    ]);
    let timings_json = Json::object(vec![
        ("cegis_ms", Json::Float(cegis_ms)),
        (
            "candidate_generation_ms",
            Json::Float(candidate_generation_ms),
        ),
        ("stage1_search_ms", Json::Float(stage1_ms)),
        ("stage2_holdout_ms", Json::Float(stage2_ms)),
        ("large_scale_ms", Json::Float(large_ms)),
        (
            "total_ms",
            Json::Float(overall_start.elapsed().as_secs_f64() * 1000.0),
        ),
        ("search_sieve_limit", Json::Int(i64::from(search_limit))),
        ("holdout_sieve_limit", Json::Int(i64::from(holdout_limit))),
        (
            "large_scale_sieve_limit",
            Json::Int(i64::from(large_scale_limit)),
        ),
        ("candidates_scored_detail", Json::Int(specs.len() as i64)),
    ]);
    let mut raw = Json::object(vec![
        ("schema_version", Json::Int(1)),
        (
            "schema",
            Json::String("pm-parity-lab-experiment-c".to_string()),
        ),
        (
            "experiment",
            Json::String("C_large_scale_cegis_parity_sieve".to_string()),
        ),
        (
            "engine_version",
            Json::String(EXPERIMENT_C_ENGINE_VERSION.to_string()),
        ),
        (
            "engine_source_sha256",
            Json::String(engine_source_sha256()),
        ),
        ("seed", Json::String(config.seed.to_string())),
        ("status", Json::String("complete".to_string())),
        ("calibration_mode", Json::Bool(false)),
        ("experiment_c_config", config.to_json()),
        (
            "selection_rule",
            Json::String(EXPERIMENT_C_SELECTION_RULE.to_string()),
        ),
        ("threshold_rule", Json::String(THRESHOLD_RULE.to_string())),
        (
            "holdout_verdict_rule",
            Json::String(EXPERIMENT_C_HOLDOUT_VERDICT_RULE.to_string()),
        ),
        (
            "raw_number_policy",
            Json::String(
                "every numeric field is a finite real produced by the scans above; zero-mass means are reported as 0.0 with explicit support flags; no not_evaluated placeholders"
                    .to_string(),
            ),
        ),
        ("candidate_generation", generation_json),
        ("diagnostics", diagnostics_json),
        ("cegis", cegis_json),
        ("funnel", funnel_json),
        ("search", search_json),
        ("frozen", frozen_json),
        ("holdout", holdout_json),
        ("large_scale", large_scale_json),
        ("timings", timings_json),
    ]);
    let canonical = canonical_report_view(&raw);
    let canonical_sha256 = canonical_report_sha256(&canonical);
    raw.set("canonical_sha256", Json::String(canonical_sha256));

    // ---- deterministic JSONL rows ----
    let mut rows_jsonl = String::new();
    for &index in &ordered {
        for row in &search_rows[index] {
            let mut value = row.to_json();
            value.set("role", Json::String("search_candidate".to_string()));
            rows_jsonl.push_str(&value.to_compact_sorted_string());
            rows_jsonl.push('\n');
        }
    }
    for row in &holdout_jsonl_rows {
        rows_jsonl.push_str(&row.to_compact_sorted_string());
        rows_jsonl.push('\n');
    }
    Ok(ExperimentCArtifacts { raw, rows_jsonl })
}

/// Write the Experiment C artifacts (`<prefix>_raw.json`,
/// `<prefix>_canonical.json`, `<prefix>_rows.jsonl`, `<prefix>_hashes.txt`).
pub fn write_experiment_c_artifacts(
    outcome: &ExperimentCArtifacts,
    out_dir: &Path,
    prefix: &str,
) -> LabResult<(JsonArtifacts, Vec<std::path::PathBuf>)> {
    let canonical = canonical_report_view(&outcome.raw);
    write_json_artifacts(
        &outcome.raw,
        &canonical,
        &outcome.rows_jsonl,
        out_dir,
        prefix,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weight_functions_respect_odd_support_and_zero_weight_rule() {
        let tables = Tables::build(500, &Deadline::none()).unwrap();
        for profile in [
            WeightProfile::PrimeLog,
            WeightProfile::LiouvilleComposite,
            WeightProfile::OddUnit,
            WeightProfile::PrimeLogPlusComposite,
        ] {
            for x in 0..=500u32 {
                if x < 3 || x % 2 == 0 {
                    assert_eq!(
                        profile.weight(&tables, x),
                        0.0,
                        "profile {profile:?} must be zero on x={x}"
                    );
                }
            }
            assert_eq!(profile.weight(&tables, 1), 0.0);
            assert_eq!(profile.weight(&tables, 2), 0.0);
            assert_eq!(profile.weight(&tables, 501), 0.0);
        }
        // Prime support and the lambda=1 composite support.
        assert!(WeightProfile::PrimeLog.weight(&tables, 101) > 4.6);
        assert_eq!(WeightProfile::PrimeLog.weight(&tables, 9), 0.0);
        assert_eq!(WeightProfile::LiouvilleComposite.weight(&tables, 101), 0.0);
        assert_eq!(WeightProfile::LiouvilleComposite.weight(&tables, 9), 2.0);
        assert_eq!(WeightProfile::LiouvilleComposite.weight(&tables, 6), 0.0);
        assert_eq!(WeightProfile::OddUnit.weight(&tables, 9), 1.0);
        assert_eq!(WeightProfile::PrimeLogPlusComposite.weight(&tables, 9), 2.0);
        assert!(WeightProfile::PrimeLogPlusComposite.weight(&tables, 101) > 4.6);
        assert_eq!(
            WeightProfile::PrimeLogPlusComposite.weight(&tables, 27),
            0.0
        );

        let rough = ControlProfile::RoughLiouvilleComposite {
            delta_num: 3,
            delta_den: 20,
        };
        assert_eq!(rough.threshold_z(10_000), 3);
        assert_eq!(rough.threshold_z(100_000), 5);
        assert_eq!(rough.threshold_z(5_000_004), 10);
        for x in 0..=500u32 {
            if x < 3 || x % 2 == 0 {
                assert_eq!(rough.weight(&tables, x, 3), 0.0);
            }
        }
        // Atoms with spf <= max(2, z) are excluded from the control support.
        assert_eq!(rough.weight(&tables, 9, 3), 0.0);
        assert_eq!(rough.weight(&tables, 25, 5), 0.0);
        assert_eq!(rough.weight(&tables, 49, 5), 2.0);
        assert_eq!(rough.weight(&tables, 15, 3), 0.0);
        let rough_unit = ControlProfile::RoughOddUnit {
            delta_num: 1,
            delta_den: 4,
        };
        assert_eq!(rough_unit.threshold_z(10_000), 10);
        assert_eq!(rough_unit.weight(&tables, 9, 10), 0.0);
        assert_eq!(rough_unit.weight(&tables, 121, 10), 1.0);
    }

    #[test]
    fn mobius_kernel_signs_are_real_and_correct() {
        let tables = Tables::build(100, &Deadline::none()).unwrap();
        assert_eq!(mobius_at(&tables, 1), 1);
        assert_eq!(mobius_at(&tables, 2), -1);
        assert_eq!(mobius_at(&tables, 4), 0);
        assert_eq!(mobius_at(&tables, 6), 1);
        assert_eq!(mobius_at(&tables, 30), -1);
        assert_eq!(mobius_at(&tables, 12), 0);
        assert_eq!(mobius_at(&tables, 97), -1);
        assert_eq!(mobius_at(&tables, 72), 0);
        // Reflection kernel wiring: lambda(N-k) uses the reflected atom.
        assert_eq!(
            reflection_sign(&tables, ReflectionKernel::Liouville, 9),
            1.0
        );
        assert_eq!(reflection_sign(&tables, ReflectionKernel::Mobius, 9), 0.0);
        assert_eq!(
            reflection_sign(&tables, ReflectionKernel::Character(3), 4),
            1.0
        );
    }

    #[test]
    fn injected_signal_shifts_only_the_candidate_mean() {
        let tables = Tables::build(10_000, &Deadline::none()).unwrap();
        let base = default_candidates()[0].clone();
        let mut injected = base.clone();
        injected.injected_signal = CALIBRATION_INJECTED_SIGNAL;
        injected.validate().unwrap();
        let base_row = evaluate_candidate_row(
            &tables,
            &base,
            10_000,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        let injected_row = evaluate_candidate_row(
            &tables,
            &injected,
            10_000,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        assert!(
            (injected_row.candidate_mean - base_row.candidate_mean - CALIBRATION_INJECTED_SIGNAL)
                .abs()
                < 1e-12
        );
        assert_eq!(injected_row.control_mean, base_row.control_mean);
        assert!(
            (injected_row.signed_difference
                - base_row.signed_difference
                - CALIBRATION_INJECTED_SIGNAL)
                .abs()
                < 1e-12
        );
        assert_eq!(injected_row.candidate_count, base_row.candidate_count);
        assert_ne!(base.config_sha256(), injected.config_sha256());
        // Endpoint stripping removes exactly the r=1 and r=N-3 atoms.
        // k=N-1=9999 is composite (zero prime weight); k=3 is prime with
        // r=N-3=9997, and the rough control's k=9999 atom is excluded by
        // spf(9999)=3 <= z(10000)=3.
        assert_eq!(base_row.endpoint_candidate_atoms_removed, 1);
        assert_eq!(base_row.endpoint_control_atoms_removed, 0);
    }

    #[test]
    fn candidate_validation_rejects_bad_specs() {
        let mut duplicate = default_small_prime_control();
        duplicate.id = "bad id".to_string();
        assert!(duplicate.validate().is_err());
        let mut wrong_label = default_candidates()[0].clone();
        wrong_label.operator_expression = "one".to_string();
        assert!(wrong_label.validate().is_err());
        let mut bad_shift = default_candidates()[0].clone();
        bad_shift.kernel = Kernel::Reflection {
            kernel: ReflectionKernel::Liouville,
            shift: 1000,
        };
        assert!(bad_shift.validate().is_err());
        let mut bad_bias = default_candidates()[0].clone();
        bad_bias.injected_signal = f64::NAN;
        assert!(bad_bias.validate().is_err());
        let mut bad_control = default_candidates()[0].clone();
        bad_control.control = ControlProfile::RoughLiouvilleComposite {
            delta_num: 3,
            delta_den: 4,
        };
        assert!(bad_control.validate().is_err());
        let mut bad_exp = default_candidates()[9].clone();
        bad_exp.kernel = Kernel::Bilinear {
            shift: 0,
            m_exp_num: 1,
            m_exp_den: 8,
            alpha: BilinearAlpha::Mod3,
            beta: BilinearBeta::Liouville,
        };
        assert!(bad_exp.validate().is_err());
        // prepare_specs appends the small-prime control only when missing.
        let prepared = prepare_specs(&[default_candidates()[0].clone()]).unwrap();
        assert_eq!(prepared.len(), 2);
        assert!(prepared.iter().any(|spec| spec.parity_blind()));
        assert!(prepare_specs(&[]).is_err());
        let mut duplicate_list = default_candidates();
        duplicate_list.push(default_candidates()[0].clone());
        assert!(prepare_specs(&duplicate_list).is_err());
    }

    #[test]
    fn search_and_holdout_samples_cover_mod6_residues_and_zero_gap() {
        for n in SEARCH_N {
            assert!(n % 2 == 0 && n >= 100);
        }
        for n in HOLDOUT_N {
            assert!(n % 2 == 0 && n >= 100);
        }
        for n in EXPLICIT_ZERO_RESIDUE_SAMPLES {
            assert!(HOLDOUT_N.contains(&n));
            assert_eq!(n % 6, 0, "{n} must be divisible by 6");
        }
        assert_eq!(SEARCH_N.iter().filter(|n| **n % 6 == 0).count(), 2);
        assert_eq!(SEARCH_N.iter().filter(|n| **n % 6 == 2).count(), 2);
        assert_eq!(SEARCH_N.iter().filter(|n| **n % 6 == 4).count(), 2);
        assert_eq!(HOLDOUT_N.iter().filter(|n| **n % 6 == 0).count(), 3);
        assert_eq!(HOLDOUT_N.iter().filter(|n| **n % 6 == 2).count(), 3);
        assert_eq!(HOLDOUT_N.iter().filter(|n| **n % 6 == 4).count(), 3);
        // Scales 5e5, 1e6 and 5e6 each have a 6-divisible sample.
        for (low, high) in [
            (500_000u32, 600_000u32),
            (999_000, 1_001_000),
            (5_000_000, 5_001_000),
        ] {
            assert!(HOLDOUT_N
                .iter()
                .any(|n| (low..high).contains(n) && n % 6 == 0));
        }
    }

    #[test]
    fn holdout_verdict_never_promotes_a_negative_row_set() {
        let tables = Tables::build(10_004, &Deadline::none()).unwrap();
        let spec = default_candidates()[0].clone();
        let rows = evaluate_rows(
            &tables,
            &spec,
            &[10_000, 10_002, 10_004],
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        let (verdict, _) = classify_holdout(1e9, 6, &rows);
        assert_ne!(verdict, "candidate_positive");
        assert!(matches!(
            verdict,
            "negative_finding" | "no_holdout_improvement"
        ));
    }

    #[test]
    fn artifacts_detect_tampering_and_round_trip() {
        let raw = Json::object(vec![
            ("schema_version", Json::Int(1)),
            ("value", Json::Float(0.123_456_789_123)),
            (
                "search",
                Json::object(vec![("candidates", Json::Array(Vec::new()))]),
            ),
            (
                "holdout",
                Json::object(vec![
                    ("rows", Json::Array(Vec::new())),
                    (
                        "small_prime_control",
                        Json::object(vec![("rows", Json::Array(Vec::new()))]),
                    ),
                ]),
            ),
        ]);
        let canonical = canonical_view(&raw);
        let digest = sha256_hex((canonical.to_compact_sorted_string() + "\n").as_bytes());
        let mut raw = raw;
        raw.set("canonical_sha256", Json::String(digest.clone()));
        let artifacts = experiment_artifacts(&raw, "experiment_b_bridged").unwrap();
        assert_eq!(artifacts.canonical_sha256, digest);
        assert!(artifacts
            .hashes_txt
            .contains("experiment_b_bridged_raw.json"));
        assert!(artifacts.canonical_json.contains("0.123456789"));
        // Tampering invalidates the recorded canonical digest.
        let mut tampered = raw.clone();
        tampered.set("value", Json::Float(123.0));
        assert!(experiment_artifacts(&tampered, "experiment_b_bridged").is_err());
        assert!(experiment_artifacts(&raw, "bad prefix").is_err());
    }

    #[test]
    fn experiment_c_candidate_grid_is_deterministic_and_large_enough() {
        let set = generate_experiment_c_candidates().unwrap();
        assert_eq!(set.raw_generated, 756);
        assert_eq!(set.unique, 756);
        assert_eq!(set.duplicates, 0);
        assert!(set.unique >= EXPERIMENT_C_MIN_UNIQUE_CANDIDATES);
        assert_eq!(set.kernel_count, 63);
        assert_eq!(set.weight_control_template_count, 12);
        assert_eq!(
            set.families.iter().map(|(_, count)| *count).sum::<usize>(),
            set.unique
        );
        assert_eq!(set.specs.len(), set.unique);
        assert_eq!(set.metas.len(), set.unique);
        let ids: BTreeSet<&str> = set.specs.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(ids.len(), set.unique);
        let configs: BTreeSet<String> = set.specs.iter().map(|spec| spec.config_sha256()).collect();
        assert_eq!(configs.len(), set.unique);
        for (spec, meta) in set.specs.iter().zip(set.metas.iter()) {
            spec.validate().unwrap();
            assert_eq!(spec.id, meta.candidate_id);
            assert_eq!(spec.id.len(), "expc-".len() + 16);
            assert!(!meta.family.is_empty());
            assert!(!meta.origin_operator_kind.is_empty());
        }
        // 4 small-prime decoy kernels x 12 weight/control templates.
        assert_eq!(
            set.specs.iter().filter(|spec| spec.parity_blind()).count(),
            48
        );
        // Families partition the grid.
        let mut by_family = BTreeMap::new();
        for meta in &set.metas {
            *by_family.entry(meta.family.clone()).or_insert(0usize) += 1;
        }
        assert_eq!(by_family.len(), 7);
        for (family, count) in &by_family {
            assert!(set
                .families
                .iter()
                .any(|(name, value)| name == family && value == count));
        }
        let again = generate_experiment_c_candidates().unwrap();
        assert_eq!(again.unique, set.unique);
        assert_eq!(
            again
                .specs
                .iter()
                .map(|spec| spec.id.clone())
                .collect::<Vec<_>>(),
            set.specs
                .iter()
                .map(|spec| spec.id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn liouville_reversal_row_negates_production_difference_and_reveals_injection() {
        let tables = Tables::build(200_006, &Deadline::none()).unwrap();
        let spec = default_candidates()[0].clone();
        let (normal, reversal) = evaluate_candidate_row_with_reversal(
            &tables,
            &spec,
            200_000,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        assert!((normal.signed_difference + reversal.signed_difference).abs() < 1e-12);
        assert!((normal.candidate_mean + reversal.candidate_mean).abs() < 1e-12);
        assert!((normal.control_mean + reversal.control_mean).abs() < 1e-12);
        assert_eq!(normal.candidate_count, reversal.candidate_count);
        assert_eq!(normal.control_count, reversal.control_count);
        assert_eq!(normal.stripped_difference, -reversal.stripped_difference);
        // Pair mode is bit-identical to the separate scans.
        let separate_normal = evaluate_candidate_row(
            &tables,
            &spec,
            200_000,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        let separate_reversal = evaluate_liouville_reversal_row(
            &tables,
            &spec,
            200_000,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        assert_eq!(normal.to_json(), separate_normal.to_json());
        assert_eq!(reversal.to_json(), separate_reversal.to_json());
        // An injected bias breaks the sign symmetry by exactly 2*bias.
        let injected = spec.clone().with_injected_signal(0.20);
        let (normal, reversal) = evaluate_candidate_row_with_reversal(
            &tables,
            &injected,
            200_000,
            DataSplit::Holdout,
            &Deadline::none(),
        )
        .unwrap();
        assert!((normal.signed_difference + reversal.signed_difference - 0.40).abs() < 1e-9);
        // Zero-atom / invalid inputs stay fail-closed.
        let empty = evaluate_candidate_row_with_reversal(
            &tables,
            &spec,
            101,
            DataSplit::Holdout,
            &Deadline::none(),
        );
        assert!(empty.is_err());
    }
}
