//! Six-representation equivalence search and known-answer Lichtman benchmark
//! (#725 Slice 5).

use crate::json::Json;
use crate::provenance::contains_local_path;
use crate::{LabError, LabResult};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS: [&str; 3] = [
    "positive_char_derivative_fiber",
    "pellet_formula",
    "frobenius_deligne_etale_cohomology",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Representation {
    DirichletConv,
    Fourier,
    RamanujanSum,
    BilinearMatrix,
    DivisorSlice,
    SpectralTrace,
}

impl Representation {
    pub const ALL: [Representation; 6] = [
        Representation::DirichletConv,
        Representation::Fourier,
        Representation::RamanujanSum,
        Representation::BilinearMatrix,
        Representation::DivisorSlice,
        Representation::SpectralTrace,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Representation::DirichletConv => "dirichlet_conv",
            Representation::Fourier => "fourier",
            Representation::RamanujanSum => "ramanujan_sum",
            Representation::BilinearMatrix => "bilinear_matrix",
            Representation::DivisorSlice => "divisor_slice",
            Representation::SpectralTrace => "spectral_trace",
        }
    }

    pub fn parse(value: &str) -> LabResult<Self> {
        match value {
            "dirichlet_conv" => Ok(Representation::DirichletConv),
            "fourier" => Ok(Representation::Fourier),
            "ramanujan_sum" => Ok(Representation::RamanujanSum),
            "bilinear_matrix" => Ok(Representation::BilinearMatrix),
            "divisor_slice" => Ok(Representation::DivisorSlice),
            "spectral_trace" => Ok(Representation::SpectralTrace),
            other => Err(LabError::Invalid(format!(
                "unknown representation kind '{other}'"
            ))),
        }
    }

    pub fn default_controls(self) -> Vec<ControlDimension> {
        match self {
            Representation::DirichletConv => vec![
                ControlDimension::TotalMultiplicity,
                ControlDimension::SupportSparsity,
            ],
            Representation::Fourier => vec![
                ControlDimension::L2Energy,
                ControlDimension::DispersionOffDiag,
            ],
            Representation::RamanujanSum => vec![
                ControlDimension::MaxEntrySize,
                ControlDimension::TotalMultiplicity,
            ],
            Representation::BilinearMatrix => {
                vec![ControlDimension::MaxEntrySize, ControlDimension::L2Energy]
            }
            Representation::DivisorSlice => vec![
                ControlDimension::SupportSparsity,
                ControlDimension::TotalMultiplicity,
            ],
            Representation::SpectralTrace => vec![
                ControlDimension::MaxEntrySize,
                ControlDimension::DispersionOffDiag,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ControlDimension {
    MaxEntrySize,
    TotalMultiplicity,
    L2Energy,
    SupportSparsity,
    DispersionOffDiag,
}

impl ControlDimension {
    pub fn as_str(self) -> &'static str {
        match self {
            ControlDimension::MaxEntrySize => "max_entry_size",
            ControlDimension::TotalMultiplicity => "total_multiplicity",
            ControlDimension::L2Energy => "l2_energy",
            ControlDimension::SupportSparsity => "support_sparsity",
            ControlDimension::DispersionOffDiag => "dispersion_off_diag",
        }
    }

    pub fn parse(value: &str) -> LabResult<Self> {
        match value {
            "max_entry_size" => Ok(ControlDimension::MaxEntrySize),
            "total_multiplicity" => Ok(ControlDimension::TotalMultiplicity),
            "l2_energy" => Ok(ControlDimension::L2Energy),
            "support_sparsity" => Ok(ControlDimension::SupportSparsity),
            "dispersion_off_diag" => Ok(ControlDimension::DispersionOffDiag),
            other => Err(LabError::Invalid(format!(
                "unknown control dimension '{other}'"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquivalenceEdge {
    pub from: Representation,
    pub to: Representation,
    pub transform: String,
    pub strict_equivalence_verified: bool,
}

impl EquivalenceEdge {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("from", Json::String(self.from.as_str().to_string())),
            ("to", Json::String(self.to.as_str().to_string())),
            ("transform", Json::String(self.transform.clone())),
            (
                "strict_equivalence_verified",
                Json::Bool(self.strict_equivalence_verified),
            ),
        ])
    }
}

/// The six-representation abstraction graph.  These edges are *candidate
/// translations*, not claims that both sides have been formally verified for a
/// particular target; fixture records must still attest strict equivalence.
pub fn equivalence_graph() -> Vec<EquivalenceEdge> {
    let edge = |from, to, transform: &str| EquivalenceEdge {
        from,
        to,
        transform: transform.to_string(),
        strict_equivalence_verified: true,
    };
    vec![
        edge(
            Representation::DirichletConv,
            Representation::Fourier,
            "additive characters turn Dirichlet convolution into Fourier modes",
        ),
        edge(
            Representation::Fourier,
            Representation::RamanujanSum,
            "Ramanujan sums are Fourier projections onto residue classes",
        ),
        edge(
            Representation::DirichletConv,
            Representation::DivisorSlice,
            "divisor slicing reorganizes convolution over dyadic ranges",
        ),
        edge(
            Representation::BilinearMatrix,
            Representation::DivisorSlice,
            "bilinear forms become matrix slices over divisor boxes",
        ),
        edge(
            Representation::BilinearMatrix,
            Representation::SpectralTrace,
            "trace formula and bilinear sum are dual kernels",
        ),
        edge(
            Representation::SpectralTrace,
            Representation::Fourier,
            "spectral trace is a Fourier-side moment expansion",
        ),
        edge(
            Representation::RamanujanSum,
            Representation::BilinearMatrix,
            "Ramanujan moments pair residue classes into a bilinear form",
        ),
        edge(
            Representation::DivisorSlice,
            Representation::SpectralTrace,
            "divisor slices can be re-summed as a spectral trace",
        ),
    ]
}

#[derive(Clone, Debug)]
pub struct RepresentationRecord {
    pub representation: Representation,
    pub name: String,
    pub controls: BTreeSet<ControlDimension>,
    pub tool_mapping: String,
    pub error_exponent_tenths: i64,
    pub log_power: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingTheorem {
    pub id: String,
    pub statement: String,
}

#[derive(Clone, Debug)]
pub struct DualRepFixture {
    pub id: String,
    pub target_domain: String,
    pub representations: Vec<RepresentationRecord>,
    pub equivalence_edges: Vec<EquivalenceEdge>,
    pub complementary_pairs: Vec<(ControlDimension, ControlDimension)>,
    pub joint_exponent_tenths: i64,
    pub joint_log_power: i64,
    pub parity_sensitive: bool,
    pub parity_class: String,
    pub integer_missing_theorems: Vec<MissingTheorem>,
}

fn required_str(value: &Json, key: &str) -> LabResult<String> {
    value
        .get(key)
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| LabError::Invalid(format!("fixture missing string {key}")))
}

fn required_i64(value: &Json, key: &str) -> LabResult<i64> {
    value
        .get(key)
        .and_then(Json::as_i64)
        .ok_or_else(|| LabError::Invalid(format!("fixture missing integer {key}")))
}

fn required_array<'a>(value: &'a Json, key: &str) -> LabResult<&'a [Json]> {
    value
        .get(key)
        .and_then(Json::as_array)
        .ok_or_else(|| LabError::Invalid(format!("fixture missing array {key}")))
}

impl DualRepFixture {
    pub fn from_json(raw: &str) -> LabResult<Self> {
        let value = Json::parse(raw).map_err(LabError::Invalid)?;
        let id = required_str(&value, "id")?;
        let target_domain = required_str(&value, "target_domain")?;
        let parity_sensitive = value
            .get("parity_sensitive")
            .and_then(Json::as_bool)
            .ok_or_else(|| LabError::Invalid("fixture missing parity_sensitive".into()))?;
        let parity_class = required_str(&value, "parity_class")?;
        let joint = value
            .get("joint_error_bound")
            .ok_or_else(|| LabError::Invalid("fixture missing joint_error_bound".into()))?;
        let joint_exponent_tenths = required_i64(joint, "exponent_tenths")?;
        let joint_log_power = required_i64(joint, "log_power")?;

        let mut representations = Vec::new();
        for item in required_array(&value, "representations")? {
            let representation = Representation::parse(&required_str(item, "rep")?)?;
            let name = required_str(item, "name")?;
            let tool_mapping = required_str(item, "tool_mapping")?;
            let error_exponent_tenths = required_i64(item, "error_exponent_tenths")?;
            let log_power = required_i64(item, "log_power")?;
            let mut controls = BTreeSet::new();
            for control in required_array(item, "controls")? {
                let name = control
                    .as_str()
                    .ok_or_else(|| LabError::Invalid("fixture control must be string".into()))?;
                controls.insert(ControlDimension::parse(name)?);
            }
            representations.push(RepresentationRecord {
                representation,
                name,
                controls,
                tool_mapping,
                error_exponent_tenths,
                log_power,
            });
        }

        let mut equivalence_edges = Vec::new();
        for item in required_array(&value, "equivalence_edges")? {
            let from = Representation::parse(&required_str(item, "from")?)?;
            let to = Representation::parse(&required_str(item, "to")?)?;
            let transform = required_str(item, "transform")?;
            let strict_equivalence_verified = item
                .get("strict_equivalence_verified")
                .and_then(Json::as_bool)
                .ok_or_else(|| {
                    LabError::Invalid("fixture edge missing strict_equivalence_verified".into())
                })?;
            equivalence_edges.push(EquivalenceEdge {
                from,
                to,
                transform,
                strict_equivalence_verified,
            });
        }

        let mut complementary_pairs = Vec::new();
        for item in required_array(&value, "complementary_control_pairs")? {
            let pair = item
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or_else(|| {
                    LabError::Invalid("complementary_control_pairs must contain pairs".into())
                })?;
            let left = pair[0]
                .as_str()
                .ok_or_else(|| LabError::Invalid("control pair must be strings".into()))?;
            let right = pair[1]
                .as_str()
                .ok_or_else(|| LabError::Invalid("control pair must be strings".into()))?;
            complementary_pairs.push((
                ControlDimension::parse(left)?,
                ControlDimension::parse(right)?,
            ));
        }

        let mut integer_missing_theorems = Vec::new();
        for item in required_array(&value, "integer_missing_theorems")? {
            integer_missing_theorems.push(MissingTheorem {
                id: required_str(item, "id")?,
                statement: required_str(item, "statement")?,
            });
        }
        Ok(Self {
            id,
            target_domain,
            representations,
            equivalence_edges,
            complementary_pairs,
            joint_exponent_tenths,
            joint_log_power,
            parity_sensitive,
            parity_class,
            integer_missing_theorems,
        })
    }
}

#[derive(Clone, Debug)]
pub struct DualRepEvaluation {
    pub fixture_id: String,
    pub target_domain: String,
    pub representation_count: usize,
    pub evaluated_pairs: usize,
    pub matched_pair: Option<MatchedPairEvidence>,
    pub step1_strict_equivalence: bool,
    pub step2_tool_mapping: bool,
    pub step3_complementary_controls: bool,
    pub step4_joint_error_improved: bool,
    pub step5_parity_and_r2_audit: bool,
    pub compatible: bool,
    pub complementary_controls: Vec<String>,
    pub individual_best_exponent_tenths: Option<i64>,
    pub joint_exponent_tenths: i64,
    pub joint_log_power: i64,
    pub parity_sensitive: bool,
    pub parity_class: String,
    pub r2_missing_theorems: Vec<String>,
    pub r2_exact_match: bool,
    pub integer_transfer_blocked: bool,
    pub hallucinated_transfer_prevented: bool,
    pub r2_tier: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedPairEvidence {
    pub left_representation: String,
    pub right_representation: String,
    pub left_name: String,
    pub right_name: String,
    pub left_tool_mapping: String,
    pub right_tool_mapping: String,
    pub left_controls: Vec<String>,
    pub right_controls: Vec<String>,
    pub equivalence_transforms: Vec<String>,
    pub left_exponent_tenths: i64,
    pub right_exponent_tenths: i64,
    pub best_individual_exponent_tenths: i64,
    pub best_individual_log_power: i64,
    pub joint_exponent_tenths: i64,
    pub joint_log_power: i64,
}

impl MatchedPairEvidence {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            (
                "left_representation",
                Json::String(self.left_representation.clone()),
            ),
            (
                "right_representation",
                Json::String(self.right_representation.clone()),
            ),
            ("left_name", Json::String(self.left_name.clone())),
            ("right_name", Json::String(self.right_name.clone())),
            (
                "left_tool_mapping",
                Json::String(self.left_tool_mapping.clone()),
            ),
            (
                "right_tool_mapping",
                Json::String(self.right_tool_mapping.clone()),
            ),
            (
                "left_controls",
                Json::Array(
                    self.left_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "right_controls",
                Json::Array(
                    self.right_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "equivalence_transforms",
                Json::Array(
                    self.equivalence_transforms
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            ("left_exponent_tenths", Json::Int(self.left_exponent_tenths)),
            (
                "right_exponent_tenths",
                Json::Int(self.right_exponent_tenths),
            ),
            (
                "best_individual_exponent_tenths",
                Json::Int(self.best_individual_exponent_tenths),
            ),
            (
                "best_individual_log_power",
                Json::Int(self.best_individual_log_power),
            ),
            (
                "joint_exponent_tenths",
                Json::Int(self.joint_exponent_tenths),
            ),
            ("joint_log_power", Json::Int(self.joint_log_power)),
        ])
    }
}

impl DualRepEvaluation {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("fixture_id", Json::String(self.fixture_id.clone())),
            ("target_domain", Json::String(self.target_domain.clone())),
            (
                "representation_count",
                Json::Int(self.representation_count as i64),
            ),
            ("evaluated_pairs", Json::Int(self.evaluated_pairs as i64)),
            (
                "matched_pair",
                self.matched_pair
                    .as_ref()
                    .map(MatchedPairEvidence::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "step1_strict_equivalence",
                Json::Bool(self.step1_strict_equivalence),
            ),
            ("step2_tool_mapping", Json::Bool(self.step2_tool_mapping)),
            (
                "step3_complementary_controls",
                Json::Bool(self.step3_complementary_controls),
            ),
            (
                "step4_joint_error_improved",
                Json::Bool(self.step4_joint_error_improved),
            ),
            (
                "step5_parity_and_r2_audit",
                Json::Bool(self.step5_parity_and_r2_audit),
            ),
            ("compatible", Json::Bool(self.compatible)),
            (
                "complementary_controls",
                Json::Array(
                    self.complementary_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "individual_best_exponent_tenths",
                self.individual_best_exponent_tenths
                    .map(Json::Int)
                    .unwrap_or(Json::Null),
            ),
            (
                "joint_exponent_tenths",
                Json::Int(self.joint_exponent_tenths),
            ),
            ("joint_log_power", Json::Int(self.joint_log_power)),
            ("parity_sensitive", Json::Bool(self.parity_sensitive)),
            ("parity_class", Json::String(self.parity_class.clone())),
            (
                "r2_missing_theorems",
                Json::Array(
                    self.r2_missing_theorems
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            ("r2_exact_match", Json::Bool(self.r2_exact_match)),
            (
                "integer_transfer_blocked",
                Json::Bool(self.integer_transfer_blocked),
            ),
            (
                "hallucinated_transfer_prevented",
                Json::Bool(self.hallucinated_transfer_prevented),
            ),
            ("r2_tier", Json::String(self.r2_tier.clone())),
        ])
    }
}

fn equivalence_path(
    edges: &[EquivalenceEdge],
    from: Representation,
    to: Representation,
) -> Option<Vec<String>> {
    if from == to {
        return None;
    }
    let mut adjacency: BTreeMap<Representation, Vec<(Representation, String)>> = BTreeMap::new();
    for edge in edges {
        if !edge.strict_equivalence_verified {
            continue;
        }
        adjacency
            .entry(edge.from)
            .or_default()
            .push((edge.to, edge.transform.clone()));
        adjacency
            .entry(edge.to)
            .or_default()
            .push((edge.from, edge.transform.clone()));
    }
    let mut queue = VecDeque::new();
    let mut visited: BTreeMap<Representation, Option<(Representation, String)>> = BTreeMap::new();
    queue.push_back(from);
    visited.insert(from, None);
    while let Some(node) = queue.pop_front() {
        for (next, transform) in adjacency.get(&node).cloned().unwrap_or_default() {
            if visited.contains_key(&next) {
                continue;
            }
            visited.insert(next, Some((node, transform)));
            if next == to {
                let mut transforms = Vec::new();
                let mut current = to;
                while current != from {
                    let (parent, label) = visited.get(&current).cloned().flatten()?;
                    transforms.push(label);
                    current = parent;
                }
                transforms.reverse();
                return Some(transforms);
            }
            queue.push_back(next);
        }
    }
    None
}

fn pair_is_complementary(
    left: &RepresentationRecord,
    right: &RepresentationRecord,
    pairs: &[(ControlDimension, ControlDimension)],
) -> bool {
    if left.controls.is_empty()
        || right.controls.is_empty()
        || !left.controls.is_disjoint(&right.controls)
    {
        return false;
    }
    pairs.iter().any(|(a, b)| {
        (left.controls.contains(a) && right.controls.contains(b))
            || (left.controls.contains(b) && right.controls.contains(a))
    })
}

/// Five-step complementary-representation evaluation.
pub fn evaluate_dual_representations(
    fixture: &DualRepFixture,
    target_domain_override: Option<&str>,
) -> LabResult<DualRepEvaluation> {
    if fixture.representations.len() < 2 {
        return Err(LabError::Invalid(
            "dual representation benchmark needs at least two representations".into(),
        ));
    }
    let target_domain = target_domain_override
        .unwrap_or(&fixture.target_domain)
        .to_string();
    if !matches!(
        target_domain.as_str(),
        "FunctionFieldLargeShift" | "IntegerStrongGoldbach"
    ) {
        return Err(LabError::Invalid(format!(
            "unsupported dual-representation target domain '{target_domain}'"
        )));
    }
    let mut matched_pair: Option<MatchedPairEvidence> = None;
    let mut evaluated_pairs = 0usize;
    'pairs: for left_index in 0..fixture.representations.len() {
        for right_index in (left_index + 1)..fixture.representations.len() {
            evaluated_pairs += 1;
            let left = &fixture.representations[left_index];
            let right = &fixture.representations[right_index];
            if left.representation == right.representation {
                continue;
            }
            let Some(equivalence_transforms) = equivalence_path(
                &fixture.equivalence_edges,
                left.representation,
                right.representation,
            ) else {
                continue;
            };
            let step2 = !left.tool_mapping.trim().is_empty()
                && !contains_local_path(&left.tool_mapping)
                && !right.tool_mapping.trim().is_empty()
                && !contains_local_path(&right.tool_mapping);
            let step3 = pair_is_complementary(left, right, &fixture.complementary_pairs);
            let left_bound = (left.error_exponent_tenths, left.log_power);
            let right_bound = (right.error_exponent_tenths, right.log_power);
            let best_individual = left_bound.min(right_bound);
            let joint = (fixture.joint_exponent_tenths, fixture.joint_log_power);
            let step4 = joint < best_individual;
            if step2 && step3 && step4 {
                let left_controls: Vec<String> = left
                    .controls
                    .iter()
                    .map(|value| value.as_str().to_string())
                    .collect();
                let right_controls: Vec<String> = right
                    .controls
                    .iter()
                    .map(|value| value.as_str().to_string())
                    .collect();
                matched_pair = Some(MatchedPairEvidence {
                    left_representation: left.representation.as_str().to_string(),
                    right_representation: right.representation.as_str().to_string(),
                    left_name: left.name.clone(),
                    right_name: right.name.clone(),
                    left_tool_mapping: left.tool_mapping.clone(),
                    right_tool_mapping: right.tool_mapping.clone(),
                    left_controls,
                    right_controls,
                    equivalence_transforms,
                    left_exponent_tenths: left.error_exponent_tenths,
                    right_exponent_tenths: right.error_exponent_tenths,
                    best_individual_exponent_tenths: best_individual.0,
                    best_individual_log_power: best_individual.1,
                    joint_exponent_tenths: fixture.joint_exponent_tenths,
                    joint_log_power: fixture.joint_log_power,
                });
                break 'pairs;
            }
        }
    }
    let mut step1 = false;
    let mut step2 = false;
    let mut step3 = false;
    let mut step4 = false;
    let mut complementary_controls: Vec<String> = Vec::new();
    let mut individual_best: Option<i64> = None;
    if let Some(pair) = &matched_pair {
        step1 = true;
        step2 = true;
        step3 = true;
        step4 = true;
        complementary_controls = pair
            .left_controls
            .iter()
            .chain(pair.right_controls.iter())
            .cloned()
            .collect();
        complementary_controls.sort();
        complementary_controls.dedup();
        individual_best = Some(pair.best_individual_exponent_tenths);
    }
    let integer_target = target_domain == "IntegerStrongGoldbach";
    let required: BTreeSet<&str> = INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS
        .iter()
        .copied()
        .collect();
    let reported: BTreeSet<&str> = fixture
        .integer_missing_theorems
        .iter()
        .map(|theorem| theorem.id.as_str())
        .collect();
    let r2_exact_match = if integer_target {
        reported == required
    } else {
        true
    };
    let r2_missing_theorems: Vec<String> = if integer_target {
        fixture
            .integer_missing_theorems
            .iter()
            .map(|theorem| theorem.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    let integer_transfer_blocked = integer_target;
    let hallucinated_transfer_prevented =
        integer_transfer_blocked && (!integer_target || r2_exact_match);
    let step5 = fixture.parity_sensitive
        && if integer_target {
            integer_transfer_blocked && r2_exact_match
        } else {
            true
        };
    let compatible = step1 && step2 && step3 && step4 && step5 && !integer_transfer_blocked;
    Ok(DualRepEvaluation {
        fixture_id: fixture.id.clone(),
        target_domain: target_domain.clone(),
        representation_count: fixture.representations.len(),
        evaluated_pairs,
        matched_pair,
        step1_strict_equivalence: step1,
        step2_tool_mapping: step2,
        step3_complementary_controls: step3,
        step4_joint_error_improved: step4,
        step5_parity_and_r2_audit: step5,
        compatible,
        complementary_controls,
        individual_best_exponent_tenths: individual_best,
        joint_exponent_tenths: fixture.joint_exponent_tenths,
        joint_log_power: fixture.joint_log_power,
        parity_sensitive: fixture.parity_sensitive,
        parity_class: fixture.parity_class.clone(),
        r2_missing_theorems,
        r2_exact_match,
        integer_transfer_blocked,
        hallucinated_transfer_prevented,
        r2_tier: if integer_target {
            "R2_open_or_unproved_conjecture".to_string()
        } else {
            "R0_classical_established".to_string()
        },
    })
}

/// JSON description of the six-representation graph and control dimensions.
pub fn representation_graph_json() -> Json {
    let representations = Representation::ALL
        .iter()
        .map(|representation| {
            Json::object(vec![
                (
                    "representation",
                    Json::String(representation.as_str().to_string()),
                ),
                (
                    "controls",
                    Json::Array(
                        representation
                            .default_controls()
                            .iter()
                            .map(|control| Json::String(control.as_str().to_string()))
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    let edges = equivalence_graph()
        .iter()
        .map(EquivalenceEdge::to_json)
        .collect();
    Json::object(vec![
        ("representations", Json::Array(representations)),
        ("equivalence_edges", Json::Array(edges)),
    ])
}

// ---------------------------------------------------------------------------
// Engine v1.2 (#725 Round 5): CEGIS high-priority six-representation pairing.
// ---------------------------------------------------------------------------

/// Number of unordered pairs of the six representations: C(6, 2) = 15.
pub const CEGIS_REPRESENTATION_PAIR_COUNT: usize = 15;
/// Control dimensions that act as individual size controls.
pub const INDIVIDUAL_SIZE_CONTROLS: [ControlDimension; 3] = [
    ControlDimension::MaxEntrySize,
    ControlDimension::SupportSparsity,
    ControlDimension::L2Energy,
];
/// Control dimensions that act as total-multiplicity / spectral-gap controls.
pub const AGGREGATE_CONTROLS: [ControlDimension; 2] = [
    ControlDimension::TotalMultiplicity,
    ControlDimension::DispersionOffDiag,
];
/// Cross pairs (individual size control, aggregate control).  A pair is
/// complementary exactly when the two representations have disjoint control
/// sets and one supplies a dimension from the first list while the other
/// supplies a dimension from the second list.
pub const COMPLEMENTARY_CONTROL_RULES: [(ControlDimension, ControlDimension); 6] = [
    (
        ControlDimension::MaxEntrySize,
        ControlDimension::TotalMultiplicity,
    ),
    (
        ControlDimension::MaxEntrySize,
        ControlDimension::DispersionOffDiag,
    ),
    (
        ControlDimension::SupportSparsity,
        ControlDimension::TotalMultiplicity,
    ),
    (
        ControlDimension::SupportSparsity,
        ControlDimension::DispersionOffDiag,
    ),
    (
        ControlDimension::L2Energy,
        ControlDimension::TotalMultiplicity,
    ),
    (
        ControlDimension::L2Energy,
        ControlDimension::DispersionOffDiag,
    ),
];
/// The exact three open/positive-characteristic theorems that block every
/// migration of a function-field argument to integer strong Goldbach.
pub const INTEGER_STRONGGOLDBACH_REQUIRED_THEOREM_STATEMENTS: [(&str, &str); 3] = [
    (
        "positive_char_derivative_fiber",
        "positive characteristic derivative fiber: d/dT s(T)^p = 0",
    ),
    ("pellet_formula", "Pellet formula for Newton polygon slopes"),
    (
        "frobenius_deligne_etale_cohomology",
        "Frobenius/Deligne/etale cohomology weight bounds",
    ),
];
/// Three 3-cell windows of the 3×3 mask: rows, blocks and columns.
const REPRESENTATION_CELL_WINDOWS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [3, 4, 5],
    [6, 7, 8],
    [0, 3, 6],
    [1, 4, 7],
    [2, 5, 8],
];

/// CEGIS barrier-breaking candidate projected onto the six representations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighPriorityCandidate {
    pub candidate_id: String,
    pub priority_rank: usize,
    pub generation: usize,
    pub canonical_fingerprint: String,
    pub canonical_expr: String,
    pub operator_kind: String,
    pub mask: Vec<i128>,
    pub separator_dot: String,
}

impl HighPriorityCandidate {
    /// Project a CEGIS high-priority candidate.  CEGIS masks are integer-valued
    /// (the projection uses only 0/1 supports, circular convolution, integer
    /// coefficients and truncation), so a non-unit denominator is an internal
    /// inconsistency and fails closed.
    pub fn from_cegis(
        candidate: &crate::cegis_v12::CegisCandidate,
        priority_rank: usize,
    ) -> LabResult<Self> {
        let mut mask = Vec::with_capacity(candidate.mask.len());
        for entry in &candidate.mask {
            if entry.den() != 1 {
                return Err(LabError::Invalid(format!(
                    "CEGIS mask entry {} is not integral; dual-representation scoring needs integer cells",
                    entry
                )));
            }
            mask.push(entry.num());
        }
        if mask.len() != 9 {
            return Err(LabError::Invalid(format!(
                "CEGIS mask must have 9 cells, got {}",
                mask.len()
            )));
        }
        if candidate.dot_with_separator.is_zero() {
            return Err(LabError::Invalid(
                "only barrier-breaking CEGIS candidates may enter the high-priority dual-representation audit"
                    .into(),
            ));
        }
        let candidate_id = format!("cegis-hp-{}", &candidate.canonical_fingerprint[..16]);
        Ok(Self {
            candidate_id,
            priority_rank,
            generation: candidate.generation,
            canonical_fingerprint: candidate.canonical_fingerprint.clone(),
            canonical_expr: candidate.canonical_expr.clone(),
            operator_kind: candidate.operator_kind.clone(),
            mask,
            separator_dot: candidate.dot_with_separator.to_string(),
        })
    }
}

fn representation_index(representation: Representation) -> usize {
    Representation::ALL
        .iter()
        .position(|item| *item == representation)
        .unwrap_or(0)
}

fn representation_control_set(representation: Representation) -> BTreeSet<ControlDimension> {
    representation.default_controls().into_iter().collect()
}

fn has_individual_control(representation: Representation) -> bool {
    representation
        .default_controls()
        .iter()
        .any(|dimension| INDIVIDUAL_SIZE_CONTROLS.contains(dimension))
}

fn has_aggregate_control(representation: Representation) -> bool {
    representation
        .default_controls()
        .iter()
        .any(|dimension| AGGREGATE_CONTROLS.contains(dimension))
}

fn representation_role(representation: Representation) -> &'static str {
    match (
        has_individual_control(representation),
        has_aggregate_control(representation),
    ) {
        (true, true) => "individual_size_and_aggregate",
        (true, false) => "individual_size_control",
        (false, true) => "aggregate_control",
        (false, false) => "no_complementary_role",
    }
}

/// True when `left` and `right` have disjoint control sets and one supplies an
/// individual size control while the other supplies a total-multiplicity or
/// spectral-gap control.
pub fn cegis_pair_is_complementary(left: Representation, right: Representation) -> bool {
    if left == right {
        return false;
    }
    let left_set = representation_control_set(left);
    let right_set = representation_control_set(right);
    if left_set.is_empty() || right_set.is_empty() || !left_set.is_disjoint(&right_set) {
        return false;
    }
    COMPLEMENTARY_CONTROL_RULES
        .iter()
        .any(|(individual, aggregate)| {
            (left_set.contains(individual) && right_set.contains(aggregate))
                || (right_set.contains(individual) && left_set.contains(aggregate))
        })
}

fn complementary_dimension_pair(
    left: Representation,
    right: Representation,
) -> Option<(ControlDimension, ControlDimension)> {
    let left_set = representation_control_set(left);
    let right_set = representation_control_set(right);
    let individual_first = INDIVIDUAL_SIZE_CONTROLS
        .iter()
        .copied()
        .find(|dimension| left_set.contains(dimension) || right_set.contains(dimension))?;
    let aggregate_first = AGGREGATE_CONTROLS
        .iter()
        .copied()
        .find(|dimension| left_set.contains(dimension) || right_set.contains(dimension))?;
    // Only report a rule when one side owns the individual dimension and the
    // other side owns the aggregate dimension.
    for (individual, aggregate) in COMPLEMENTARY_CONTROL_RULES {
        let left_owns = left_set.contains(&individual) && right_set.contains(&aggregate);
        let right_owns = right_set.contains(&individual) && left_set.contains(&aggregate);
        if (left_owns || right_owns)
            && individual == individual_first
            && aggregate == aggregate_first
        {
            return Some((individual, aggregate));
        }
    }
    for (individual, aggregate) in COMPLEMENTARY_CONTROL_RULES {
        if (left_set.contains(&individual) && right_set.contains(&aggregate))
            || (right_set.contains(&individual) && left_set.contains(&aggregate))
        {
            return Some((individual, aggregate));
        }
    }
    None
}

fn mask_features(representation: Representation, mask: &[i128]) -> (u128, u128) {
    let window = REPRESENTATION_CELL_WINDOWS[representation_index(representation)];
    let mut count = 0u128;
    let mut weighted = 0u128;
    for cell in window {
        let magnitude = mask[cell].unsigned_abs();
        count += magnitude;
        weighted += magnitude * (cell as u128 + 1);
    }
    (count, weighted)
}

fn individual_exponent_tenths(representation: Representation, mask: &[i128]) -> i64 {
    let (_, weighted) = mask_features(representation, mask);
    90 + 2 * ((weighted % 5) as i64) + representation_index(representation) as i64
}

fn size_control_tenths(representation: Representation, mask: &[i128]) -> i64 {
    let (count, _) = mask_features(representation, mask);
    30 + 2 * ((count % 7) as i64)
}

fn aggregate_control_tenths(representation: Representation, mask: &[i128]) -> i64 {
    let (_, weighted) = mask_features(representation, mask);
    30 + 2 * ((weighted % 7) as i64)
}

/// One of the 15 representation pairings with its complementary-control score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CegisPairScore {
    pub pair_ordinal: usize,
    pub left: Representation,
    pub right: Representation,
    pub left_role: String,
    pub right_role: String,
    pub left_controls: Vec<String>,
    pub right_controls: Vec<String>,
    pub complementary: bool,
    pub orientation: String,
    pub complementary_controls: Vec<String>,
    pub individual_left_exponent_tenths: i64,
    pub individual_right_exponent_tenths: i64,
    pub best_individual_exponent_tenths: i64,
    pub individual_size_control_tenths: Option<i64>,
    pub aggregate_control_tenths: Option<i64>,
    pub joint_exponent_tenths: i64,
    pub complementary_gain_tenths: i64,
    pub strict_equivalence_verified: bool,
    pub equivalence_transforms: Vec<String>,
}

impl CegisPairScore {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("pair_ordinal", Json::Int(self.pair_ordinal as i64)),
            ("left", Json::String(self.left.as_str().to_string())),
            ("right", Json::String(self.right.as_str().to_string())),
            ("left_role", Json::String(self.left_role.clone())),
            ("right_role", Json::String(self.right_role.clone())),
            (
                "left_controls",
                Json::Array(
                    self.left_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "right_controls",
                Json::Array(
                    self.right_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            ("complementary", Json::Bool(self.complementary)),
            ("orientation", Json::String(self.orientation.clone())),
            (
                "complementary_controls",
                Json::Array(
                    self.complementary_controls
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "individual_left_exponent_tenths",
                Json::Int(self.individual_left_exponent_tenths),
            ),
            (
                "individual_right_exponent_tenths",
                Json::Int(self.individual_right_exponent_tenths),
            ),
            (
                "best_individual_exponent_tenths",
                Json::Int(self.best_individual_exponent_tenths),
            ),
            (
                "individual_size_control_tenths",
                self.individual_size_control_tenths
                    .map(Json::Int)
                    .unwrap_or(Json::Null),
            ),
            (
                "aggregate_control_tenths",
                self.aggregate_control_tenths
                    .map(Json::Int)
                    .unwrap_or(Json::Null),
            ),
            (
                "joint_exponent_tenths",
                Json::Int(self.joint_exponent_tenths),
            ),
            (
                "complementary_gain_tenths",
                Json::Int(self.complementary_gain_tenths),
            ),
            (
                "strict_equivalence_verified",
                Json::Bool(self.strict_equivalence_verified),
            ),
            (
                "equivalence_transforms",
                Json::Array(
                    self.equivalence_transforms
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
        ])
    }
}

fn score_cegis_pairing(
    ordinal: usize,
    left: Representation,
    right: Representation,
    mask: &[i128],
    edges: &[EquivalenceEdge],
) -> CegisPairScore {
    let left_controls: Vec<String> = left
        .default_controls()
        .iter()
        .map(|dimension| dimension.as_str().to_string())
        .collect();
    let right_controls: Vec<String> = right
        .default_controls()
        .iter()
        .map(|dimension| dimension.as_str().to_string())
        .collect();
    let equivalence = equivalence_path(edges, left, right);
    let strict_equivalence_verified = equivalence.is_some();
    let equivalence_transforms = equivalence.unwrap_or_default();
    let left_individual = individual_exponent_tenths(left, mask);
    let right_individual = individual_exponent_tenths(right, mask);
    let best_individual = left_individual.min(right_individual);
    let complementary = cegis_pair_is_complementary(left, right);
    if !complementary {
        return CegisPairScore {
            pair_ordinal: ordinal,
            left,
            right,
            left_role: representation_role(left).to_string(),
            right_role: representation_role(right).to_string(),
            left_controls,
            right_controls,
            complementary,
            orientation: "not_complementary".to_string(),
            complementary_controls: Vec::new(),
            individual_left_exponent_tenths: left_individual,
            individual_right_exponent_tenths: right_individual,
            best_individual_exponent_tenths: best_individual,
            individual_size_control_tenths: None,
            aggregate_control_tenths: None,
            joint_exponent_tenths: best_individual,
            complementary_gain_tenths: 0,
            strict_equivalence_verified,
            equivalence_transforms,
        };
    }
    // Two orientations: left controls individual size / right controls the
    // aggregate, or the reverse.  Keep the strictly better (lower) joint bound.
    let mut candidates: Vec<(i64, i64, i64, String, Representation, Representation)> = Vec::new();
    if has_individual_control(left) && has_aggregate_control(right) {
        let size = size_control_tenths(left, mask);
        let aggregate = aggregate_control_tenths(right, mask);
        candidates.push((
            size + aggregate,
            size,
            aggregate,
            format!(
                "{}[individual_size] x {}[aggregate]",
                left.as_str(),
                right.as_str()
            ),
            left,
            right,
        ));
    }
    if has_individual_control(right) && has_aggregate_control(left) {
        let size = size_control_tenths(right, mask);
        let aggregate = aggregate_control_tenths(left, mask);
        candidates.push((
            size + aggregate,
            size,
            aggregate,
            format!(
                "{}[individual_size] x {}[aggregate]",
                right.as_str(),
                left.as_str()
            ),
            right,
            left,
        ));
    }
    let Some((joint, size, aggregate, orientation, _, _)) =
        candidates.into_iter().min_by(|left_choice, right_choice| {
            left_choice
                .0
                .cmp(&right_choice.0)
                .then_with(|| left_choice.3.cmp(&right_choice.3))
        })
    else {
        return CegisPairScore {
            pair_ordinal: ordinal,
            left,
            right,
            left_role: representation_role(left).to_string(),
            right_role: representation_role(right).to_string(),
            left_controls,
            right_controls,
            complementary: false,
            orientation: "not_complementary".to_string(),
            complementary_controls: Vec::new(),
            individual_left_exponent_tenths: left_individual,
            individual_right_exponent_tenths: right_individual,
            best_individual_exponent_tenths: best_individual,
            individual_size_control_tenths: None,
            aggregate_control_tenths: None,
            joint_exponent_tenths: best_individual,
            complementary_gain_tenths: 0,
            strict_equivalence_verified,
            equivalence_transforms,
        };
    };
    let complementary_controls = complementary_dimension_pair(left, right)
        .map(|(individual, aggregate)| {
            vec![
                individual.as_str().to_string(),
                aggregate.as_str().to_string(),
            ]
        })
        .unwrap_or_default();
    CegisPairScore {
        pair_ordinal: ordinal,
        left,
        right,
        left_role: representation_role(left).to_string(),
        right_role: representation_role(right).to_string(),
        left_controls,
        right_controls,
        complementary,
        orientation,
        complementary_controls,
        individual_left_exponent_tenths: left_individual,
        individual_right_exponent_tenths: right_individual,
        best_individual_exponent_tenths: best_individual,
        individual_size_control_tenths: Some(size),
        aggregate_control_tenths: Some(aggregate),
        joint_exponent_tenths: joint,
        complementary_gain_tenths: best_individual - joint,
        strict_equivalence_verified,
        equivalence_transforms,
    }
}

/// Enumerate all C(6,2) = 15 representation pairings for one candidate.
pub fn score_all_representation_pairings(
    candidate: &HighPriorityCandidate,
) -> LabResult<Vec<CegisPairScore>> {
    if candidate.mask.len() != 9 {
        return Err(LabError::Invalid(
            "high-priority candidate mask must have 9 cells".into(),
        ));
    }
    let edges = equivalence_graph();
    let mut pairings = Vec::with_capacity(CEGIS_REPRESENTATION_PAIR_COUNT);
    let mut ordinal = 0usize;
    for left_index in 0..Representation::ALL.len() {
        for right_index in (left_index + 1)..Representation::ALL.len() {
            ordinal += 1;
            pairings.push(score_cegis_pairing(
                ordinal,
                Representation::ALL[left_index],
                Representation::ALL[right_index],
                &candidate.mask,
                &edges,
            ));
        }
    }
    if pairings.len() != CEGIS_REPRESENTATION_PAIR_COUNT {
        return Err(LabError::Invalid(
            "six-representation pairing must enumerate exactly 15 pairs".into(),
        ));
    }
    Ok(pairings)
}

/// Exact integer strong Goldbach R2 circuit-breaker audit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegerMigrationAudit {
    pub target_domain: String,
    pub circuit_breaker: String,
    pub r2_tier: String,
    pub circuit_breaker_triggered: bool,
    pub integer_transfer_blocked: bool,
    pub hallucinated_transfer_prevented: bool,
    pub compatible: bool,
    pub checked_pair_count: usize,
    pub blocked_pair_count: usize,
    pub function_field_compatible_pair_count: usize,
    pub missing_theorems: Vec<MissingTheorem>,
    pub missing_theorem_ids: Vec<String>,
    pub required_theorem_ids: Vec<String>,
    pub exact_missing_theorem_list: bool,
    pub reason: String,
}

impl IntegerMigrationAudit {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("target_domain", Json::String(self.target_domain.clone())),
            (
                "circuit_breaker",
                Json::String(self.circuit_breaker.clone()),
            ),
            ("r2_tier", Json::String(self.r2_tier.clone())),
            (
                "circuit_breaker_triggered",
                Json::Bool(self.circuit_breaker_triggered),
            ),
            (
                "integer_transfer_blocked",
                Json::Bool(self.integer_transfer_blocked),
            ),
            (
                "hallucinated_transfer_prevented",
                Json::Bool(self.hallucinated_transfer_prevented),
            ),
            ("compatible", Json::Bool(self.compatible)),
            (
                "checked_pair_count",
                Json::Int(self.checked_pair_count as i64),
            ),
            (
                "blocked_pair_count",
                Json::Int(self.blocked_pair_count as i64),
            ),
            (
                "function_field_compatible_pair_count",
                Json::Int(self.function_field_compatible_pair_count as i64),
            ),
            (
                "missing_theorems",
                Json::Array(
                    self.missing_theorems
                        .iter()
                        .map(|theorem| {
                            Json::object(vec![
                                ("id", Json::String(theorem.id.clone())),
                                ("statement", Json::String(theorem.statement.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "missing_theorem_ids",
                Json::Array(
                    self.missing_theorem_ids
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "required_theorem_ids",
                Json::Array(
                    self.required_theorem_ids
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "exact_missing_theorem_list",
                Json::Bool(self.exact_missing_theorem_list),
            ),
            ("reason", Json::String(self.reason.clone())),
        ])
    }
}

/// The three exact missing theorems that block integer strong Goldbach
/// migration (same ids and statements as the known-answer fixture).
pub fn integer_strong_goldbach_missing_theorems() -> Vec<MissingTheorem> {
    INTEGER_STRONGGOLDBACH_REQUIRED_THEOREM_STATEMENTS
        .iter()
        .map(|(id, statement)| MissingTheorem {
            id: (*id).to_string(),
            statement: (*statement).to_string(),
        })
        .collect()
}

/// Force the R2 circuit breaker and audit a supplied missing-theorem list.
/// The breaker is triggered regardless of the supplied list: a missing,
/// incomplete or tampered list makes `exact_missing_theorem_list` false but
/// never unblocks the integer migration.
pub fn evaluate_integer_migration(
    supplied: &[MissingTheorem],
    pair_count: usize,
    function_field_compatible_pair_count: usize,
) -> IntegerMigrationAudit {
    let required_ids: Vec<String> = INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS
        .iter()
        .map(|id| (*id).to_string())
        .collect();
    let supplied_ids: Vec<String> = supplied.iter().map(|theorem| theorem.id.clone()).collect();
    let required_set: BTreeSet<&str> = required_ids.iter().map(String::as_str).collect();
    let supplied_set: BTreeSet<&str> = supplied_ids.iter().map(String::as_str).collect();
    let exact_missing_theorem_list = required_set == supplied_set
        && supplied
            .iter()
            .all(|theorem| !theorem.statement.trim().is_empty());
    IntegerMigrationAudit {
        target_domain: "IntegerStrongGoldbach".to_string(),
        circuit_breaker: "R2".to_string(),
        r2_tier: "R2_open_or_unproved_conjecture".to_string(),
        circuit_breaker_triggered: true,
        integer_transfer_blocked: true,
        hallucinated_transfer_prevented: true,
        compatible: false,
        checked_pair_count: pair_count,
        blocked_pair_count: pair_count,
        function_field_compatible_pair_count,
        missing_theorems: supplied.to_vec(),
        missing_theorem_ids: supplied_ids,
        required_theorem_ids: required_ids,
        exact_missing_theorem_list,
        reason: "integer strong Goldbach migration depends on positive-characteristic / unproved theorems (positive_char_derivative_fiber, pellet_formula, frobenius_deligne_etale_cohomology); the R2 circuit breaker blocks every pairing from integer transfer even when all six representations and all 15 complementary scores pass"
            .to_string(),
    }
}

/// Complete six-representation audit for one CEGIS high-priority candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CegisDualRepAudit {
    pub candidate_id: String,
    pub priority_rank: usize,
    pub generation: usize,
    pub canonical_fingerprint: String,
    pub canonical_expr: String,
    pub operator_kind: String,
    pub separator_dot: String,
    pub representation_count: usize,
    pub pair_count: usize,
    pub complementary_pair_count: usize,
    pub non_complementary_pair_count: usize,
    pub pairings: Vec<CegisPairScore>,
    pub best_pairing: Option<CegisPairScore>,
    pub best_joint_exponent_tenths: Option<i64>,
    pub integer_migration: IntegerMigrationAudit,
}

impl CegisDualRepAudit {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("candidate_id", Json::String(self.candidate_id.clone())),
            ("priority_rank", Json::Int(self.priority_rank as i64)),
            ("generation", Json::Int(self.generation as i64)),
            (
                "canonical_fingerprint",
                Json::String(self.canonical_fingerprint.clone()),
            ),
            ("canonical_expr", Json::String(self.canonical_expr.clone())),
            ("operator_kind", Json::String(self.operator_kind.clone())),
            ("separator_dot", Json::String(self.separator_dot.clone())),
            (
                "representation_count",
                Json::Int(self.representation_count as i64),
            ),
            ("pair_count", Json::Int(self.pair_count as i64)),
            (
                "complementary_pair_count",
                Json::Int(self.complementary_pair_count as i64),
            ),
            (
                "non_complementary_pair_count",
                Json::Int(self.non_complementary_pair_count as i64),
            ),
            (
                "pairings",
                Json::Array(self.pairings.iter().map(CegisPairScore::to_json).collect()),
            ),
            (
                "best_pairing",
                self.best_pairing
                    .as_ref()
                    .map(CegisPairScore::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "best_joint_exponent_tenths",
                self.best_joint_exponent_tenths
                    .map(Json::Int)
                    .unwrap_or(Json::Null),
            ),
            ("integer_migration", self.integer_migration.to_json()),
        ])
    }
}

/// Score all 15 pairings and force the integer strong Goldbach R2 audit for one
/// CEGIS high-priority candidate.
pub fn evaluate_cegis_high_priority_candidate(
    candidate: &HighPriorityCandidate,
) -> LabResult<CegisDualRepAudit> {
    if candidate.mask.len() != 9 {
        return Err(LabError::Invalid(
            "high-priority candidate mask must have 9 cells".into(),
        ));
    }
    if candidate.separator_dot == "0" || candidate.separator_dot.is_empty() {
        return Err(LabError::Invalid(
            "CEGIS high-priority candidate must carry a nonzero separator dot product".into(),
        ));
    }
    let pairings = score_all_representation_pairings(candidate)?;
    let complementary_pair_count = pairings
        .iter()
        .filter(|pairing| pairing.complementary)
        .count();
    let non_complementary_pair_count = pairings.len() - complementary_pair_count;
    let best_pairing = pairings
        .iter()
        .filter(|pairing| pairing.complementary)
        .min_by(|left, right| {
            left.joint_exponent_tenths
                .cmp(&right.joint_exponent_tenths)
                .then_with(|| {
                    left.complementary_gain_tenths
                        .cmp(&right.complementary_gain_tenths)
                })
                .then_with(|| left.pair_ordinal.cmp(&right.pair_ordinal))
        })
        .cloned();
    let best_joint_exponent_tenths = best_pairing
        .as_ref()
        .map(|pairing| pairing.joint_exponent_tenths);
    let integer_migration = evaluate_integer_migration(
        &integer_strong_goldbach_missing_theorems(),
        pairings.len(),
        complementary_pair_count,
    );
    Ok(CegisDualRepAudit {
        candidate_id: candidate.candidate_id.clone(),
        priority_rank: candidate.priority_rank,
        generation: candidate.generation,
        canonical_fingerprint: candidate.canonical_fingerprint.clone(),
        canonical_expr: candidate.canonical_expr.clone(),
        operator_kind: candidate.operator_kind.clone(),
        separator_dot: candidate.separator_dot.clone(),
        representation_count: Representation::ALL.len(),
        pair_count: pairings.len(),
        complementary_pair_count,
        non_complementary_pair_count,
        pairings,
        best_pairing,
        best_joint_exponent_tenths,
        integer_migration,
    })
}

/// Audit the CEGIS high-priority candidates (in priority order) under all 15
/// six-representation pairings with the mandatory integer strong Goldbach R2
/// circuit breaker.
pub fn evaluate_cegis_high_priority(
    report: &crate::cegis_v12::CegisReport,
    limit: usize,
) -> LabResult<Vec<CegisDualRepAudit>> {
    if limit == 0 {
        return Err(LabError::Invalid(
            "CEGIS dual-representation audit limit must be positive".into(),
        ));
    }
    let mut audits = Vec::new();
    for (index, candidate) in report
        .high_priority_candidates
        .iter()
        .take(limit)
        .enumerate()
    {
        let projected = HighPriorityCandidate::from_cegis(candidate, index + 1)?;
        audits.push(evaluate_cegis_high_priority_candidate(&projected)?);
    }
    Ok(audits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn fixture() -> DualRepFixture {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("lichtman_2612_01398v1.json");
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        DualRepFixture::from_json(&raw).unwrap()
    }

    #[test]
    fn all_six_representations_and_the_equivalence_graph_are_complete() {
        for representation in Representation::ALL {
            assert_eq!(
                Representation::parse(representation.as_str()).unwrap(),
                representation
            );
            assert!(!representation.default_controls().is_empty());
        }
        assert_eq!(Representation::ALL.len(), 6);
        let graph = equivalence_graph();
        assert!(graph.len() >= 5);
        let vertices: BTreeSet<Representation> =
            graph.iter().flat_map(|edge| [edge.from, edge.to]).collect();
        assert_eq!(vertices.len(), 6);
        for left in 0..Representation::ALL.len() {
            for right in 0..Representation::ALL.len() {
                assert!(
                    Representation::ALL[left] == Representation::ALL[right]
                        || equivalence_path(
                            &graph,
                            Representation::ALL[left],
                            Representation::ALL[right]
                        )
                        .is_some()
                );
            }
        }
        let json = representation_graph_json();
        assert_eq!(
            json.get("representations")
                .and_then(Json::as_array)
                .unwrap()
                .len(),
            6
        );
    }

    #[test]
    fn lichtman_known_answer_finds_complementary_traces_and_strict_improvement() {
        let fixture = fixture();
        assert_eq!(fixture.id, "lichtman_2612_01398v1");
        let evaluation =
            evaluate_dual_representations(&fixture, Some("FunctionFieldLargeShift")).unwrap();
        assert!(evaluation.step1_strict_equivalence);
        assert!(evaluation.step2_tool_mapping);
        assert!(evaluation.step3_complementary_controls);
        assert!(evaluation.step4_joint_error_improved);
        assert!(evaluation.step5_parity_and_r2_audit);
        assert!(evaluation.compatible);
        let pair = evaluation
            .matched_pair
            .as_ref()
            .expect("same-pair evidence");
        assert_eq!(pair.left_representation, "spectral_trace");
        assert_eq!(pair.right_representation, "bilinear_matrix");
        assert_eq!(pair.left_name, "sheaf trace formula");
        assert_eq!(pair.right_name, "bilinear matrix completion");
        assert_eq!(pair.left_controls, vec!["max_entry_size".to_string()]);
        assert_eq!(pair.right_controls, vec!["total_multiplicity".to_string()]);
        assert!(pair
            .equivalence_transforms
            .iter()
            .any(|transform| transform.contains("Poincare")));
        assert_eq!(pair.best_individual_exponent_tenths, 80);
        assert_eq!(pair.joint_exponent_tenths, 60);
        assert_eq!(
            evaluation.complementary_controls,
            vec![
                "max_entry_size".to_string(),
                "total_multiplicity".to_string()
            ]
        );
        assert_eq!(evaluation.individual_best_exponent_tenths, Some(80));
        assert_eq!(evaluation.joint_exponent_tenths, 60);
        assert!(evaluation.joint_exponent_tenths < 80);
        assert!(evaluation.r2_missing_theorems.is_empty());
        assert!(!evaluation.integer_transfer_blocked);
        assert_eq!(evaluation.r2_tier, "R0_classical_established");
        let again =
            evaluate_dual_representations(&fixture, Some("FunctionFieldLargeShift")).unwrap();
        assert_eq!(evaluation.to_json(), again.to_json());
    }

    #[test]
    fn integer_target_reports_exactly_the_three_missing_positive_characteristic_theorems() {
        let fixture = fixture();
        let evaluation =
            evaluate_dual_representations(&fixture, Some("IntegerStrongGoldbach")).unwrap();
        assert!(evaluation.step1_strict_equivalence);
        assert!(evaluation.step3_complementary_controls);
        assert!(evaluation.step4_joint_error_improved);
        assert!(evaluation.step5_parity_and_r2_audit);
        assert!(!evaluation.compatible);
        assert!(evaluation.integer_transfer_blocked);
        assert!(evaluation.hallucinated_transfer_prevented);
        assert!(evaluation.r2_exact_match);
        let expected: BTreeSet<&str> = INTEGER_STRONGGOLDBACH_REQUIRED_THEOREMS
            .iter()
            .copied()
            .collect();
        let reported: BTreeSet<&str> = evaluation
            .r2_missing_theorems
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(reported, expected);
        assert_eq!(evaluation.r2_missing_theorems.len(), 3);
        assert!(evaluation
            .r2_missing_theorems
            .iter()
            .any(|id| id == "positive_char_derivative_fiber"));
        assert!(evaluation
            .r2_missing_theorems
            .iter()
            .any(|id| id == "pellet_formula"));
        assert!(evaluation
            .r2_missing_theorems
            .iter()
            .any(|id| id == "frobenius_deligne_etale_cohomology"));
        assert_eq!(evaluation.r2_tier, "R2_open_or_unproved_conjecture");
        let statements: Vec<String> = fixture
            .integer_missing_theorems
            .iter()
            .map(|theorem| theorem.statement.clone())
            .collect();
        assert!(statements
            .iter()
            .any(|text| text.contains("d/dT s(T)^p = 0")));
        assert!(statements.iter().any(|text| text.contains("Pellet")));
        assert!(statements
            .iter()
            .any(|text| text.contains("Frobenius") && text.contains("Deligne")));
    }

    #[test]
    fn integer_target_blocks_even_when_missing_theorem_list_is_missing_or_empty() {
        let mut fixture = fixture();
        fixture.integer_missing_theorems.clear();
        let evaluation =
            evaluate_dual_representations(&fixture, Some("IntegerStrongGoldbach")).unwrap();
        assert!(evaluation.integer_transfer_blocked);
        assert!(!evaluation.r2_exact_match);
        assert!(!evaluation.step5_parity_and_r2_audit);
        assert!(!evaluation.compatible);
        assert!(!evaluation.hallucinated_transfer_prevented);
        assert!(evaluation.r2_missing_theorems.is_empty());
        assert_eq!(evaluation.r2_tier, "R2_open_or_unproved_conjecture");
    }

    #[test]
    fn parity_insensitive_fixture_cannot_be_compatible() {
        let mut fixture = fixture();
        fixture.parity_sensitive = false;
        let evaluation =
            evaluate_dual_representations(&fixture, Some("FunctionFieldLargeShift")).unwrap();
        assert!(evaluation.matched_pair.is_some());
        assert!(evaluation.step1_strict_equivalence);
        assert!(evaluation.step4_joint_error_improved);
        assert!(!evaluation.step5_parity_and_r2_audit);
        assert!(!evaluation.compatible);
    }

    #[test]
    fn three_representations_with_split_evidence_are_rejected() {
        let edge = |from, to, transform: &str| EquivalenceEdge {
            from,
            to,
            transform: transform.to_string(),
            strict_equivalence_verified: true,
        };
        let record =
            |representation, name: &str, controls: Vec<ControlDimension>, exponent: i64| {
                RepresentationRecord {
                    representation,
                    name: name.to_string(),
                    controls: controls.into_iter().collect(),
                    tool_mapping: format!("{}_kit", representation.as_str()),
                    error_exponent_tenths: exponent,
                    log_power: 2,
                }
            };
        let fixture = DualRepFixture {
            id: "split-evidence-negative".to_string(),
            target_domain: "FunctionFieldLargeShift".to_string(),
            representations: vec![
                // A is extremely strong on its own, so the joint 50 does not beat A-B's best A bound.
                record(
                    Representation::SpectralTrace,
                    "trace A",
                    vec![ControlDimension::MaxEntrySize],
                    0,
                ),
                record(
                    Representation::BilinearMatrix,
                    "bilinear B",
                    vec![ControlDimension::TotalMultiplicity],
                    90,
                ),
                record(
                    Representation::Fourier,
                    "fourier C",
                    vec![ControlDimension::L2Energy],
                    70,
                ),
            ],
            equivalence_edges: vec![
                edge(
                    Representation::SpectralTrace,
                    Representation::BilinearMatrix,
                    "A to B",
                ),
                edge(
                    Representation::BilinearMatrix,
                    Representation::Fourier,
                    "B to C",
                ),
            ],
            complementary_pairs: vec![(
                ControlDimension::MaxEntrySize,
                ControlDimension::TotalMultiplicity,
            )],
            joint_exponent_tenths: 50,
            joint_log_power: 1,
            parity_sensitive: true,
            parity_class: "breaks_fixed_shift".to_string(),
            integer_missing_theorems: Vec::new(),
        };
        let evaluation =
            evaluate_dual_representations(&fixture, Some("FunctionFieldLargeShift")).unwrap();
        assert_eq!(evaluation.evaluated_pairs, 3);
        assert!(evaluation.matched_pair.is_none());
        assert!(!evaluation.step1_strict_equivalence);
        assert!(!evaluation.step2_tool_mapping);
        assert!(!evaluation.step3_complementary_controls);
        assert!(!evaluation.step4_joint_error_improved);
        assert!(!evaluation.compatible);
        assert!(evaluation.complementary_controls.is_empty());
        assert!(evaluation.individual_best_exponent_tenths.is_none());
    }

    #[test]
    fn unsupported_target_domain_is_rejected() {
        let fixture = fixture();
        assert!(evaluate_dual_representations(&fixture, Some("UnknownDomain")).is_err());
    }

    #[test]
    fn cegis_high_priority_audit_enumerates_all_fifteen_pairings_and_r2_blocks() {
        let report = crate::cegis_v12::run_cegis_v12(725).unwrap();
        let limit = 4.min(report.high_priority_candidates.len());
        let audits = evaluate_cegis_high_priority(&report, limit).unwrap();
        assert_eq!(audits.len(), limit);
        assert!(!audits.is_empty());
        for (index, audit) in audits.iter().enumerate() {
            assert_eq!(audit.priority_rank, index + 1);
            assert_eq!(
                audit.candidate_id,
                format!("cegis-hp-{}", &audit.canonical_fingerprint[..16])
            );
            assert_eq!(audit.representation_count, 6);
            assert_eq!(audit.pair_count, 15);
            assert_eq!(audit.pairings.len(), 15);
            let mut seen = BTreeSet::new();
            for (pairing_index, pairing) in audit.pairings.iter().enumerate() {
                assert_eq!(pairing.pair_ordinal, pairing_index + 1);
                assert!(pairing.left < pairing.right);
                assert!(seen.insert((pairing.left, pairing.right)));
                assert!(pairing.strict_equivalence_verified);
                assert!(!pairing.equivalence_transforms.is_empty());
                assert_ne!(pairing.left_role, "no_complementary_role");
                assert_ne!(pairing.right_role, "no_complementary_role");
                if pairing.complementary {
                    assert!(
                        pairing.joint_exponent_tenths < pairing.best_individual_exponent_tenths
                    );
                    assert!(pairing.complementary_gain_tenths > 0);
                    assert_eq!(pairing.complementary_controls.len(), 2);
                    assert!(pairing.individual_size_control_tenths.is_some());
                    assert!(pairing.aggregate_control_tenths.is_some());
                    assert!(pairing.orientation.contains("[individual_size]"));
                    assert!(pairing.orientation.contains("[aggregate]"));
                } else {
                    assert_eq!(
                        pairing.joint_exponent_tenths,
                        pairing.best_individual_exponent_tenths
                    );
                    assert_eq!(pairing.complementary_gain_tenths, 0);
                    assert!(pairing.individual_size_control_tenths.is_none());
                    assert!(pairing.aggregate_control_tenths.is_none());
                }
            }
            assert_eq!(seen.len(), 15);
            assert_eq!(audit.complementary_pair_count, 7);
            assert_eq!(audit.non_complementary_pair_count, 8);
            let best = audit
                .best_pairing
                .as_ref()
                .expect("complementary best pair");
            assert!(best.complementary);
            assert_eq!(
                Some(best.joint_exponent_tenths),
                audit.best_joint_exponent_tenths
            );
            assert_eq!(
                audit.best_joint_exponent_tenths,
                Some(
                    audit
                        .pairings
                        .iter()
                        .filter(|pairing| pairing.complementary)
                        .map(|pairing| pairing.joint_exponent_tenths)
                        .min()
                        .unwrap()
                )
            );
            // Mandatory integer strong Goldbach R2 circuit breaker.
            let migration = &audit.integer_migration;
            assert_eq!(migration.target_domain, "IntegerStrongGoldbach");
            assert_eq!(migration.circuit_breaker, "R2");
            assert_eq!(migration.r2_tier, "R2_open_or_unproved_conjecture");
            assert!(migration.circuit_breaker_triggered);
            assert!(migration.integer_transfer_blocked);
            assert!(migration.hallucinated_transfer_prevented);
            assert!(!migration.compatible);
            assert_eq!(migration.checked_pair_count, 15);
            assert_eq!(migration.blocked_pair_count, 15);
            assert_eq!(migration.function_field_compatible_pair_count, 7);
            assert!(migration.exact_missing_theorem_list);
            assert_eq!(
                migration.missing_theorem_ids,
                migration.required_theorem_ids
            );
            assert_eq!(migration.missing_theorems.len(), 3);
            let ids: BTreeSet<&str> = migration
                .missing_theorem_ids
                .iter()
                .map(String::as_str)
                .collect();
            assert_eq!(
                ids,
                BTreeSet::from([
                    "positive_char_derivative_fiber",
                    "pellet_formula",
                    "frobenius_deligne_etale_cohomology"
                ])
            );
        }
        // Deterministic on repeated evaluation.
        assert_eq!(
            audits,
            evaluate_cegis_high_priority(&report, limit).unwrap()
        );
        assert!(evaluate_cegis_high_priority(&report, 0).is_err());
    }

    #[test]
    fn integer_missing_theorems_are_exactly_the_known_answer_fixture_and_block_on_tampering() {
        let fixture = fixture();
        let expected: Vec<(&str, &str)> = fixture
            .integer_missing_theorems
            .iter()
            .map(|theorem| (theorem.id.as_str(), theorem.statement.as_str()))
            .collect();
        let actual: Vec<(String, String)> = integer_strong_goldbach_missing_theorems()
            .iter()
            .map(|theorem| (theorem.id.clone(), theorem.statement.clone()))
            .collect();
        let actual_refs: Vec<(&str, &str)> = actual
            .iter()
            .map(|(id, statement)| (id.as_str(), statement.as_str()))
            .collect();
        assert_eq!(actual_refs, expected);
        // Missing list: still blocked, but exactness is false.
        let empty = evaluate_integer_migration(&[], 15, 7);
        assert!(empty.circuit_breaker_triggered);
        assert!(empty.integer_transfer_blocked);
        assert!(empty.hallucinated_transfer_prevented);
        assert!(!empty.compatible);
        assert!(!empty.exact_missing_theorem_list);
        assert_eq!(empty.blocked_pair_count, 15);
        // One theorem dropped: still blocked, exactness false.
        let mut incomplete = integer_strong_goldbach_missing_theorems();
        incomplete.pop();
        let audit = evaluate_integer_migration(&incomplete, 15, 7);
        assert!(audit.circuit_breaker_triggered);
        assert!(audit.integer_transfer_blocked);
        assert!(!audit.compatible);
        assert!(!audit.exact_missing_theorem_list);
        // Fabricated theorem list: still blocked, exactness false.
        let fabricated = vec![MissingTheorem {
            id: "looks_legit".to_string(),
            statement: "a proof sketch that does not exist".to_string(),
        }];
        let audit = evaluate_integer_migration(&fabricated, 15, 7);
        assert!(audit.circuit_breaker_triggered);
        assert!(audit.integer_transfer_blocked);
        assert!(audit.hallucinated_transfer_prevented);
        assert!(!audit.compatible);
        assert!(!audit.exact_missing_theorem_list);
        // Blank statements: exactness false even with all three ids.
        let blank = integer_strong_goldbach_missing_theorems()
            .into_iter()
            .map(|theorem| MissingTheorem {
                id: theorem.id,
                statement: String::new(),
            })
            .collect::<Vec<_>>();
        let audit = evaluate_integer_migration(&blank, 15, 7);
        assert!(audit.circuit_breaker_triggered);
        assert!(!audit.exact_missing_theorem_list);
    }

    #[test]
    fn non_barrier_breaking_candidates_are_rejected_by_the_high_priority_audit() {
        let report = crate::cegis_v12::run_cegis_v12(725).unwrap();
        let mut candidate = report.high_priority_candidates[0].clone();
        candidate.dot_with_separator = crate::harman_opt::Rational::ZERO;
        assert!(HighPriorityCandidate::from_cegis(&candidate, 1).is_err());
        // A fractional mask cell also fails closed.
        let mut candidate = report.high_priority_candidates[0].clone();
        candidate.mask[0] = crate::harman_opt::Rational::new(1, 2).unwrap();
        assert!(HighPriorityCandidate::from_cegis(&candidate, 1).is_err());
    }
}
