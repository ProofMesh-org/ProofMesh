//! Exact rational analytic-inequality rule library and bounded derivation
//! search with bottleneck identification (#725 Slice 6).

use crate::harman_opt::Rational;
use crate::json::Json;
use crate::{LabError, LabResult};
use std::cmp::Ordering;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReachabilityTier {
    R0ClassicalEstablished,
    R1KnownLocalReduction,
    R2OpenOrUnprovedConjecture,
    InsufficientEvidence,
}

impl ReachabilityTier {
    pub fn as_str(self) -> &'static str {
        match self {
            ReachabilityTier::R0ClassicalEstablished => "R0_classical_established",
            ReachabilityTier::R1KnownLocalReduction => "R1_known_local_reduction",
            ReachabilityTier::R2OpenOrUnprovedConjecture => "R2_open_or_unproved_conjecture",
            ReachabilityTier::InsufficientEvidence => "insufficient_evidence",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AnalyticRule {
    CauchySchwarz,
    Holder(u8, u8),
    PartialSummation,
    VaughanSplit(u32, u32),
    LargeSieve,
    BombieriVinogradov,
    BfiSmoothModuli,
    SiegelWalfisz,
    HarmanBuchstab,
    SchurTestL2,
    FiniteL2Duality,
    HalaszMontgomery,
    BilinearDispersion,
    TrilinearDispersion,
    VaughanTypeI,
    VaughanTypeII,
    HeathBrownK2,
    HeathBrownK3,
    PolyaVinogradov,
    BurgessPlaceholder,
    WeylDifferencing,
    AbelSummation,
    MobiusExpansion,
    SmoothTail,
    SiegelWalfiszMajorArc,
    MinorArcMean,
    BombieriVinogradovBeyondHalf,
    KloostermanWeil,
    ParityObstruction,
    DirichletCharacterTwist,
}

impl AnalyticRule {
    /// Number of rules in the v1.1 analytic library (9 pre-existing + 21 new).
    pub const LIBRARY_SIZE: usize = 30;
    /// Number of rules added in engine v1.1.
    pub const NEW_RULES: usize = 21;

    pub const ALL: [AnalyticRule; AnalyticRule::LIBRARY_SIZE] = [
        AnalyticRule::CauchySchwarz,
        AnalyticRule::Holder(3, 2),
        AnalyticRule::PartialSummation,
        AnalyticRule::VaughanSplit(2, 3),
        AnalyticRule::LargeSieve,
        AnalyticRule::BombieriVinogradov,
        AnalyticRule::BfiSmoothModuli,
        AnalyticRule::SiegelWalfisz,
        AnalyticRule::HarmanBuchstab,
        AnalyticRule::SchurTestL2,
        AnalyticRule::FiniteL2Duality,
        AnalyticRule::HalaszMontgomery,
        AnalyticRule::BilinearDispersion,
        AnalyticRule::TrilinearDispersion,
        AnalyticRule::VaughanTypeI,
        AnalyticRule::VaughanTypeII,
        AnalyticRule::HeathBrownK2,
        AnalyticRule::HeathBrownK3,
        AnalyticRule::PolyaVinogradov,
        AnalyticRule::BurgessPlaceholder,
        AnalyticRule::WeylDifferencing,
        AnalyticRule::AbelSummation,
        AnalyticRule::MobiusExpansion,
        AnalyticRule::SmoothTail,
        AnalyticRule::SiegelWalfiszMajorArc,
        AnalyticRule::MinorArcMean,
        AnalyticRule::BombieriVinogradovBeyondHalf,
        AnalyticRule::KloostermanWeil,
        AnalyticRule::ParityObstruction,
        AnalyticRule::DirichletCharacterTwist,
    ];

    pub fn label(self) -> String {
        match self {
            AnalyticRule::CauchySchwarz => "CauchySchwarz".to_string(),
            AnalyticRule::Holder(p, q) => format!("Holder({p},{q})"),
            AnalyticRule::PartialSummation => "PartialSummation".to_string(),
            AnalyticRule::VaughanSplit(u, v) => format!("VaughanSplit({u},{v})"),
            AnalyticRule::LargeSieve => "LargeSieve".to_string(),
            AnalyticRule::BombieriVinogradov => "BombieriVinogradov(1/2)".to_string(),
            AnalyticRule::BfiSmoothModuli => "BfiSmoothModuli(theta)".to_string(),
            AnalyticRule::SiegelWalfisz => "SiegelWalfisz".to_string(),
            AnalyticRule::HarmanBuchstab => "HarmanBuchstab".to_string(),
            AnalyticRule::SchurTestL2 => "SchurTestL2".to_string(),
            AnalyticRule::FiniteL2Duality => "FiniteL2Duality".to_string(),
            AnalyticRule::HalaszMontgomery => "HalaszMontgomery".to_string(),
            AnalyticRule::BilinearDispersion => "BilinearDispersion".to_string(),
            AnalyticRule::TrilinearDispersion => "TrilinearDispersion".to_string(),
            AnalyticRule::VaughanTypeI => "VaughanTypeI".to_string(),
            AnalyticRule::VaughanTypeII => "VaughanTypeII".to_string(),
            AnalyticRule::HeathBrownK2 => "HeathBrownK2".to_string(),
            AnalyticRule::HeathBrownK3 => "HeathBrownK3".to_string(),
            AnalyticRule::PolyaVinogradov => "PolyaVinogradov".to_string(),
            AnalyticRule::BurgessPlaceholder => "BurgessPlaceholder".to_string(),
            AnalyticRule::WeylDifferencing => "WeylDifferencing".to_string(),
            AnalyticRule::AbelSummation => "AbelSummation".to_string(),
            AnalyticRule::MobiusExpansion => "MobiusExpansion".to_string(),
            AnalyticRule::SmoothTail => "SmoothTail".to_string(),
            AnalyticRule::SiegelWalfiszMajorArc => "SiegelWalfiszMajorArc".to_string(),
            AnalyticRule::MinorArcMean => "MinorArcMean".to_string(),
            AnalyticRule::BombieriVinogradovBeyondHalf => {
                "BombieriVinogradovBeyondHalf".to_string()
            }
            AnalyticRule::KloostermanWeil => "KloostermanWeil".to_string(),
            AnalyticRule::ParityObstruction => "ParityObstruction".to_string(),
            AnalyticRule::DirichletCharacterTwist => "DirichletCharacterTwist".to_string(),
        }
    }
}

fn rat(num: i128, den: i128) -> Rational {
    Rational::new(num, den).expect("hard-coded rational is valid")
}

/// Structural availability of a rule.  Placeholder rules stand for input
/// lemmas that are not yet supplied and parity-obstruction rules are explicit
/// structural blockers; neither may ever be applied as an estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleBlockKind {
    None,
    Placeholder,
    ParityObstruction,
}

impl RuleBlockKind {
    pub fn rejection_code(self) -> Option<&'static str> {
        match self {
            RuleBlockKind::None => None,
            RuleBlockKind::Placeholder => Some("placeholder_missing_lemma"),
            RuleBlockKind::ParityObstruction => Some("parity_obstruction"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuleSpec {
    pub delta_theta: Rational,
    pub delta_log: Rational,
    pub constant_factor: u32,
    pub max_input_theta: Option<Rational>,
    pub replacement_suggestion: String,
    pub missing_lemma: String,
    pub missing_tier: ReachabilityTier,
    pub block_kind: RuleBlockKind,
}

pub fn rule_spec(rule: AnalyticRule) -> RuleSpec {
    match rule {
        AnalyticRule::CauchySchwarz => RuleSpec {
            delta_theta: rat(1, 2),
            delta_log: rat(1, 2),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "replace Cauchy-Schwarz with a sign-preserving bilinear estimate".to_string(),
            missing_lemma: "sign-preserving reflected bilinear cancellation".to_string(),
            missing_tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::Holder(p, q) => RuleSpec {
            delta_theta: rat(1, i128::from(p.max(1))),
            delta_log: rat(1, i128::from(q.max(1))),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "choose Holder exponents matching the factor lengths".to_string(),
            missing_lemma: "Holder exponent budget with explicit constants".to_string(),
            missing_tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::PartialSummation => RuleSpec {
            delta_theta: Rational::new(0, 1).expect("zero rational"),
            delta_log: rat(1, 1),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "absorb the boundary term into a logarithmic loss".to_string(),
            missing_lemma: "uniform boundary-term control".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::VaughanSplit(_u, _v) => RuleSpec {
            delta_theta: Rational::new(0, 1).expect("zero rational"),
            delta_log: Rational::new(0, 1).expect("zero rational"),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "use a Vaughan split with explicit truncation levels".to_string(),
            missing_lemma: "balanced Vaughan truncation".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::LargeSieve => RuleSpec {
            delta_theta: rat(1, 4),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "keep the diagonal contribution in the large sieve".to_string(),
            missing_lemma: "diagonal large-sieve saving".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::BombieriVinogradov => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "Bombieri-Vinogradov only reaches distribution level theta = 1/2; replace it by a level greater than 1/2 or a non-distribution route".to_string(),
            missing_lemma: "level of distribution strictly greater than 1/2".to_string(),
            missing_tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::BfiSmoothModuli => RuleSpec {
            delta_theta: rat(-1, 8),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(2, 3)),
            replacement_suggestion:
                "apply BFI smooth moduli only in its proven exponent range".to_string(),
            missing_lemma: "BFI smooth-moduli level at the required exponent".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::SiegelWalfisz => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(2, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "use Siegel-Walfisz with its explicit logarithmic loss".to_string(),
            missing_lemma: "uniform Siegel-Walfisz constants".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::HarmanBuchstab => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(1, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 1)),
            replacement_suggestion:
                "replace the current estimate by a Harman-Buchstab rational dual certificate"
                    .to_string(),
            missing_lemma: "Harman-Buchstab dual certificate".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::SchurTestL2 => RuleSpec {
            delta_theta: rat(1, 8),
            delta_log: rat(1, 2),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "replace by a Schur L2 test with explicit row and column sum bounds".to_string(),
            missing_lemma: "explicit Schur row and column sum bounds".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::FiniteL2Duality => RuleSpec {
            delta_theta: rat(1, 16),
            delta_log: rat(1, 2),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "apply finite-dimensional L2 duality on a truncated window".to_string(),
            missing_lemma: "finite-window L2 duality with exact constants".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::HalaszMontgomery => RuleSpec {
            delta_theta: rat(-1, 8),
            delta_log: rat(2, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(2, 3)),
            replacement_suggestion:
                "apply the Halasz-Montgomery large-values bound with explicit log losses"
                    .to_string(),
            missing_lemma: "Halasz-Montgomery large-values bound".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::BilinearDispersion => RuleSpec {
            delta_theta: rat(1, 8),
            delta_log: rat(1, 1),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "replace by a diagonal/off-diagonal bilinear dispersion estimate".to_string(),
            missing_lemma: "bilinear dispersion with diagonal saving".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::TrilinearDispersion => RuleSpec {
            delta_theta: rat(1, 4),
            delta_log: rat(3, 2),
            constant_factor: 4,
            max_input_theta: None,
            replacement_suggestion:
                "use iterated trilinear dispersion with divisor bounds".to_string(),
            missing_lemma: "iterated trilinear dispersion with divisor bounds".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::VaughanTypeI => RuleSpec {
            delta_theta: rat(1, 16),
            delta_log: rat(1, 2),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "use a Vaughan Type I bound with explicit truncation U".to_string(),
            missing_lemma: "Vaughan Type I double-sum bound".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::VaughanTypeII => RuleSpec {
            delta_theta: rat(1, 8),
            delta_log: rat(1, 1),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "use a Vaughan Type II bilinear large-sieve bound".to_string(),
            missing_lemma: "Vaughan Type II bilinear bound".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::HeathBrownK2 => RuleSpec {
            delta_theta: rat(-1, 8),
            delta_log: rat(1, 1),
            constant_factor: 2,
            max_input_theta: Some(rat(1, 1)),
            replacement_suggestion:
                "use the Heath-Brown K=2 decomposition with M_U^j zeta^{j-1} log weights"
                    .to_string(),
            missing_lemma: "Heath-Brown K=2 identity in finite-sum form".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::HeathBrownK3 => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(2, 1),
            constant_factor: 3,
            max_input_theta: Some(rat(1, 1)),
            replacement_suggestion:
                "use the Heath-Brown K=3 decomposition with the remainder vanishing below (U+1)^3"
                    .to_string(),
            missing_lemma: "Heath-Brown K=3 identity in finite-sum form".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::PolyaVinogradov => RuleSpec {
            delta_theta: rat(-1, 8),
            delta_log: rat(3, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "use the Polya-Vinogradov character-sum bound with explicit conductor".to_string(),
            missing_lemma: "Polya-Vinogradov with explicit conductor range".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::BurgessPlaceholder => RuleSpec {
            delta_theta: rat(0, 1),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "replace by the Burgess character-sum bound once its conductor range is supplied"
                    .to_string(),
            missing_lemma: "Burgess character-sum bound with explicit conductor range".to_string(),
            missing_tier: ReachabilityTier::R1KnownLocalReduction,
            block_kind: RuleBlockKind::Placeholder,
        },
        AnalyticRule::WeylDifferencing => RuleSpec {
            delta_theta: rat(1, 4),
            delta_log: rat(2, 1),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "apply Weyl differencing to convert the exponential sum into bilinear form"
                    .to_string(),
            missing_lemma: "explicit Weyl differencing bound".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::AbelSummation => RuleSpec {
            delta_theta: rat(0, 1),
            delta_log: rat(1, 1),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "absorb the boundary term with Abel summation on smooth weights".to_string(),
            missing_lemma: "Abel summation with uniform boundary control".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::MobiusExpansion => RuleSpec {
            delta_theta: rat(1, 8),
            delta_log: rat(1, 1),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "expand the parity-sensitive indicator by Mobius inversion with divisor bounds"
                    .to_string(),
            missing_lemma: "Mobius expansion with divisor-bounded constants".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::SmoothTail => RuleSpec {
            delta_theta: rat(1, 16),
            delta_log: rat(1, 2),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "truncate the smooth tail uniformly outside the support".to_string(),
            missing_lemma: "smooth tail truncation with uniform error".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::SiegelWalfiszMajorArc => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(2, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "apply Siegel-Walfisz on the major arcs with an explicit modulus range".to_string(),
            missing_lemma: "major-arc Siegel-Walfisz with explicit modulus range".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::MinorArcMean => RuleSpec {
            delta_theta: rat(1, 16),
            delta_log: rat(1, 2),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "bound the minor arcs in mean square before taking the supremum".to_string(),
            missing_lemma: "minor arc mean-square bound".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::BombieriVinogradovBeyondHalf => RuleSpec {
            delta_theta: rat(-1, 4),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(1, 2)),
            replacement_suggestion:
                "Bombieri-Vinogradov beyond level 1/2 is open; no placeholder substitution may be applied".to_string(),
            missing_lemma: "level of distribution strictly greater than 1/2 (beyond Bombieri-Vinogradov)".to_string(),
            missing_tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            block_kind: RuleBlockKind::Placeholder,
        },
        AnalyticRule::KloostermanWeil => RuleSpec {
            delta_theta: rat(-1, 8),
            delta_log: rat(2, 1),
            constant_factor: 1,
            max_input_theta: Some(rat(2, 3)),
            replacement_suggestion:
                "apply the Weil bound to the Kloosterman sums with explicit modulus".to_string(),
            missing_lemma: "Kloosterman-Weil bound with explicit modulus".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
        AnalyticRule::ParityObstruction => RuleSpec {
            delta_theta: rat(0, 1),
            delta_log: rat(0, 1),
            constant_factor: 1,
            max_input_theta: None,
            replacement_suggestion:
                "the parity obstruction is structural: replace it by a non-parity-breaking route such as Harman-Buchstab positivity or Heath-Brown K>=2".to_string(),
            missing_lemma: "a mechanism that breaks the parity barrier (no classical unconditional rule is known)".to_string(),
            missing_tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
            block_kind: RuleBlockKind::ParityObstruction,
        },
        AnalyticRule::DirichletCharacterTwist => RuleSpec {
            delta_theta: rat(1, 16),
            delta_log: rat(1, 2),
            constant_factor: 2,
            max_input_theta: None,
            replacement_suggestion:
                "decompose by Dirichlet characters with explicit conductor bookkeeping".to_string(),
            missing_lemma: "Dirichlet character orthogonality with explicit conductors".to_string(),
            missing_tier: ReachabilityTier::R0ClassicalEstablished,
            block_kind: RuleBlockKind::None,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exponent {
    pub theta: Rational,
    pub log_power: Rational,
}

impl Exponent {
    pub fn new(theta: Rational, log_power: Rational) -> Self {
        Self { theta, log_power }
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("theta", self.theta.to_json()),
            ("log_power", self.log_power.to_json()),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct AnalyticTarget {
    pub name: String,
    pub theta: Rational,
    pub log_power: Rational,
    pub required_theta: Option<Rational>,
    pub required_log_power: Option<Rational>,
}

impl AnalyticTarget {
    pub fn new(name: &str, theta: Rational, log_power: Rational) -> Self {
        Self {
            name: name.to_string(),
            theta,
            log_power,
            required_theta: None,
            required_log_power: None,
        }
    }

    pub fn with_required_theta(mut self, required: Rational) -> Self {
        self.required_theta = Some(required);
        self
    }

    pub fn with_required_log_power(mut self, required: Rational) -> Self {
        self.required_log_power = Some(required);
        self
    }

    pub fn exponent(&self) -> Exponent {
        Exponent::new(self.theta, self.log_power)
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("name", Json::String(self.name.clone())),
            ("theta", self.theta.to_json()),
            ("log_power", self.log_power.to_json()),
            (
                "required_theta",
                self.required_theta
                    .map(|value| value.to_json())
                    .unwrap_or(Json::Null),
            ),
            (
                "required_log_power",
                self.required_log_power
                    .map(|value| value.to_json())
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct AppliedStep {
    pub rule: String,
    pub before: Exponent,
    pub after: Exponent,
    pub theta_loss: Rational,
    pub log_loss: Rational,
    pub constant_factor: u32,
    pub replacement_suggestion: String,
    pub missing_lemma: String,
    pub missing_tier: ReachabilityTier,
}

impl AppliedStep {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("rule", Json::String(self.rule.clone())),
            ("before", self.before.to_json()),
            ("after", self.after.to_json()),
            ("theta_loss", self.theta_loss.to_json()),
            ("log_loss", self.log_loss.to_json()),
            (
                "constant_factor",
                Json::Int(i64::from(self.constant_factor)),
            ),
            (
                "replacement_suggestion",
                Json::String(self.replacement_suggestion.clone()),
            ),
            ("missing_lemma", Json::String(self.missing_lemma.clone())),
            (
                "missing_tier",
                Json::String(self.missing_tier.as_str().to_string()),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct BlockedRuleSuggestion {
    pub rule: String,
    pub rejection_code: String,
    pub reason: String,
    pub replacement_suggestion: String,
    pub missing_lemma: String,
    pub missing_tier: ReachabilityTier,
}

impl BlockedRuleSuggestion {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("rule", Json::String(self.rule.clone())),
            ("rejection_code", Json::String(self.rejection_code.clone())),
            ("reason", Json::String(self.reason.clone())),
            (
                "replacement_suggestion",
                Json::String(self.replacement_suggestion.clone()),
            ),
            ("missing_lemma", Json::String(self.missing_lemma.clone())),
            (
                "missing_tier",
                Json::String(self.missing_tier.as_str().to_string()),
            ),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct DerivationReport {
    pub target: AnalyticTarget,
    pub best_derivation: Vec<AppliedStep>,
    pub final_exponent: Exponent,
    pub constant_factor: u64,
    pub bottleneck_index: Option<usize>,
    pub bottleneck_step: Option<AppliedStep>,
    pub bottleneck_reasons: Vec<String>,
    pub blocked_suggestions: Vec<BlockedRuleSuggestion>,
    pub explored_states: usize,
    pub pruned_transitions: usize,
    pub shortest_path_length: Option<usize>,
    pub shortest_path_count: usize,
    pub node_budget: usize,
    pub node_budget_exhausted: bool,
    pub exhausted: bool,
    pub stop_reason: Option<String>,
    pub max_depth: usize,
    pub rule_library: Vec<String>,
}

impl DerivationReport {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("target", self.target.to_json()),
            (
                "best_derivation",
                Json::Array(
                    self.best_derivation
                        .iter()
                        .map(AppliedStep::to_json)
                        .collect(),
                ),
            ),
            ("final_exponent", self.final_exponent.to_json()),
            ("constant_factor", Json::Int(self.constant_factor as i64)),
            (
                "bottleneck_index",
                self.bottleneck_index
                    .map(|index| Json::Int(index as i64))
                    .unwrap_or(Json::Null),
            ),
            (
                "bottleneck_step",
                self.bottleneck_step
                    .as_ref()
                    .map(AppliedStep::to_json)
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
                "blocked_suggestions",
                Json::Array(
                    self.blocked_suggestions
                        .iter()
                        .map(BlockedRuleSuggestion::to_json)
                        .collect(),
                ),
            ),
            ("explored_states", Json::Int(self.explored_states as i64)),
            (
                "pruned_transitions",
                Json::Int(self.pruned_transitions as i64),
            ),
            (
                "shortest_path_length",
                self.shortest_path_length
                    .map(|value| Json::Int(value as i64))
                    .unwrap_or(Json::Null),
            ),
            (
                "shortest_path_count",
                Json::Int(self.shortest_path_count as i64),
            ),
            ("node_budget", Json::Int(self.node_budget as i64)),
            (
                "node_budget_exhausted",
                Json::Bool(self.node_budget_exhausted),
            ),
            ("exhausted", Json::Bool(self.exhausted)),
            (
                "stop_reason",
                self.stop_reason
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            ("max_depth", Json::Int(self.max_depth as i64)),
            (
                "rule_library",
                Json::Array(
                    self.rule_library
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
        ])
    }
}

fn add_exponents(
    left: &Exponent,
    delta_theta: Rational,
    delta_log: Rational,
) -> LabResult<Exponent> {
    Ok(Exponent {
        theta: left
            .theta
            .checked_add(delta_theta)
            .map_err(LabError::Invalid)?,
        log_power: left
            .log_power
            .checked_add(delta_log)
            .map_err(LabError::Invalid)?,
    })
}

fn positive_part(value: Rational) -> Rational {
    if value.is_positive() {
        value
    } else {
        rat(0, 1)
    }
}

fn score_less(
    candidate: &([Rational; 2], usize),
    best: &([Rational; 2], usize),
) -> LabResult<bool> {
    match candidate.0[0]
        .checked_cmp(best.0[0])
        .map_err(LabError::Invalid)?
    {
        Ordering::Less => Ok(true),
        Ordering::Greater => Ok(false),
        Ordering::Equal => match candidate.0[1]
            .checked_cmp(best.0[1])
            .map_err(LabError::Invalid)?
        {
            Ordering::Less => Ok(true),
            Ordering::Greater => Ok(false),
            Ordering::Equal => Ok(candidate.1 < best.1),
        },
    }
}

fn record_blocked(
    blocked: &mut Vec<BlockedRuleSuggestion>,
    rule: AnalyticRule,
    rejection_code: &str,
    reason: String,
) {
    let key = rule.label();
    if blocked.iter().any(|item| item.rule == key) {
        return;
    }
    let spec = rule_spec(rule);
    blocked.push(BlockedRuleSuggestion {
        rule: key,
        rejection_code: rejection_code.to_string(),
        reason,
        replacement_suggestion: spec.replacement_suggestion,
        missing_lemma: spec.missing_lemma,
        missing_tier: spec.missing_tier,
    });
}

pub const DEFAULT_DERIVATION_NODE_BUDGET: usize = 4096;

#[derive(Clone)]
struct FrontierState {
    exponent: Exponent,
    count: usize,
    sample_path: Vec<AppliedStep>,
}

fn state_key(exponent: &Exponent) -> String {
    format!(
        "{}/{}|{}/{}",
        exponent.theta.num(),
        exponent.theta.den(),
        exponent.log_power.num(),
        exponent.log_power.den()
    )
}

fn derivation_better(
    target: &AnalyticTarget,
    candidate: &Exponent,
    candidate_depth: usize,
    best: &Exponent,
    best_depth: usize,
) -> LabResult<bool> {
    if !state_matches_required(target, candidate)? {
        return Ok(false);
    }
    if !state_matches_required(target, best)? {
        return Ok(true);
    }
    if target.required_theta.is_some() && target.required_log_power.is_some() {
        return Ok(candidate_depth < best_depth);
    }
    if let Some(required) = &target.required_theta {
        if candidate
            .theta
            .checked_cmp(*required)
            .map_err(LabError::Invalid)?
            != Ordering::Equal
        {
            return Ok(false);
        }
        if best
            .theta
            .checked_cmp(*required)
            .map_err(LabError::Invalid)?
            != Ordering::Equal
        {
            return Ok(true);
        }
        return match candidate
            .log_power
            .checked_cmp(best.log_power)
            .map_err(LabError::Invalid)?
        {
            Ordering::Less => Ok(true),
            Ordering::Greater => Ok(false),
            Ordering::Equal => Ok(candidate_depth < best_depth),
        };
    }
    score_less(
        &([candidate.theta, candidate.log_power], candidate_depth),
        &([best.theta, best.log_power], best_depth),
    )
}

fn state_matches_required(target: &AnalyticTarget, exponent: &Exponent) -> LabResult<bool> {
    if let Some(required) = &target.required_theta {
        if exponent
            .theta
            .checked_cmp(*required)
            .map_err(LabError::Invalid)?
            != Ordering::Equal
        {
            return Ok(false);
        }
    }
    if let Some(required) = &target.required_log_power {
        if exponent
            .log_power
            .checked_cmp(*required)
            .map_err(LabError::Invalid)?
            != Ordering::Equal
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Bounded deterministic derivation search over the analytic rule library.
pub fn search_analytic_derivations(
    target: &AnalyticTarget,
    available_rules: &[AnalyticRule],
    max_depth: usize,
) -> LabResult<DerivationReport> {
    search_analytic_derivations_with_budget(
        target,
        available_rules,
        max_depth,
        DEFAULT_DERIVATION_NODE_BUDGET,
    )
}

/// Bounded derivation search with an explicit state-expansion node budget.
/// States are deduplicated by exact rational exponent and expanded at their
/// shortest depth first; longer revisits are pruned.  A node-budget stop is
/// reported explicitly and never means that no candidate exists.
pub fn search_analytic_derivations_with_budget(
    target: &AnalyticTarget,
    available_rules: &[AnalyticRule],
    max_depth: usize,
    node_budget: usize,
) -> LabResult<DerivationReport> {
    if max_depth > 6 {
        return Err(LabError::Invalid(
            "inequality derivation max_depth must be <= 6".into(),
        ));
    }
    let start = target.exponent();
    let mut frontier: BTreeMap<String, FrontierState> = BTreeMap::new();
    frontier.insert(
        state_key(&start),
        FrontierState {
            exponent: start.clone(),
            count: 1,
            sample_path: Vec::new(),
        },
    );
    let mut seen_depth: BTreeMap<String, usize> = BTreeMap::new();
    let mut best: Option<(Vec<AppliedStep>, Exponent, usize, usize)> = None;
    let mut blocked_suggestions: Vec<BlockedRuleSuggestion> = Vec::new();
    let mut explored_states = 0usize;
    let mut pruned_transitions = 0usize;
    let mut node_budget_exhausted = false;
    let mut frontier_exhausted = false;
    let mut applicable_transitions = 0usize;

    for depth in 1..=max_depth {
        let mut next: BTreeMap<String, FrontierState> = BTreeMap::new();
        let mut budget_stopped_here = false;
        for state in frontier.values() {
            if explored_states >= node_budget {
                node_budget_exhausted = true;
                budget_stopped_here = true;
                break;
            }
            explored_states += 1;
            let current = &state.exponent;
            for rule in available_rules {
                let spec = rule_spec(*rule);
                if let Some(code) = spec.block_kind.rejection_code() {
                    let reason = match spec.block_kind {
                        RuleBlockKind::Placeholder => format!(
                            "placeholder rule '{}' is blocked until the missing lemma is supplied: {}",
                            rule.label(),
                            spec.missing_lemma
                        ),
                        RuleBlockKind::ParityObstruction => format!(
                            "parity obstruction rule '{}' is structurally blocked and cannot be applied as an estimate",
                            rule.label()
                        ),
                        RuleBlockKind::None => unreachable!("block kind has a rejection code"),
                    };
                    record_blocked(&mut blocked_suggestions, *rule, code, reason);
                    continue;
                }
                if let Some(maximum) = spec.max_input_theta {
                    if current
                        .theta
                        .checked_cmp(maximum)
                        .map_err(LabError::Invalid)?
                        == Ordering::Greater
                    {
                        record_blocked(
                            &mut blocked_suggestions,
                            *rule,
                            "theta_above_max_input",
                            format!(
                                "current theta {} exceeds the applicable bound; theta = {} is not enough for this route",
                                current.theta, spec.max_input_theta.expect("checked bound")
                            ),
                        );
                        continue;
                    }
                }
                applicable_transitions += 1;
                let next_exponent = add_exponents(current, spec.delta_theta, spec.delta_log)?;
                let key = state_key(&next_exponent);
                if seen_depth.contains_key(&key) {
                    pruned_transitions += 1;
                    continue;
                }
                let step = AppliedStep {
                    rule: rule.label(),
                    before: current.clone(),
                    after: next_exponent.clone(),
                    theta_loss: positive_part(spec.delta_theta),
                    log_loss: positive_part(spec.delta_log),
                    constant_factor: spec.constant_factor,
                    replacement_suggestion: spec.replacement_suggestion.clone(),
                    missing_lemma: spec.missing_lemma.clone(),
                    missing_tier: spec.missing_tier,
                };
                if let Some(existing) = next.get_mut(&key) {
                    existing.count = existing.count.saturating_add(state.count);
                    continue;
                }
                let mut sample_path = state.sample_path.clone();
                sample_path.push(step);
                next.insert(
                    key,
                    FrontierState {
                        exponent: next_exponent,
                        count: state.count,
                        sample_path,
                    },
                );
            }
        }
        if budget_stopped_here {
            break;
        }
        for state in next.values() {
            let eligible = state_matches_required(target, &state.exponent)?;
            if !eligible {
                continue;
            }
            let better = match &best {
                None => true,
                Some((_, best_exponent, best_depth, _)) => {
                    derivation_better(target, &state.exponent, depth, best_exponent, *best_depth)?
                }
            };
            if better {
                best = Some((
                    state.sample_path.clone(),
                    state.exponent.clone(),
                    depth,
                    state.count,
                ));
            }
        }
        for key in next.keys() {
            seen_depth.insert(key.clone(), depth);
        }
        if next.is_empty() {
            frontier_exhausted = true;
            break;
        }
        frontier = next;
    }

    let (best_derivation, final_exponent, shortest_path_length, shortest_path_count) =
        if let Some((derivation, exponent, depth, count)) = best {
            (derivation, exponent, Some(depth), count)
        } else {
            (Vec::new(), start, None, 0)
        };
    let mut constant_factor: u64 = 1;
    for step in &best_derivation {
        constant_factor = constant_factor.saturating_mul(u64::from(step.constant_factor));
    }
    let stop_reason = if node_budget_exhausted {
        Some("node_budget_exhausted".to_string())
    } else if available_rules.is_empty() {
        Some("no_available_rules".to_string())
    } else if shortest_path_length.is_none() {
        if applicable_transitions == 0 && !blocked_suggestions.is_empty() {
            Some("all_rules_blocked".to_string())
        } else {
            Some("no_derivation_found".to_string())
        }
    } else if frontier_exhausted {
        Some("frontier_exhausted".to_string())
    } else {
        Some("max_depth_reached".to_string())
    };
    let exhausted = !node_budget_exhausted;
    blocked_suggestions.sort_by(|left, right| {
        left.rule
            .cmp(&right.rule)
            .then_with(|| left.reason.cmp(&right.reason))
    });
    let mut bottleneck_index: Option<usize> = None;
    let mut bottleneck_step: Option<AppliedStep> = None;
    for (index, step) in best_derivation.iter().enumerate() {
        let better = match &bottleneck_step {
            None => true,
            Some(current) => {
                let theta_cmp = step
                    .theta_loss
                    .checked_cmp(current.theta_loss)
                    .map_err(LabError::Invalid)?;
                theta_cmp == Ordering::Greater
                    || (theta_cmp == Ordering::Equal
                        && step
                            .log_loss
                            .checked_cmp(current.log_loss)
                            .map_err(LabError::Invalid)?
                            == Ordering::Greater)
            }
        };
        if better {
            bottleneck_index = Some(index);
            bottleneck_step = Some(step.clone());
        }
    }
    let mut bottleneck_reasons = Vec::new();
    if let Some(step) = &bottleneck_step {
        if step.rule == "CauchySchwarz" {
            bottleneck_reasons.push(
                "Cauchy-Schwarz loss pushes the exponent above the target budget".to_string(),
            );
        }
        if step.rule.starts_with("BombieriVinogradov") {
            bottleneck_reasons
                .push("distribution level theta = 1/2 stalls the exponent improvement".to_string());
        }
        if step.theta_loss.is_positive() {
            bottleneck_reasons.push(format!(
                "largest exponent loss at step: +{}",
                step.theta_loss
            ));
        }
        if step.log_loss.is_positive() {
            bottleneck_reasons.push(format!(
                "largest logarithmic loss at step: +{}",
                step.log_loss
            ));
        }
    }
    Ok(DerivationReport {
        target: target.clone(),
        best_derivation,
        final_exponent,
        constant_factor,
        bottleneck_index,
        bottleneck_step,
        bottleneck_reasons,
        blocked_suggestions,
        explored_states,
        pruned_transitions,
        shortest_path_length,
        shortest_path_count,
        node_budget,
        node_budget_exhausted,
        exhausted,
        stop_reason,
        max_depth,
        rule_library: available_rules.iter().map(|rule| rule.label()).collect(),
    })
}

fn option_rational_json(value: Option<Rational>) -> Json {
    value.map(|item| item.to_json()).unwrap_or(Json::Null)
}

fn option_exponent_json(value: &Option<Exponent>) -> Json {
    value.as_ref().map(Exponent::to_json).unwrap_or(Json::Null)
}

fn exponent_strictly_less(left: &Exponent, right: &Exponent) -> LabResult<bool> {
    match left
        .theta
        .checked_cmp(right.theta)
        .map_err(LabError::Invalid)?
    {
        Ordering::Less => Ok(true),
        Ordering::Greater => Ok(false),
        Ordering::Equal => Ok(left
            .log_power
            .checked_cmp(right.log_power)
            .map_err(LabError::Invalid)?
            == Ordering::Less),
    }
}

/// One automatic bottleneck-replacement trial.  `rejection_code` is `None`
/// only when the augmented search found a strictly better verified chain;
/// otherwise it is one of the machine-readable codes `theta_above_max_input`,
/// `placeholder_missing_lemma`, `parity_obstruction`, `no_exponent_gain` or
/// `replacement_budget_exhausted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainReplacementTrial {
    pub replacement_rule: String,
    pub replaced_rule: String,
    pub bottleneck_index: usize,
    pub applicable_at_bottleneck: bool,
    pub rejection_code: Option<String>,
    pub rejection_detail: String,
    pub after_final_exponent: Option<Exponent>,
    pub delta_theta: Option<Rational>,
    pub delta_log: Option<Rational>,
    pub improved: bool,
    pub augmented_search_budget_exhausted: bool,
    pub augmented_best_chain: Vec<String>,
    pub augmented_explored_states: usize,
}

impl ChainReplacementTrial {
    fn to_json(&self) -> Json {
        Json::object(vec![
            (
                "replacement_rule",
                Json::String(self.replacement_rule.clone()),
            ),
            ("replaced_rule", Json::String(self.replaced_rule.clone())),
            ("bottleneck_index", Json::Int(self.bottleneck_index as i64)),
            (
                "applicable_at_bottleneck",
                Json::Bool(self.applicable_at_bottleneck),
            ),
            (
                "rejection_code",
                self.rejection_code
                    .as_ref()
                    .map(|code| Json::String(code.clone()))
                    .unwrap_or(Json::Null),
            ),
            (
                "rejection_detail",
                Json::String(self.rejection_detail.clone()),
            ),
            (
                "after_final_exponent",
                option_exponent_json(&self.after_final_exponent),
            ),
            ("delta_theta", option_rational_json(self.delta_theta)),
            ("delta_log", option_rational_json(self.delta_log)),
            ("improved", Json::Bool(self.improved)),
            (
                "augmented_search_budget_exhausted",
                Json::Bool(self.augmented_search_budget_exhausted),
            ),
            (
                "augmented_best_chain",
                Json::Array(
                    self.augmented_best_chain
                        .iter()
                        .map(|label| Json::String(label.clone()))
                        .collect(),
                ),
            ),
            (
                "augmented_explored_states",
                Json::Int(self.augmented_explored_states as i64),
            ),
        ])
    }
}

/// Result of the bounded "search best inequality chain, locate bottleneck,
/// try every other legal library rule as a replacement" routine.
#[derive(Clone, Debug)]
pub struct InequalityChainReport {
    pub target: AnalyticTarget,
    pub rule_library_size: usize,
    pub new_rule_count: usize,
    pub rule_library: Vec<String>,
    pub available_rules: Vec<String>,
    pub max_depth: usize,
    pub node_budget: usize,
    pub initial_report: DerivationReport,
    pub initial_final_exponent: Exponent,
    pub initial_constant_factor: u64,
    pub bottleneck_index: Option<usize>,
    pub bottleneck_step: Option<AppliedStep>,
    pub trials: Vec<ChainReplacementTrial>,
    pub best_replacement: Option<ChainReplacementTrial>,
    pub improved_final_exponent: Exponent,
    pub gain_theta: Rational,
    pub gain_log_power: Rational,
    pub verified_improvement: bool,
    pub fail_closed: bool,
    pub replacement_budget_exhausted: bool,
    pub stop_reason: String,
}

impl InequalityChainReport {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("target", self.target.to_json()),
            (
                "rule_library_size",
                Json::Int(self.rule_library_size as i64),
            ),
            ("new_rule_count", Json::Int(self.new_rule_count as i64)),
            (
                "rule_library",
                Json::Array(
                    self.rule_library
                        .iter()
                        .map(|label| Json::String(label.clone()))
                        .collect(),
                ),
            ),
            (
                "available_rules",
                Json::Array(
                    self.available_rules
                        .iter()
                        .map(|label| Json::String(label.clone()))
                        .collect(),
                ),
            ),
            ("max_depth", Json::Int(self.max_depth as i64)),
            ("node_budget", Json::Int(self.node_budget as i64)),
            ("initial_report", self.initial_report.to_json()),
            (
                "initial_final_exponent",
                self.initial_final_exponent.to_json(),
            ),
            (
                "initial_constant_factor",
                Json::Int(self.initial_constant_factor as i64),
            ),
            (
                "bottleneck_index",
                self.bottleneck_index
                    .map(|index| Json::Int(index as i64))
                    .unwrap_or(Json::Null),
            ),
            (
                "bottleneck_step",
                self.bottleneck_step
                    .as_ref()
                    .map(AppliedStep::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "replacement_trials",
                Json::Array(
                    self.trials
                        .iter()
                        .map(ChainReplacementTrial::to_json)
                        .collect(),
                ),
            ),
            (
                "best_replacement",
                self.best_replacement
                    .as_ref()
                    .map(ChainReplacementTrial::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "improved_final_exponent",
                self.improved_final_exponent.to_json(),
            ),
            ("gain_theta", self.gain_theta.to_json()),
            ("gain_log_power", self.gain_log_power.to_json()),
            (
                "verified_improvement",
                Json::Bool(self.verified_improvement),
            ),
            ("fail_closed", Json::Bool(self.fail_closed)),
            (
                "replacement_budget_exhausted",
                Json::Bool(self.replacement_budget_exhausted),
            ),
            ("stop_reason", Json::String(self.stop_reason.clone())),
        ])
    }
}

fn rejected_trial(
    replacement_rule: String,
    replaced_rule: String,
    bottleneck_index: usize,
    code: &str,
    detail: String,
) -> ChainReplacementTrial {
    ChainReplacementTrial {
        replacement_rule,
        replaced_rule,
        bottleneck_index,
        applicable_at_bottleneck: false,
        rejection_code: Some(code.to_string()),
        rejection_detail: detail,
        after_final_exponent: None,
        delta_theta: None,
        delta_log: None,
        improved: false,
        augmented_search_budget_exhausted: false,
        augmented_best_chain: Vec::new(),
        augmented_explored_states: 0,
    }
}

/// Runs the bounded derivation search, locates the largest-loss step
/// (`bottleneck_step`) and then automatically re-searches with each unused
/// library rule added, reporting exact before/after rational exponent deltas
/// and machine-readable rejection reasons.  Empty rule sets, all-blocked rule
/// sets and node-budget exhaustion all fail closed: no improvement is ever
/// claimed from an exhausted or empty search, and exhaustion is never reported
/// as "no candidates".
pub fn search_best_inequality_chain(
    target: &AnalyticTarget,
    available_rules: &[AnalyticRule],
    max_depth: usize,
    node_budget: usize,
) -> LabResult<InequalityChainReport> {
    let initial_report =
        search_analytic_derivations_with_budget(target, available_rules, max_depth, node_budget)?;
    let rule_library: Vec<String> = AnalyticRule::ALL.iter().map(|rule| rule.label()).collect();
    let available_labels: Vec<String> = available_rules.iter().map(|rule| rule.label()).collect();
    let initial_final = initial_report.final_exponent.clone();
    let initial_succeeded =
        initial_report.shortest_path_length.is_some() && !initial_report.best_derivation.is_empty();
    if !initial_succeeded {
        let stop_reason = initial_report
            .stop_reason
            .clone()
            .unwrap_or_else(|| "no_derivation_found".to_string());
        return Ok(InequalityChainReport {
            target: target.clone(),
            rule_library_size: AnalyticRule::LIBRARY_SIZE,
            new_rule_count: AnalyticRule::NEW_RULES,
            rule_library,
            available_rules: available_labels,
            max_depth,
            node_budget,
            initial_report,
            initial_final_exponent: initial_final.clone(),
            initial_constant_factor: 1,
            bottleneck_index: None,
            bottleneck_step: None,
            trials: Vec::new(),
            best_replacement: None,
            improved_final_exponent: initial_final,
            gain_theta: Rational::ZERO,
            gain_log_power: Rational::ZERO,
            verified_improvement: false,
            fail_closed: true,
            replacement_budget_exhausted: false,
            stop_reason,
        });
    }
    let initial_constant_factor = initial_report.constant_factor;
    let Some(bottleneck_index) = initial_report.bottleneck_index else {
        return Ok(InequalityChainReport {
            target: target.clone(),
            rule_library_size: AnalyticRule::LIBRARY_SIZE,
            new_rule_count: AnalyticRule::NEW_RULES,
            rule_library,
            available_rules: available_labels,
            max_depth,
            node_budget,
            initial_report,
            initial_final_exponent: initial_final.clone(),
            initial_constant_factor,
            bottleneck_index: None,
            bottleneck_step: None,
            trials: Vec::new(),
            best_replacement: None,
            improved_final_exponent: initial_final,
            gain_theta: Rational::ZERO,
            gain_log_power: Rational::ZERO,
            verified_improvement: false,
            fail_closed: true,
            replacement_budget_exhausted: false,
            stop_reason: "missing_bottleneck".to_string(),
        });
    };
    let bottleneck_step = initial_report
        .bottleneck_step
        .clone()
        .expect("bottleneck index implies bottleneck step");
    let bottleneck_before = bottleneck_step.before.clone();
    let replaced_rule = bottleneck_step.rule.clone();
    let mut trials: Vec<ChainReplacementTrial> = Vec::new();
    let mut replacement_budget_exhausted = false;
    for candidate in AnalyticRule::ALL {
        if available_rules.contains(&candidate) {
            continue;
        }
        let spec = rule_spec(candidate);
        let label = candidate.label();
        if let Some(code) = spec.block_kind.rejection_code() {
            let detail = match spec.block_kind {
                RuleBlockKind::Placeholder => format!(
                    "placeholder rule is blocked until the missing lemma is supplied: {}",
                    spec.missing_lemma
                ),
                RuleBlockKind::ParityObstruction => {
                    "parity obstruction rule cannot be applied as an analytic estimate".to_string()
                }
                RuleBlockKind::None => unreachable!("block kind has a rejection code"),
            };
            trials.push(rejected_trial(
                label,
                replaced_rule.clone(),
                bottleneck_index,
                code,
                detail,
            ));
            continue;
        }
        if let Some(maximum) = spec.max_input_theta {
            if bottleneck_before
                .theta
                .checked_cmp(maximum)
                .map_err(LabError::Invalid)?
                == Ordering::Greater
            {
                trials.push(rejected_trial(
                    label,
                    replaced_rule.clone(),
                    bottleneck_index,
                    "theta_above_max_input",
                    format!(
                        "bottleneck state theta {} exceeds max_input_theta {}",
                        bottleneck_before.theta, maximum
                    ),
                ));
                continue;
            }
        }
        let mut augmented_rules = available_rules.to_vec();
        augmented_rules.push(candidate);
        let augmented = search_analytic_derivations_with_budget(
            target,
            &augmented_rules,
            max_depth,
            node_budget,
        )?;
        if augmented.node_budget_exhausted {
            replacement_budget_exhausted = true;
        }
        let augmented_best_chain: Vec<String> = augmented
            .best_derivation
            .iter()
            .map(|step| step.rule.clone())
            .collect();
        let after = if augmented.shortest_path_length.is_some() {
            Some(augmented.final_exponent.clone())
        } else {
            None
        };
        let (delta_theta, delta_log, improved) = match &after {
            Some(exponent) => (
                Some(
                    exponent
                        .theta
                        .checked_sub(initial_final.theta)
                        .map_err(LabError::Invalid)?,
                ),
                Some(
                    exponent
                        .log_power
                        .checked_sub(initial_final.log_power)
                        .map_err(LabError::Invalid)?,
                ),
                exponent_strictly_less(exponent, &initial_final)?,
            ),
            None => (None, None, false),
        };
        let (rejection_code, rejection_detail) = if improved {
            (
                None,
                format!("augmented search improved the chain using '{label}'"),
            )
        } else if augmented.node_budget_exhausted {
            (
                Some("replacement_budget_exhausted".to_string()),
                "node budget exhausted before the augmented search finished; absence of an improvement is not established".to_string(),
            )
        } else {
            (
                Some("no_exponent_gain".to_string()),
                format!(
                    "legal at the bottleneck but the best augmented chain did not improve on theta {} / log {}",
                    initial_final.theta, initial_final.log_power
                ),
            )
        };
        trials.push(ChainReplacementTrial {
            replacement_rule: label,
            replaced_rule: replaced_rule.clone(),
            bottleneck_index,
            applicable_at_bottleneck: true,
            rejection_code,
            rejection_detail,
            after_final_exponent: after,
            delta_theta,
            delta_log,
            improved,
            augmented_search_budget_exhausted: augmented.node_budget_exhausted,
            augmented_best_chain,
            augmented_explored_states: augmented.explored_states,
        });
    }
    let mut best_index: Option<usize> = None;
    for (index, trial) in trials.iter().enumerate() {
        if !trial.improved {
            continue;
        }
        let Some(after) = &trial.after_final_exponent else {
            continue;
        };
        let better = match best_index {
            None => true,
            Some(current_index) => {
                let current = trials[current_index]
                    .after_final_exponent
                    .as_ref()
                    .expect("improved trial has an exponent");
                exponent_strictly_less(after, current)?
            }
        };
        if better {
            best_index = Some(index);
        }
    }
    let best_replacement = best_index.map(|index| trials[index].clone());
    let improved_final = best_replacement
        .as_ref()
        .and_then(|trial| trial.after_final_exponent.clone())
        .unwrap_or_else(|| initial_final.clone());
    let gain_theta = initial_final
        .theta
        .checked_sub(improved_final.theta)
        .map_err(LabError::Invalid)?;
    let gain_log_power = initial_final
        .log_power
        .checked_sub(improved_final.log_power)
        .map_err(LabError::Invalid)?;
    let verified_improvement = best_replacement.is_some();
    let any_budget_exhausted_trial = trials
        .iter()
        .any(|trial| trial.rejection_code.as_deref() == Some("replacement_budget_exhausted"));
    let stop_reason = if verified_improvement {
        "bottleneck_replaced_improved".to_string()
    } else if replacement_budget_exhausted || any_budget_exhausted_trial {
        "replacement_budget_exhausted".to_string()
    } else if trials.is_empty() {
        "no_replacement_candidates".to_string()
    } else if trials.iter().all(|trial| !trial.applicable_at_bottleneck) {
        "all_replacements_blocked".to_string()
    } else {
        "no_improving_replacement".to_string()
    };
    let fail_closed = !verified_improvement;
    Ok(InequalityChainReport {
        target: target.clone(),
        rule_library_size: AnalyticRule::LIBRARY_SIZE,
        new_rule_count: AnalyticRule::NEW_RULES,
        rule_library,
        available_rules: available_labels,
        max_depth,
        node_budget,
        initial_report,
        initial_final_exponent: initial_final,
        initial_constant_factor,
        bottleneck_index: Some(bottleneck_index),
        bottleneck_step: Some(bottleneck_step),
        trials,
        best_replacement,
        improved_final_exponent: improved_final,
        gain_theta,
        gain_log_power,
        verified_improvement,
        fail_closed,
        replacement_budget_exhausted,
        stop_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    #[test]
    fn rule_library_covers_all_named_rules() {
        assert_eq!(AnalyticRule::ALL.len(), 30);
        assert_eq!(AnalyticRule::LIBRARY_SIZE, 30);
        assert_eq!(AnalyticRule::NEW_RULES, 21);
        assert_eq!(AnalyticRule::NEW_RULES + 9, AnalyticRule::LIBRARY_SIZE);
        let labels: Vec<String> = AnalyticRule::ALL.iter().map(|rule| rule.label()).collect();
        for expected in [
            "CauchySchwarz",
            "Holder(3,2)",
            "PartialSummation",
            "VaughanSplit(2,3)",
            "LargeSieve",
            "BombieriVinogradov(1/2)",
            "BfiSmoothModuli(theta)",
            "SiegelWalfisz",
            "HarmanBuchstab",
            "SchurTestL2",
            "FiniteL2Duality",
            "HalaszMontgomery",
            "BilinearDispersion",
            "TrilinearDispersion",
            "VaughanTypeI",
            "VaughanTypeII",
            "HeathBrownK2",
            "HeathBrownK3",
            "PolyaVinogradov",
            "BurgessPlaceholder",
            "WeylDifferencing",
            "AbelSummation",
            "MobiusExpansion",
            "SmoothTail",
            "SiegelWalfiszMajorArc",
            "MinorArcMean",
            "BombieriVinogradovBeyondHalf",
            "KloostermanWeil",
            "ParityObstruction",
            "DirichletCharacterTwist",
        ] {
            assert!(labels.iter().any(|label| label == expected));
        }
        let unique: BTreeSet<&str> = labels.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), 30);
        for rule in AnalyticRule::ALL {
            let spec = rule_spec(rule);
            assert!(
                spec.delta_theta.den() > 0 && spec.delta_log.den() > 0,
                "rule {} has a non-positive denominator",
                rule.label()
            );
        }
        assert_eq!(
            rule_spec(AnalyticRule::ParityObstruction).block_kind,
            RuleBlockKind::ParityObstruction
        );
        assert_eq!(
            rule_spec(AnalyticRule::BurgessPlaceholder).block_kind,
            RuleBlockKind::Placeholder
        );
        assert_eq!(
            rule_spec(AnalyticRule::BombieriVinogradovBeyondHalf).block_kind,
            RuleBlockKind::Placeholder
        );
        assert_eq!(
            rule_spec(AnalyticRule::CauchySchwarz).block_kind,
            RuleBlockKind::None
        );
    }

    #[test]
    fn reflection_target_identifies_cauchy_schwarz_as_its_bottleneck() {
        let target = AnalyticTarget::new("reflection_correlation", r(1, 1), r(0, 1));
        let report =
            search_analytic_derivations(&target, &[AnalyticRule::CauchySchwarz], 2).unwrap();
        assert_eq!(report.best_derivation.len(), 1);
        assert_eq!(report.final_exponent.theta, r(3, 2));
        assert_eq!(report.final_exponent.log_power, r(1, 2));
        assert_eq!(report.bottleneck_index, Some(0));
        let bottleneck = report.bottleneck_step.as_ref().unwrap();
        assert_eq!(bottleneck.rule, "CauchySchwarz");
        assert_eq!(bottleneck.theta_loss, r(1, 2));
        assert!(bottleneck
            .replacement_suggestion
            .contains("sign-preserving bilinear"));
        assert_eq!(
            bottleneck.missing_tier,
            ReachabilityTier::R2OpenOrUnprovedConjecture
        );
        assert!(report
            .bottleneck_reasons
            .iter()
            .any(|reason| reason.contains("Cauchy-Schwarz")));
        let again =
            search_analytic_derivations(&target, &[AnalyticRule::CauchySchwarz], 2).unwrap();
        assert_eq!(report.to_json(), again.to_json());
    }

    #[test]
    fn blue_linnik_target_reports_distribution_level_stall() {
        let target = AnalyticTarget::new("blue_linnik_far_minor_arc_peak", r(1, 1), r(0, 1));
        let report = search_analytic_derivations(
            &target,
            &[
                AnalyticRule::BombieriVinogradov,
                AnalyticRule::BfiSmoothModuli,
            ],
            2,
        )
        .unwrap();
        assert!(report.best_derivation.is_empty());
        assert_eq!(report.final_exponent.theta, r(1, 1));
        assert_eq!(report.blocked_suggestions.len(), 2);
        assert!(report.blocked_suggestions.iter().any(|item| {
            item.rule.starts_with("BombieriVinogradov")
                && item.reason.contains("theta = 1/2")
                && item.missing_tier == ReachabilityTier::R2OpenOrUnprovedConjecture
        }));
        assert!(report.blocked_suggestions.iter().any(|item| {
            item.rule.starts_with("BfiSmoothModuli")
                && item.missing_tier == ReachabilityTier::R1KnownLocalReduction
        }));
    }

    #[test]
    fn applicable_bombieri_vinogradov_propagates_exact_saving() {
        let target = AnalyticTarget::new("distribution_level_test", r(1, 2), r(0, 1));
        let report =
            search_analytic_derivations(&target, &[AnalyticRule::BombieriVinogradov], 1).unwrap();
        assert_eq!(report.best_derivation.len(), 1);
        assert_eq!(report.final_exponent.theta, r(1, 4));
        assert_eq!(report.explored_states, 1);
        assert_eq!(report.shortest_path_length, Some(1));
        assert_eq!(report.shortest_path_count, 1);
        assert!(report.blocked_suggestions.is_empty());
        assert_eq!(report.stop_reason.as_deref(), Some("max_depth_reached"));
    }

    #[test]
    fn two_shortest_equal_score_paths_are_counted_and_longer_paths_are_ignored() {
        let target = AnalyticTarget::new("tie_break_target", r(1, 1), r(0, 1))
            .with_required_theta(r(3, 2))
            .with_required_log_power(r(1, 2));
        let rules = [
            AnalyticRule::CauchySchwarz,
            AnalyticRule::Holder(2, 2),
            AnalyticRule::Holder(4, 2),
            AnalyticRule::LargeSieve,
            AnalyticRule::VaughanSplit(2, 3),
        ];
        let report = search_analytic_derivations(&target, &rules, 2).unwrap();
        assert_eq!(report.best_derivation.len(), 1);
        assert_eq!(report.final_exponent.theta, r(3, 2));
        assert_eq!(report.final_exponent.log_power, r(1, 2));
        assert_eq!(report.shortest_path_length, Some(1));
        assert_eq!(report.shortest_path_count, 2);
        assert!(report.best_derivation[0].rule == "CauchySchwarz");
        assert!(report.pruned_transitions > 0);
        assert_eq!(report.stop_reason.as_deref(), Some("max_depth_reached"));
    }

    #[test]
    fn high_branching_budget_and_repeated_states_are_bounded() {
        let target = AnalyticTarget::new("branching_target", r(1, 2), r(0, 1));
        let bounded =
            search_analytic_derivations_with_budget(&target, &AnalyticRule::ALL, 6, 4).unwrap();
        assert!(bounded.node_budget_exhausted);
        assert!(!bounded.exhausted);
        assert_eq!(
            bounded.stop_reason.as_deref(),
            Some("node_budget_exhausted")
        );
        assert!(bounded.explored_states <= 4);
        assert_eq!(bounded.node_budget, 4);

        let cyclic = search_analytic_derivations(
            &target,
            &[
                AnalyticRule::VaughanSplit(2, 3),
                AnalyticRule::CauchySchwarz,
            ],
            3,
        )
        .unwrap();
        assert!(cyclic.pruned_transitions > 0);
        assert!(cyclic.explored_states < 20);
        assert!(cyclic.shortest_path_length.is_some());
    }

    #[test]
    fn chain_search_replaces_bottleneck_with_exact_gain_and_rejection_codes() {
        let target = AnalyticTarget::new("chain_gain", r(1, 1), r(0, 1));
        let report =
            search_best_inequality_chain(&target, &[AnalyticRule::CauchySchwarz], 2, 4096).unwrap();
        assert_eq!(report.rule_library_size, 30);
        assert_eq!(report.new_rule_count, 21);
        assert_eq!(report.rule_library.len(), 30);
        assert_eq!(report.available_rules, vec!["CauchySchwarz".to_string()]);
        assert!(!report.initial_report.best_derivation.is_empty());
        assert_eq!(report.initial_report.best_derivation.len(), 1);
        assert_eq!(
            report.initial_report.best_derivation[0].rule,
            "CauchySchwarz"
        );
        assert_eq!(report.initial_final_exponent.theta, r(3, 2));
        assert_eq!(report.initial_final_exponent.log_power, r(1, 2));
        let bottleneck = report.bottleneck_step.as_ref().expect("bottleneck");
        assert_eq!(bottleneck.rule, "CauchySchwarz");
        assert_eq!(report.bottleneck_index, Some(0));
        assert!(report.verified_improvement);
        assert!(!report.fail_closed);
        assert_eq!(report.stop_reason, "bottleneck_replaced_improved");
        let best = report.best_replacement.as_ref().expect("best replacement");
        assert_eq!(best.replaced_rule, "CauchySchwarz");
        assert_eq!(best.replacement_rule, "HarmanBuchstab");
        assert!(best.improved);
        assert!(best.rejection_code.is_none());
        assert!(best.applicable_at_bottleneck);
        let after = best.after_final_exponent.as_ref().expect("after exponent");
        assert_eq!(after.theta, r(1, 2));
        assert_eq!(after.log_power, r(2, 1));
        assert_eq!(best.delta_theta, Some(r(-1, 1)));
        assert_eq!(best.delta_log, Some(r(3, 2)));
        assert_eq!(report.gain_theta, r(1, 1));
        assert_eq!(report.gain_log_power, r(-3, 2));
        assert_eq!(report.improved_final_exponent.theta, r(1, 2));
        assert_eq!(report.improved_final_exponent.log_power, r(2, 1));
        assert_eq!(
            best.augmented_best_chain,
            vec!["HarmanBuchstab".to_string(), "HarmanBuchstab".to_string()]
        );
        // Every unused library rule is tried, with machine-readable outcomes.
        assert_eq!(report.trials.len(), 29);
        for trial in &report.trials {
            let code = trial.rejection_code.as_deref();
            assert!(matches!(
                code,
                None | Some("theta_above_max_input")
                    | Some("placeholder_missing_lemma")
                    | Some("parity_obstruction")
                    | Some("no_exponent_gain")
                    | Some("replacement_budget_exhausted")
            ));
            if trial.improved {
                assert!(code.is_none());
                assert!(trial.applicable_at_bottleneck);
            }
        }
        assert!(report
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("parity_obstruction")));
        assert!(report
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("placeholder_missing_lemma")));
        assert!(report
            .trials
            .iter()
            .any(|trial| trial.rejection_code.as_deref() == Some("theta_above_max_input")));
        let again =
            search_best_inequality_chain(&target, &[AnalyticRule::CauchySchwarz], 2, 4096).unwrap();
        assert_eq!(report.to_json(), again.to_json());
        let serialized = report.to_json();
        assert_eq!(
            serialized
                .get("best_replacement")
                .and_then(|value| value.get("delta_theta"))
                .and_then(Json::as_str),
            Some("-1")
        );
        assert_eq!(
            serialized
                .get("best_replacement")
                .and_then(|value| value.get("improved"))
                .and_then(Json::as_bool),
            Some(true)
        );
    }

    #[test]
    fn chain_search_fails_closed_on_empty_blocked_and_budget_exhausted() {
        let target = AnalyticTarget::new("fail_closed", r(1, 1), r(0, 1));

        let empty = search_best_inequality_chain(&target, &[], 2, 4096).unwrap();
        assert!(empty.fail_closed);
        assert!(!empty.verified_improvement);
        assert_eq!(empty.stop_reason, "no_available_rules");
        assert!(empty.trials.is_empty());
        assert!(empty.initial_report.best_derivation.is_empty());
        assert_eq!(empty.improved_final_exponent, empty.initial_final_exponent);
        assert_eq!(empty.gain_theta, r(0, 1));
        assert_eq!(
            empty.to_json().get("stop_reason").and_then(Json::as_str),
            Some("no_available_rules")
        );

        let blocked_rules = [
            AnalyticRule::ParityObstruction,
            AnalyticRule::BurgessPlaceholder,
        ];
        let blocked = search_best_inequality_chain(&target, &blocked_rules, 2, 4096).unwrap();
        assert!(blocked.fail_closed);
        assert!(!blocked.verified_improvement);
        assert_eq!(blocked.stop_reason, "all_rules_blocked");
        assert!(blocked.initial_report.best_derivation.is_empty());
        assert_eq!(blocked.initial_report.shortest_path_length, None);
        assert_eq!(blocked.initial_report.blocked_suggestions.len(), 2);
        assert!(blocked
            .initial_report
            .blocked_suggestions
            .iter()
            .any(|item| item.rejection_code == "parity_obstruction"
                && item.missing_tier == ReachabilityTier::R2OpenOrUnprovedConjecture));
        assert!(blocked
            .initial_report
            .blocked_suggestions
            .iter()
            .any(|item| item.rejection_code == "placeholder_missing_lemma"
                && item.missing_tier == ReachabilityTier::R1KnownLocalReduction));
        assert!(blocked.trials.is_empty());

        let exhausted =
            search_best_inequality_chain(&target, &[AnalyticRule::CauchySchwarz], 2, 0).unwrap();
        assert!(exhausted.fail_closed);
        assert!(!exhausted.verified_improvement);
        assert_eq!(exhausted.stop_reason, "node_budget_exhausted");
        assert!(exhausted.initial_report.node_budget_exhausted);
        assert!(!exhausted.initial_report.exhausted);
        assert_eq!(exhausted.initial_report.explored_states, 0);
        assert!(exhausted.trials.is_empty());
        assert_eq!(exhausted.gain_theta, r(0, 1));
        assert_eq!(
            exhausted
                .to_json()
                .get("fail_closed")
                .and_then(Json::as_bool),
            Some(true)
        );
        // Budget exhaustion must never be reported as "no candidates".
        assert_ne!(exhausted.stop_reason, "all_rules_blocked");
        assert_ne!(exhausted.stop_reason, "no_derivation_found");
        assert_ne!(exhausted.stop_reason, "no_improving_replacement");
    }

    #[test]
    fn chain_search_over_the_whole_library_reports_no_replacement_candidates() {
        let target = AnalyticTarget::new("full_library", r(1, 1), r(0, 1));
        let report = search_best_inequality_chain(&target, &AnalyticRule::ALL, 1, 512).unwrap();
        assert!(!report.initial_report.best_derivation.is_empty());
        assert!(report.trials.is_empty());
        assert!(report.fail_closed);
        assert!(!report.verified_improvement);
        assert_eq!(report.stop_reason, "no_replacement_candidates");
        assert_eq!(
            report.improved_final_exponent,
            report.initial_final_exponent
        );
        assert!(report.initial_report.best_derivation[0]
            .rule
            .ends_with("HarmanBuchstab"));
    }
}
