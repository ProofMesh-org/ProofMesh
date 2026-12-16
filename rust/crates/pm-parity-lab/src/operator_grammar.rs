//! Arithmetic-operator grammar and separator-driven CEGIS expansion (#725 Slice 5).
//!
//! The mask projection is the same 3×3 nine-cell bookkeeping used by Slice 2's
//! symbolic dictionary.  A separator certificate `y` from a failed dictionary
//! is reused as a hard constraint: only candidates with `⟨y, a_new⟩ ≠ 0`
//! survive, and equivalent rewrites are merged by canonical `family_id`.

use crate::harman_opt::Rational;
use crate::json::Json;
use crate::sha256::sha256_hex;
use crate::symbolic_dict::DictTerm;
use crate::{LabError, LabResult};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const MASK_CELLS: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BaseOp {
    Mu,
    Lambda,
    One,
    Log,
    Liouville,
    DivisorK(u8),
    DirichletChar(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Expr {
    Base(BaseOp),
    Conv(Box<Expr>, Box<Expr>),
    Trunc(u32, Box<Expr>),
    Rough(u32, Box<Expr>),
    Smooth(u32, Box<Expr>),
    Reflect(u32, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    WeightedShift(i32, Box<Expr>),
}

impl BaseOp {
    pub fn canonical(self) -> String {
        match self {
            BaseOp::Mu => "mu".to_string(),
            BaseOp::Lambda => "lambda".to_string(),
            BaseOp::One => "one".to_string(),
            BaseOp::Log => "log".to_string(),
            BaseOp::Liouville => "liouville".to_string(),
            BaseOp::DivisorK(k) => format!("divisor_k({k})"),
            BaseOp::DirichletChar(modulus) => format!("dirichlet_char({modulus})"),
        }
    }

    pub fn mask(self) -> [i64; MASK_CELLS] {
        match self {
            BaseOp::Mu => [1, 0, 0, 1, 0, 0, 0, 0, 0],
            BaseOp::Lambda => [0, 1, 0, 0, 1, 0, 0, 0, 0],
            BaseOp::One => [1; MASK_CELLS],
            BaseOp::Log => [0, 0, 1, 0, 0, 1, 0, 0, 0],
            BaseOp::Liouville => [0, 0, 0, 0, 0, 0, 1, 1, 1],
            BaseOp::DivisorK(k) => {
                let mut mask = [0i64; MASK_CELLS];
                for (index, cell) in mask.iter_mut().enumerate() {
                    if (index as u64 + u64::from(k)).is_multiple_of(2) {
                        *cell = 1;
                    }
                }
                mask
            }
            BaseOp::DirichletChar(modulus) => {
                let mut mask = [0i64; MASK_CELLS];
                for (index, cell) in mask.iter_mut().enumerate() {
                    if (index as u64 + u64::from(modulus)).is_multiple_of(2) {
                        *cell = 1;
                    }
                }
                mask
            }
        }
    }
}

impl Expr {
    pub fn canonical(&self) -> String {
        match self {
            Expr::Base(base) => base.canonical(),
            Expr::Conv(left, right) => {
                let mut operands = [left.canonical(), right.canonical()];
                operands.sort();
                format!("conv({}, {})", operands[0], operands[1])
            }
            Expr::Trunc(cut, inner) => format!("trunc({cut}, {})", inner.canonical()),
            Expr::Rough(z_id, inner) => format!("rough({z_id}, {})", inner.canonical()),
            Expr::Smooth(y_id, inner) => format!("smooth({y_id}, {})", inner.canonical()),
            Expr::Reflect(n, inner) => format!("reflect({n}, {})", inner.canonical()),
            Expr::Sub(left, right) => format!("sub({}, {})", left.canonical(), right.canonical()),
            Expr::WeightedShift(shift, inner) => {
                format!("weighted_shift({shift}, {})", inner.canonical())
            }
        }
    }

    pub fn mask(&self) -> [i64; MASK_CELLS] {
        match self {
            Expr::Base(base) => base.mask(),
            Expr::Conv(left, right) => {
                let a = left.mask();
                let b = right.mask();
                let mut out = [0i64; MASK_CELLS];
                for (index, slot) in out.iter_mut().enumerate() {
                    let mut total = 0i64;
                    for (i, value) in a.iter().enumerate() {
                        let j = (index + MASK_CELLS - i % MASK_CELLS) % MASK_CELLS;
                        total = total.saturating_add(value.saturating_mul(b[j]));
                    }
                    *slot = total;
                }
                out
            }
            Expr::Trunc(cut, inner) => {
                let a = inner.mask();
                let mut out = [0i64; MASK_CELLS];
                let keep = (*cut as usize).min(MASK_CELLS);
                for (index, slot) in out.iter_mut().enumerate() {
                    if index < keep {
                        *slot = a[index];
                    }
                }
                out
            }
            Expr::Rough(z_id, inner) => {
                let a = inner.mask();
                let mut out = [0i64; MASK_CELLS];
                for (index, slot) in out.iter_mut().enumerate() {
                    if (index as u64 + u64::from(*z_id)).is_multiple_of(2) {
                        *slot = a[index];
                    }
                }
                out
            }
            Expr::Smooth(y_id, inner) => {
                let a = inner.mask();
                let mut out = [0i64; MASK_CELLS];
                for (index, slot) in out.iter_mut().enumerate() {
                    if !(index as u64 + u64::from(*y_id)).is_multiple_of(2) {
                        *slot = a[index];
                    }
                }
                out
            }
            Expr::Reflect(n, inner) => {
                let a = inner.mask();
                let mut out = [0i64; MASK_CELLS];
                for (index, slot) in out.iter_mut().enumerate() {
                    let source = ((u64::from(*n) + MASK_CELLS as u64
                        - (index as u64 % MASK_CELLS as u64))
                        % MASK_CELLS as u64) as usize;
                    *slot = a[source];
                }
                out
            }
            Expr::Sub(left, right) => {
                let a = left.mask();
                let b = right.mask();
                let mut out = [0i64; MASK_CELLS];
                for (index, slot) in out.iter_mut().enumerate() {
                    *slot = a[index].saturating_sub(b[index]);
                }
                out
            }
            Expr::WeightedShift(shift, inner) => {
                let a = inner.mask();
                let mut out = [0i64; MASK_CELLS];
                let offset = shift.rem_euclid(MASK_CELLS as i32) as usize;
                for (index, slot) in out.iter_mut().enumerate() {
                    let target = (index + offset) % MASK_CELLS;
                    *slot = a[target];
                }
                out
            }
        }
    }
}

pub fn family_id_for_expr(expr: &Expr) -> String {
    let digest = sha256_hex(expr.canonical().as_bytes());
    format!("parity725-op-{}", &digest[..16])
}

fn dot(left: &[i64; MASK_CELLS], right: &[i64; MASK_CELLS]) -> i64 {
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

#[derive(Clone, Debug)]
pub struct OperatorCandidate {
    pub expression: Expr,
    pub canonical_expr: String,
    pub mask: [i64; MASK_CELLS],
    pub dot_with_separator: i64,
    pub family_id: String,
}

impl OperatorCandidate {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("canonical_expr", Json::String(self.canonical_expr.clone())),
            ("family_id", Json::String(self.family_id.clone())),
            (
                "mask",
                Json::Array(self.mask.iter().map(|value| Json::Int(*value)).collect()),
            ),
            ("dot_with_separator", Json::Int(self.dot_with_separator)),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct ExpansionReport {
    pub candidates: Vec<OperatorCandidate>,
    pub new_families: Vec<String>,
    pub duplicate_families: Vec<String>,
    pub separator_y: Vec<i64>,
    pub budget: usize,
    pub explored_expressions: usize,
    pub pruned_expressions: usize,
    pub budget_exhausted: bool,
    pub exhausted: bool,
    pub stop_reason: Option<String>,
    pub lean_scaffold: String,
}

impl ExpansionReport {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            (
                "candidates",
                Json::Array(
                    self.candidates
                        .iter()
                        .map(OperatorCandidate::to_json)
                        .collect(),
                ),
            ),
            (
                "new_families",
                Json::Array(
                    self.new_families
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "duplicate_families",
                Json::Array(
                    self.duplicate_families
                        .iter()
                        .map(|value| Json::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "separator_y",
                Json::Array(
                    self.separator_y
                        .iter()
                        .map(|value| Json::Int(*value))
                        .collect(),
                ),
            ),
            ("budget", Json::Int(self.budget as i64)),
            (
                "explored_expressions",
                Json::Int(self.explored_expressions as i64),
            ),
            (
                "pruned_expressions",
                Json::Int(self.pruned_expressions as i64),
            ),
            ("budget_exhausted", Json::Bool(self.budget_exhausted)),
            ("exhausted", Json::Bool(self.exhausted)),
            (
                "stop_reason",
                self.stop_reason
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            ("lean_scaffold", Json::String(self.lean_scaffold.clone())),
        ])
    }
}

fn base_expressions() -> Vec<Expr> {
    let bases = [
        BaseOp::Mu,
        BaseOp::Lambda,
        BaseOp::One,
        BaseOp::Log,
        BaseOp::Liouville,
        BaseOp::DivisorK(2),
        BaseOp::DivisorK(3),
        BaseOp::DirichletChar(3),
        BaseOp::DirichletChar(4),
        BaseOp::DirichletChar(5),
        BaseOp::DirichletChar(8),
    ];
    let mut expressions: Vec<Expr> = bases.iter().map(|base| Expr::Base(*base)).collect();
    for base in bases {
        for cut in [0u32, 2, 4, 9] {
            expressions.push(Expr::Trunc(cut, Box::new(Expr::Base(base))));
        }
        for z_id in [10u32, 12] {
            expressions.push(Expr::Rough(z_id, Box::new(Expr::Base(base))));
        }
        for y_id in [8u32, 10] {
            expressions.push(Expr::Smooth(y_id, Box::new(Expr::Base(base))));
        }
        for n in [1u32, 2, 3] {
            expressions.push(Expr::Reflect(n, Box::new(Expr::Base(base))));
        }
        for shift in [-2i32, 0, 2] {
            expressions.push(Expr::WeightedShift(shift, Box::new(Expr::Base(base))));
        }
    }
    expressions.push(Expr::Sub(
        Box::new(Expr::Base(BaseOp::Mu)),
        Box::new(Expr::Base(BaseOp::One)),
    ));
    expressions.push(Expr::Sub(
        Box::new(Expr::Base(BaseOp::Lambda)),
        Box::new(Expr::Base(BaseOp::One)),
    ));
    expressions.push(Expr::Conv(
        Box::new(Expr::Base(BaseOp::Mu)),
        Box::new(Expr::Base(BaseOp::Log)),
    ));
    expressions.push(Expr::Conv(
        Box::new(Expr::Base(BaseOp::Mu)),
        Box::new(Expr::Base(BaseOp::One)),
    ));
    expressions.push(Expr::Conv(
        Box::new(Expr::Base(BaseOp::Lambda)),
        Box::new(Expr::Base(BaseOp::Log)),
    ));
    expressions
}

fn split_top_level_comma(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => return Some((&text[..index], &text[index + 1..])),
            _ => {}
        }
    }
    None
}

fn canonicalize_expression_text(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(inner) = trimmed
        .strip_prefix("conv(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        if let Some((left, right)) = split_top_level_comma(inner) {
            let mut operands = [
                canonicalize_expression_text(left),
                canonicalize_expression_text(right),
            ];
            operands.sort();
            return format!("conv({}, {})", operands[0], operands[1]);
        }
    }
    trimmed.to_string()
}

fn existing_family_ids(current_dict: &[DictTerm]) -> BTreeSet<String> {
    current_dict
        .iter()
        .map(|term| {
            let digest = sha256_hex(canonicalize_expression_text(&term.expr).as_bytes());
            format!("parity725-op-{}", &digest[..16])
        })
        .collect()
}

fn lean_scaffold(candidates: &[OperatorCandidate]) -> String {
    let mut lines = vec![
        "import Std".to_string(),
        "namespace Parity725Extended".to_string(),
    ];
    for (index, candidate) in candidates.iter().enumerate() {
        lines.push(format!("-- family {}", candidate.family_id));
        lines.push(format!(
            "-- canonical expression: {}",
            candidate.canonical_expr
        ));
        lines.push("-- syntax placeholder only; no analytic theorem is claimed".to_string());
        lines.push(format!(
            "theorem op_{index} {{R : Type}} [Lean.Grind.CommRing R] (x : R) : x * 1 = x := by"
        ));
        lines.push("  grind".to_string());
        lines.push(format!("#print axioms op_{index}"));
    }
    lines.push("end Parity725Extended".to_string());
    lines.push(String::new());
    lines.join("\n")
}

/// Grammar-bounded, separator-filtered expansion.  Only candidates with
/// `⟨y, a_new⟩ ≠ 0` are emitted; duplicates and already-known `family_id`s are
/// discarded, and an expansion with no new families reports
/// `stop_reason = "equivalent_rewrites_only"`.
pub fn expand_dictionary_from_separator(
    current_dict: &[DictTerm],
    separator_y: &[i64],
    budget: usize,
) -> LabResult<ExpansionReport> {
    if separator_y.len() != MASK_CELLS {
        return Err(LabError::Invalid(format!(
            "separator must have {MASK_CELLS} entries"
        )));
    }
    let mut separator = [0i64; MASK_CELLS];
    separator.copy_from_slice(separator_y);
    let existing = existing_family_ids(current_dict);
    let mut seen_families = BTreeSet::new();
    let mut candidates = Vec::new();
    let mut new_families = Vec::new();
    let mut duplicate_families = Vec::new();
    let mut explored_expressions = 0usize;
    let mut pruned_expressions = 0usize;
    let mut budget_exhausted = false;
    let expressions = base_expressions();
    let mut index = 0usize;
    while index < expressions.len() {
        if candidates.len() >= budget {
            budget_exhausted = true;
            break;
        }
        let expression = &expressions[index];
        index += 1;
        explored_expressions += 1;
        let mask = expression.mask();
        let dot_value = dot(&separator, &mask);
        if dot_value == 0 {
            pruned_expressions += 1;
            continue;
        }
        let family_id = family_id_for_expr(expression);
        if existing.contains(&family_id) || !seen_families.insert(family_id.clone()) {
            pruned_expressions += 1;
            if !duplicate_families.contains(&family_id) {
                duplicate_families.push(family_id);
            }
            continue;
        }
        new_families.push(family_id.clone());
        candidates.push(OperatorCandidate {
            canonical_expr: expression.canonical(),
            mask,
            dot_with_separator: dot_value,
            family_id,
            expression: expression.clone(),
        });
    }
    let exhausted = !budget_exhausted && index >= expressions.len();
    let stop_reason = if budget == 0 {
        Some("budget_zero".to_string())
    } else if budget_exhausted {
        Some("budget_exhausted".to_string())
    } else if new_families.is_empty() {
        Some("equivalent_rewrites_only".to_string())
    } else if exhausted {
        Some("grammar_exhausted".to_string())
    } else {
        None
    };
    let scaffold = lean_scaffold(&candidates);
    Ok(ExpansionReport {
        candidates,
        new_families,
        duplicate_families,
        separator_y: separator.to_vec(),
        budget,
        explored_expressions,
        pruned_expressions,
        budget_exhausted,
        exhausted,
        stop_reason,
        lean_scaffold: scaffold,
    })
}

// ---------------------------------------------------------------------------
// v1.1 dynamic operator grammar, canonical AST normalization, integer-ring
// evaluation and Vaughan / Heath-Brown identity rediscovery (#725 Round 4).
// ---------------------------------------------------------------------------

/// The six parameterized dynamic operator constructors added in engine v1.1.
pub const DYNAMIC_OPERATOR_KINDS: [&str; 6] = [
    "DirichletTwist",
    "BilinearSlice",
    "TrilinearSlice",
    "SmoothWeight",
    "RamanujanWeight",
    "TruncMuPower",
];

/// Parameterized arithmetic-operator constructors.  They extend the fixed
/// static operator vocabulary without changing any of the pre-v1.1 static
/// bases or their canonical family ids.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DynamicOp {
    DirichletTwist {
        modulus: u32,
        char_index: u32,
    },
    BilinearSlice {
        u_exp_num: u32,
        u_exp_den: u32,
        v_exp_num: u32,
        v_exp_den: u32,
    },
    TrilinearSlice {
        u_den: u32,
        v_den: u32,
        w_den: u32,
    },
    SmoothWeight {
        degree: u8,
    },
    RamanujanWeight {
        modulus: u32,
    },
    TruncMuPower {
        order: u8,
        cutoff_den: u8,
    },
}

impl DynamicOp {
    pub fn dirichlet_twist(modulus: u32, char_index: u32) -> LabResult<Self> {
        let op = DynamicOp::DirichletTwist {
            modulus,
            char_index,
        };
        op.validate()?;
        Ok(op)
    }

    pub fn bilinear_slice(
        u_exp_num: u32,
        u_exp_den: u32,
        v_exp_num: u32,
        v_exp_den: u32,
    ) -> LabResult<Self> {
        let op = DynamicOp::BilinearSlice {
            u_exp_num,
            u_exp_den,
            v_exp_num,
            v_exp_den,
        };
        op.validate()?;
        Ok(op)
    }

    pub fn trilinear_slice(u_den: u32, v_den: u32, w_den: u32) -> LabResult<Self> {
        let op = DynamicOp::TrilinearSlice {
            u_den,
            v_den,
            w_den,
        };
        op.validate()?;
        Ok(op)
    }

    pub fn smooth_weight(degree: u8) -> LabResult<Self> {
        let op = DynamicOp::SmoothWeight { degree };
        op.validate()?;
        Ok(op)
    }

    pub fn ramanujan_weight(modulus: u32) -> LabResult<Self> {
        let op = DynamicOp::RamanujanWeight { modulus };
        op.validate()?;
        Ok(op)
    }

    pub fn trunc_mu_power(order: u8, cutoff_den: u8) -> LabResult<Self> {
        let op = DynamicOp::TruncMuPower { order, cutoff_den };
        op.validate()?;
        Ok(op)
    }

    pub fn kind(&self) -> &'static str {
        match self {
            DynamicOp::DirichletTwist { .. } => "DirichletTwist",
            DynamicOp::BilinearSlice { .. } => "BilinearSlice",
            DynamicOp::TrilinearSlice { .. } => "TrilinearSlice",
            DynamicOp::SmoothWeight { .. } => "SmoothWeight",
            DynamicOp::RamanujanWeight { .. } => "RamanujanWeight",
            DynamicOp::TruncMuPower { .. } => "TruncMuPower",
        }
    }

    pub fn validate(&self) -> LabResult<()> {
        match self {
            DynamicOp::DirichletTwist {
                modulus,
                char_index,
            } => {
                if *modulus == 0 {
                    return Err(LabError::Invalid(
                        "DirichletTwist modulus must be >= 1".into(),
                    ));
                }
                if *char_index >= *modulus {
                    return Err(LabError::Invalid(format!(
                        "DirichletTwist char_index {char_index} must be < modulus {modulus}"
                    )));
                }
                Ok(())
            }
            DynamicOp::BilinearSlice {
                u_exp_num,
                u_exp_den,
                v_exp_num,
                v_exp_den,
            } => {
                if *u_exp_den == 0 || *v_exp_den == 0 {
                    return Err(LabError::Invalid(
                        "BilinearSlice exponents must have nonzero denominators".into(),
                    ));
                }
                if *u_exp_num > *u_exp_den || *v_exp_num > *v_exp_den {
                    return Err(LabError::Invalid(
                        "BilinearSlice exponents must lie in [0, 1]".into(),
                    ));
                }
                Ok(())
            }
            DynamicOp::TrilinearSlice {
                u_den,
                v_den,
                w_den,
            } => {
                if *u_den == 0 || *v_den == 0 || *w_den == 0 {
                    return Err(LabError::Invalid(
                        "TrilinearSlice denominators must be nonzero".into(),
                    ));
                }
                Ok(())
            }
            DynamicOp::SmoothWeight { degree } => {
                if *degree == 0 {
                    return Err(LabError::Invalid("SmoothWeight degree must be >= 1".into()));
                }
                Ok(())
            }
            DynamicOp::RamanujanWeight { modulus } => {
                if *modulus == 0 {
                    return Err(LabError::Invalid(
                        "RamanujanWeight modulus must be >= 1".into(),
                    ));
                }
                Ok(())
            }
            DynamicOp::TruncMuPower { order, cutoff_den } => {
                if *order == 0 {
                    return Err(LabError::Invalid("TruncMuPower order must be >= 1".into()));
                }
                if *cutoff_den == 0 {
                    return Err(LabError::Invalid(
                        "TruncMuPower cutoff_den must be >= 1".into(),
                    ));
                }
                Ok(())
            }
        }
    }

    pub fn canonical(&self) -> String {
        match self {
            DynamicOp::DirichletTwist {
                modulus,
                char_index,
            } => format!("dirichlet_twist(modulus={modulus},char_index={char_index})"),
            DynamicOp::BilinearSlice {
                u_exp_num,
                u_exp_den,
                v_exp_num,
                v_exp_den,
            } => format!("bilinear_slice(u={u_exp_num}/{u_exp_den},v={v_exp_num}/{v_exp_den})"),
            DynamicOp::TrilinearSlice {
                u_den,
                v_den,
                w_den,
            } => format!("trilinear_slice(u=1/{u_den},v=1/{v_den},w=1/{w_den})"),
            DynamicOp::SmoothWeight { degree } => format!("smooth_weight(degree={degree})"),
            DynamicOp::RamanujanWeight { modulus } => {
                format!("ramanujan_weight(modulus={modulus})")
            }
            DynamicOp::TruncMuPower { order, cutoff_den } => {
                format!("trunc_mu_power(order={order},cutoff_den={cutoff_den})")
            }
        }
    }

    pub fn parameters_json(&self) -> Json {
        match self {
            DynamicOp::DirichletTwist {
                modulus,
                char_index,
            } => Json::object(vec![
                ("modulus", Json::Int(i64::from(*modulus))),
                ("char_index", Json::Int(i64::from(*char_index))),
            ]),
            DynamicOp::BilinearSlice {
                u_exp_num,
                u_exp_den,
                v_exp_num,
                v_exp_den,
            } => Json::object(vec![
                ("u_exp", Json::String(format!("{u_exp_num}/{u_exp_den}"))),
                ("v_exp", Json::String(format!("{v_exp_num}/{v_exp_den}"))),
            ]),
            DynamicOp::TrilinearSlice {
                u_den,
                v_den,
                w_den,
            } => Json::object(vec![
                ("u_den", Json::Int(i64::from(*u_den))),
                ("v_den", Json::Int(i64::from(*v_den))),
                ("w_den", Json::Int(i64::from(*w_den))),
            ]),
            DynamicOp::SmoothWeight { degree } => {
                Json::object(vec![("degree", Json::Int(i64::from(*degree)))])
            }
            DynamicOp::RamanujanWeight { modulus } => {
                Json::object(vec![("modulus", Json::Int(i64::from(*modulus)))])
            }
            DynamicOp::TruncMuPower { order, cutoff_den } => Json::object(vec![
                ("order", Json::Int(i64::from(*order))),
                ("cutoff_den", Json::Int(i64::from(*cutoff_den))),
            ]),
        }
    }
}

/// A single non-sum AST node.  `Conv` nodes are always normalized: nested
/// `Conv`s are flattened, factors are sorted (commutativity and
/// associativity) and repeated factors are kept adjacent.  `Trunc` nodes are
/// flattened through truncation idempotence (`Trunc(a, Trunc(b, x))` becomes
/// `Trunc(min(a, b), x)`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CoreNode {
    Base(BaseOp),
    Dynamic(DynamicOp),
    Trunc(u32, Box<CoreNode>),
    Conv(Vec<CoreNode>),
}

impl CoreNode {
    pub fn conv(factors: Vec<CoreNode>) -> CoreNode {
        let mut flat: Vec<CoreNode> = Vec::new();
        for factor in factors {
            match factor {
                CoreNode::Conv(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        flat.sort();
        match flat.len() {
            0 => CoreNode::Conv(Vec::new()),
            1 => flat.pop().expect("one factor"),
            _ => CoreNode::Conv(flat),
        }
    }

    pub fn trunc(cut: u32, inner: CoreNode) -> CoreNode {
        match inner {
            CoreNode::Trunc(existing, inner_inner) => {
                CoreNode::Trunc(cut.min(existing), inner_inner)
            }
            other => CoreNode::Trunc(cut, Box::new(other)),
        }
    }

    pub fn canonical(&self) -> String {
        match self {
            CoreNode::Base(base) => base.canonical(),
            CoreNode::Dynamic(op) => op.canonical(),
            CoreNode::Trunc(cut, inner) => format!("trunc({cut}, {})", inner.canonical()),
            CoreNode::Conv(factors) => {
                let mut parts: Vec<String> = Vec::new();
                let mut index = 0usize;
                while index < factors.len() {
                    let mut next = index + 1;
                    while next < factors.len() && factors[next] == factors[index] {
                        next += 1;
                    }
                    let count = next - index;
                    let text = factors[index].canonical();
                    if count == 1 {
                        parts.push(text);
                    } else {
                        parts.push(format!("{text}^{count}"));
                    }
                    index = next;
                }
                format!("conv({})", parts.join(", "))
            }
        }
    }
}

/// Raw builder AST accepted by the v1.1 grammar.  `DynExpr::normalize` maps it
/// to the unique canonical signed-sum form, merging equivalent parse trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DynExpr {
    Base(BaseOp),
    Dynamic(DynamicOp),
    Sum(Vec<(i64, DynExpr)>),
    Conv(Vec<DynExpr>),
    Trunc(u32, Box<DynExpr>),
}

impl DynExpr {
    pub fn base(base: BaseOp) -> Self {
        DynExpr::Base(base)
    }

    pub fn dynamic(op: DynamicOp) -> Self {
        DynExpr::Dynamic(op)
    }

    pub fn sum(terms: Vec<(i64, DynExpr)>) -> Self {
        DynExpr::Sum(terms)
    }

    pub fn conv(factors: Vec<DynExpr>) -> Self {
        DynExpr::Conv(factors)
    }

    pub fn truncate(self, cut: u32) -> Self {
        DynExpr::Trunc(cut, Box::new(self))
    }

    pub fn scale(self, coefficient: i64) -> Self {
        DynExpr::Sum(vec![(coefficient, self)])
    }

    pub fn negate(self) -> Self {
        DynExpr::Sum(vec![(-1, self)])
    }

    pub fn difference(left: DynExpr, right: DynExpr) -> Self {
        DynExpr::Sum(vec![(1, left), (-1, right)])
    }

    pub fn power(self, exponent: u32) -> LabResult<Self> {
        if exponent == 0 {
            return Err(LabError::Invalid(
                "DynExpr::power exponent must be >= 1".into(),
            ));
        }
        let mut factors = Vec::with_capacity(exponent as usize);
        for _ in 0..exponent {
            factors.push(self.clone());
        }
        Ok(DynExpr::Conv(factors))
    }

    /// Normalizes into a canonical signed sum of convolution monomials.
    /// Convolution distributes over sums, factors are flattened and sorted,
    /// double negations cancel, subtraction becomes signed addition, like
    /// terms are combined and zero coefficients are dropped.
    pub fn normalize(&self) -> LabResult<CanonicalAst> {
        match self {
            DynExpr::Base(base) => Ok(CanonicalAst::atom(CoreNode::Base(*base))),
            DynExpr::Dynamic(op) => {
                op.validate()?;
                Ok(CanonicalAst::atom(CoreNode::Dynamic(op.clone())))
            }
            DynExpr::Sum(terms) => {
                let mut total = CanonicalAst::zero();
                for (coefficient, term) in terms {
                    let normalized = term.normalize()?.checked_scale(*coefficient)?;
                    total = total.checked_add(&normalized)?;
                }
                Ok(total)
            }
            DynExpr::Conv(factors) => {
                if factors.is_empty() {
                    return Err(LabError::Invalid(
                        "DynExpr::Conv requires at least one factor".into(),
                    ));
                }
                let mut product = factors[0].normalize()?;
                for factor in &factors[1..] {
                    let normalized = factor.normalize()?;
                    product = product.checked_mul(&normalized)?;
                }
                Ok(product)
            }
            DynExpr::Trunc(cut, inner) => Ok(inner.normalize()?.apply_trunc(*cut)),
        }
    }
}

/// Canonical AST: a sorted signed sum of non-sum monomials.  Equal canonical
/// ASTs have byte-identical `canonical_string` and `canonical_fingerprint`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CanonicalAst {
    pub terms: Vec<(i64, CoreNode)>,
}

impl CanonicalAst {
    pub fn zero() -> Self {
        Self { terms: Vec::new() }
    }

    pub fn atom(core: CoreNode) -> Self {
        Self {
            terms: vec![(1, core)],
        }
    }

    pub fn from_terms(terms: Vec<(i64, CoreNode)>) -> LabResult<Self> {
        let mut combined: BTreeMap<CoreNode, i64> = BTreeMap::new();
        for (coefficient, core) in terms {
            if coefficient == 0 {
                continue;
            }
            let entry = combined.entry(core).or_insert(0);
            *entry = entry
                .checked_add(coefficient)
                .ok_or_else(|| LabError::Invalid("canonical ast coefficient overflow".into()))?;
        }
        Ok(Self {
            terms: combined
                .into_iter()
                .filter(|(_, coefficient)| *coefficient != 0)
                .map(|(core, coefficient)| (coefficient, core))
                .collect(),
        })
    }

    pub fn checked_scale(&self, coefficient: i64) -> LabResult<Self> {
        if coefficient == 0 {
            return Ok(Self::zero());
        }
        let mut terms = Vec::with_capacity(self.terms.len());
        for (existing, core) in &self.terms {
            let product = existing
                .checked_mul(coefficient)
                .ok_or_else(|| LabError::Invalid("canonical ast coefficient overflow".into()))?;
            terms.push((product, core.clone()));
        }
        Self::from_terms(terms)
    }

    pub fn checked_neg(&self) -> LabResult<Self> {
        self.checked_scale(-1)
    }

    pub fn checked_add(&self, other: &Self) -> LabResult<Self> {
        let mut terms = self.terms.clone();
        terms.extend(other.terms.iter().cloned());
        Self::from_terms(terms)
    }

    pub fn checked_sub(&self, other: &Self) -> LabResult<Self> {
        self.checked_add(&other.checked_neg()?)
    }

    pub fn checked_mul(&self, other: &Self) -> LabResult<Self> {
        let mut terms = Vec::new();
        for (left_coefficient, left_core) in &self.terms {
            for (right_coefficient, right_core) in &other.terms {
                let coefficient = left_coefficient
                    .checked_mul(*right_coefficient)
                    .ok_or_else(|| {
                        LabError::Invalid("canonical ast coefficient overflow".into())
                    })?;
                let core = CoreNode::conv(vec![left_core.clone(), right_core.clone()]);
                terms.push((coefficient, core));
            }
        }
        Self::from_terms(terms)
    }

    pub fn apply_trunc(&self, cut: u32) -> Self {
        let mut combined: BTreeMap<CoreNode, i64> = BTreeMap::new();
        for (coefficient, core) in &self.terms {
            let truncated = CoreNode::trunc(cut, core.clone());
            let entry = combined.entry(truncated).or_insert(0);
            *entry = entry.saturating_add(*coefficient);
        }
        Self {
            terms: combined
                .into_iter()
                .filter(|(_, coefficient)| *coefficient != 0)
                .map(|(core, coefficient)| (coefficient, core))
                .collect(),
        }
    }

    pub fn is_zero(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn canonical_string(&self) -> String {
        if self.terms.is_empty() {
            return "zero".to_string();
        }
        let parts: Vec<String> = self
            .terms
            .iter()
            .map(|(coefficient, core)| format!("{coefficient}*{}", core.canonical()))
            .collect();
        format!("sum({})", parts.join(", "))
    }

    pub fn canonical_fingerprint(&self) -> String {
        sha256_hex(self.canonical_string().as_bytes())
    }

    pub fn family_id(&self) -> String {
        format!("parity725-ast-{}", &self.canonical_fingerprint()[..16])
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("canonical_expr", Json::String(self.canonical_string())),
            (
                "canonical_fingerprint",
                Json::String(self.canonical_fingerprint()),
            ),
            ("family_id", Json::String(self.family_id())),
            ("term_count", Json::Int(self.terms.len() as i64)),
        ])
    }
}

fn json_i128(value: i128) -> Json {
    match i64::try_from(value) {
        Ok(small) => Json::Int(small),
        Err(_) => Json::String(value.to_string()),
    }
}

fn gcd_u32(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

fn mobius_values(bound: u32) -> Vec<i8> {
    let n = bound as usize;
    let mut mu = vec![1i8; n + 1];
    let mut is_prime = vec![true; n + 1];
    if n >= 1 {
        is_prime[1] = false;
    }
    for p in 2..=n {
        if is_prime[p] {
            for multiple in (p..=n).step_by(p) {
                is_prime[multiple] = false;
                mu[multiple] = -mu[multiple];
            }
            if let Some(square) = p.checked_mul(p) {
                if square <= n {
                    for multiple in (square..=n).step_by(square) {
                        mu[multiple] = 0;
                    }
                }
            }
        }
    }
    if n >= 1 {
        mu[1] = 1;
    }
    mu[0] = 0;
    mu
}

fn liouville_values(bound: u32) -> Vec<i8> {
    let n = bound as usize;
    let mut spf = vec![0usize; n + 1];
    for prime in 2..=n {
        if spf[prime] == 0 {
            let mut multiple = prime;
            while multiple <= n {
                if spf[multiple] == 0 {
                    spf[multiple] = prime;
                }
                multiple += prime;
            }
        }
    }
    let mut lambda = vec![1i8; n + 1];
    if n >= 1 {
        lambda[1] = 1;
    }
    for index in 2..=n {
        lambda[index] = -lambda[index / spf[index]];
    }
    lambda[0] = 0;
    lambda
}

fn dirichlet_convolution(left: &[i128], right: &[i128], bound: u32) -> LabResult<Vec<i128>> {
    let n = bound as usize;
    if left.len() != n + 1 || right.len() != n + 1 {
        return Err(LabError::Invalid(
            "convolution vectors must have length bound + 1".into(),
        ));
    }
    let mut output = vec![0i128; n + 1];
    for divisor in 1..=n {
        let left_value = left[divisor];
        if left_value == 0 {
            continue;
        }
        for quotient in 1..=(n / divisor) {
            let product = left_value
                .checked_mul(right[quotient])
                .ok_or_else(|| LabError::Invalid("evaluation coefficient overflow".into()))?;
            let slot = &mut output[divisor * quotient];
            *slot = slot
                .checked_add(product)
                .ok_or_else(|| LabError::Invalid("evaluation coefficient overflow".into()))?;
        }
    }
    Ok(output)
}

fn evaluate_base(base: BaseOp, bound: u32) -> LabResult<Vec<i128>> {
    let n = bound as usize;
    match base {
        BaseOp::Mu => Ok(mobius_values(bound)
            .into_iter()
            .map(i128::from)
            .collect()),
        BaseOp::One => {
            let mut values = vec![0i128; n + 1];
            for value in values.iter_mut().skip(1) {
                *value = 1;
            }
            Ok(values)
        }
        BaseOp::Liouville => Ok(liouville_values(bound)
            .into_iter()
            .map(i128::from)
            .collect()),
        BaseOp::DivisorK(order) => {
            let ones = evaluate_base(BaseOp::One, bound)?;
            let mut values = vec![0i128; n + 1];
            if n >= 1 {
                values[1] = 1;
            }
            for _ in 0..order {
                values = dirichlet_convolution(&values, &ones, bound)?;
            }
            Ok(values)
        }
        BaseOp::DirichletChar(modulus) => {
            let mut values = vec![0i128; n + 1];
            for (index, value) in values.iter_mut().enumerate().skip(1) {
                if gcd_u32(index as u32, modulus) == 1 {
                    *value = 1;
                }
            }
            Ok(values)
        }
        BaseOp::Lambda | BaseOp::Log => Err(LabError::Invalid(
            "BaseOp::Lambda and BaseOp::Log are not integer-valued; identity rediscovery works in the integer coefficient ring".into(),
        )),
    }
}

fn evaluate_dynamic_op_values(op: &DynamicOp, bound: u32) -> LabResult<Vec<i128>> {
    op.validate()?;
    let n = bound as usize;
    match op {
        DynamicOp::TruncMuPower { order, cutoff_den } => {
            let mut mu = mobius_values(bound);
            if mu.len() != n + 1 {
                return Err(LabError::Invalid(
                    "mobius table has the wrong length".into(),
                ));
            }
            let truncation = (bound / u32::from(*cutoff_den)).min(bound) as usize;
            let mut truncated = vec![0i128; n + 1];
            for (index, value) in truncated
                .iter_mut()
                .enumerate()
                .take(truncation + 1)
                .skip(1)
            {
                *value = i128::from(mu[index]);
            }
            mu.clear();
            let mut values = truncated.clone();
            for _ in 1..u32::from(*order) {
                values = dirichlet_convolution(&values, &truncated, bound)?;
            }
            Ok(values)
        }
        DynamicOp::DirichletTwist {
            modulus,
            char_index,
        } => {
            if *char_index != 0 {
                return Err(LabError::Invalid(
                    "DirichletTwist with char_index > 0 is not integer-valued in this evaluator"
                        .into(),
                ));
            }
            let mut values = vec![0i128; n + 1];
            for (index, value) in values.iter_mut().enumerate().skip(1) {
                if gcd_u32(index as u32, *modulus) == 1 {
                    *value = 1;
                }
            }
            Ok(values)
        }
        DynamicOp::RamanujanWeight { modulus } => {
            let q = *modulus;
            let mu = mobius_values(q);
            let divisors: Vec<u32> = (1..=q)
                .filter(|divisor| q.is_multiple_of(*divisor))
                .collect();
            let mut values = vec![0i128; n + 1];
            for (index, value) in values.iter_mut().enumerate().skip(1) {
                let index_u32 = index as u32;
                let mut total = 0i128;
                for divisor in &divisors {
                    if index_u32.is_multiple_of(*divisor) {
                        total += i128::from(*divisor) * i128::from(mu[(q / *divisor) as usize]);
                    }
                }
                *value = total;
            }
            Ok(values)
        }
        DynamicOp::SmoothWeight { .. }
        | DynamicOp::BilinearSlice { .. }
        | DynamicOp::TrilinearSlice { .. } => Err(LabError::Invalid(
            "the selected dynamic operator is not a one-variable integer arithmetic function"
                .into(),
        )),
    }
}

fn evaluate_core(
    core: &CoreNode,
    bound: u32,
    cache: &mut HashMap<CoreNode, Vec<i128>>,
) -> LabResult<Vec<i128>> {
    if let Some(cached) = cache.get(core) {
        return Ok(cached.clone());
    }
    let values = match core {
        CoreNode::Base(base) => evaluate_base(*base, bound)?,
        CoreNode::Dynamic(op) => evaluate_dynamic_op_values(op, bound)?,
        CoreNode::Trunc(cut, inner) => {
            let mut values = evaluate_core(inner, bound, cache)?;
            let keep = (*cut as usize).min(bound as usize);
            for value in values.iter_mut().skip(keep + 1) {
                *value = 0;
            }
            values
        }
        CoreNode::Conv(factors) => {
            if factors.is_empty() {
                return Err(LabError::Invalid("empty convolution node".into()));
            }
            let mut values = evaluate_core(&factors[0], bound, cache)?;
            for factor in &factors[1..] {
                let next = evaluate_core(factor, bound, cache)?;
                values = dirichlet_convolution(&values, &next, bound)?;
            }
            values
        }
    };
    cache.insert(core.clone(), values.clone());
    Ok(values)
}

/// Maximum evaluation bound for integer-ring identity checks.
pub const MAX_IDENTITY_BOUND: u32 = 4096;

/// Evaluates a canonical AST as an integer arithmetic function on `1..=bound`.
/// Unsupported non-integer operators (`Lambda`, `Log`, smooth weights and
/// slice operators) are rejected explicitly instead of being approximated.
pub fn evaluate_canonical_ast(ast: &CanonicalAst, bound: u32) -> LabResult<Vec<i128>> {
    if bound > MAX_IDENTITY_BOUND {
        return Err(LabError::Invalid(format!(
            "evaluation bound must be <= {MAX_IDENTITY_BOUND}"
        )));
    }
    let n = bound as usize;
    let mut cache: HashMap<CoreNode, Vec<i128>> = HashMap::new();
    let mut total = vec![0i128; n + 1];
    for (coefficient, core) in &ast.terms {
        let values = evaluate_core(core, bound, &mut cache)?;
        let coefficient_wide = i128::from(*coefficient);
        for index in 1..=n {
            let product = coefficient_wide
                .checked_mul(values[index])
                .ok_or_else(|| LabError::Invalid("evaluation coefficient overflow".into()))?;
            total[index] = total[index]
                .checked_add(product)
                .ok_or_else(|| LabError::Invalid("evaluation coefficient overflow".into()))?;
        }
    }
    Ok(total)
}

pub fn evaluate_dynamic_expression(expr: &DynExpr, bound: u32) -> LabResult<Vec<i128>> {
    let normalized = expr.normalize()?;
    evaluate_canonical_ast(&normalized, bound)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityMode {
    VaughanK1,
    HeathBrownK3,
}

impl IdentityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            IdentityMode::VaughanK1 => "vaughan_k1",
            IdentityMode::HeathBrownK3 => "heath_brown_k3",
        }
    }

    pub fn order(self) -> u8 {
        match self {
            IdentityMode::VaughanK1 => 1,
            IdentityMode::HeathBrownK3 => 3,
        }
    }

    pub fn statement(self) -> &'static str {
        match self {
            IdentityMode::VaughanK1 => "(1 - M_U*zeta)^1 = ((mu - M_U)*zeta)^1",
            IdentityMode::HeathBrownK3 => "(1 - M_U*zeta)^3 = ((mu - M_U)*zeta)^3",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityTerm {
    pub role: String,
    pub canonical_expr: String,
    pub canonical_fingerprint: String,
}

impl IdentityTerm {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("role", Json::String(self.role.clone())),
            ("canonical_expr", Json::String(self.canonical_expr.clone())),
            (
                "canonical_fingerprint",
                Json::String(self.canonical_fingerprint.clone()),
            ),
        ])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityCrossCheck {
    pub bound: u32,
    pub cutoff_den: u8,
    pub residual_zero: bool,
    pub lhs_rhs_equal: bool,
    pub matches_expected_relation: bool,
}

impl IdentityCrossCheck {
    fn to_json(&self) -> Json {
        Json::object(vec![
            ("bound", Json::Int(i64::from(self.bound))),
            ("cutoff_den", Json::Int(i64::from(self.cutoff_den))),
            ("residual_zero", Json::Bool(self.residual_zero)),
            ("lhs_rhs_equal", Json::Bool(self.lhs_rhs_equal)),
            (
                "matches_expected_relation",
                Json::Bool(self.matches_expected_relation),
            ),
        ])
    }
}

/// Result of the bounded signed-combination search that rediscovers a
/// convolution identity in the truncated power-convolution space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityDiscovery {
    pub mode: String,
    pub order: u8,
    pub statement: String,
    pub bound: u32,
    pub cutoff_den: u8,
    pub truncation_u: u32,
    pub basis: Vec<IdentityTerm>,
    pub coefficients: Vec<i64>,
    pub expected_coefficients: Vec<i64>,
    pub matches_expected_relation: bool,
    pub residual_l1: i128,
    pub max_abs_residual: i128,
    pub residual_zero: bool,
    pub checked_indices: u32,
    pub coefficient_bound: i64,
    pub search_space: u64,
    pub mitm_vector_entries: u64,
    pub zero_relations_found: usize,
    pub search_method: String,
    pub lhs_rhs_equal: bool,
    pub cross_check: Option<IdentityCrossCheck>,
    pub verified: bool,
}

impl IdentityDiscovery {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("mode", Json::String(self.mode.clone())),
            ("order", Json::Int(i64::from(self.order))),
            ("statement", Json::String(self.statement.clone())),
            ("bound", Json::Int(i64::from(self.bound))),
            ("cutoff_den", Json::Int(i64::from(self.cutoff_den))),
            ("truncation_u", Json::Int(i64::from(self.truncation_u))),
            (
                "basis",
                Json::Array(self.basis.iter().map(IdentityTerm::to_json).collect()),
            ),
            (
                "coefficients",
                Json::Array(
                    self.coefficients
                        .iter()
                        .map(|value| Json::Int(*value))
                        .collect(),
                ),
            ),
            (
                "expected_coefficients",
                Json::Array(
                    self.expected_coefficients
                        .iter()
                        .map(|value| Json::Int(*value))
                        .collect(),
                ),
            ),
            (
                "matches_expected_relation",
                Json::Bool(self.matches_expected_relation),
            ),
            ("residual_l1", json_i128(self.residual_l1)),
            ("max_abs_residual", json_i128(self.max_abs_residual)),
            ("residual_zero", Json::Bool(self.residual_zero)),
            (
                "checked_indices",
                Json::Int(i64::from(self.checked_indices)),
            ),
            ("coefficient_bound", Json::Int(self.coefficient_bound)),
            ("search_space", json_i128(i128::from(self.search_space))),
            (
                "mitm_vector_entries",
                json_i128(i128::from(self.mitm_vector_entries)),
            ),
            (
                "zero_relations_found",
                Json::Int(self.zero_relations_found as i64),
            ),
            ("search_method", Json::String(self.search_method.clone())),
            ("lhs_rhs_equal", Json::Bool(self.lhs_rhs_equal)),
            (
                "cross_check",
                self.cross_check
                    .as_ref()
                    .map(IdentityCrossCheck::to_json)
                    .unwrap_or(Json::Null),
            ),
            ("verified", Json::Bool(self.verified)),
        ])
    }
}

struct IdentitySpecs {
    specs: Vec<(String, DynExpr)>,
    expected: Vec<i64>,
    lhs: DynExpr,
    rhs: DynExpr,
}

fn build_identity_specs(mode: IdentityMode, cutoff_den: u8) -> LabResult<IdentitySpecs> {
    let epsilon = DynExpr::base(BaseOp::Mu).truncate(1);
    let one = DynExpr::base(BaseOp::One);
    let mu = DynExpr::base(BaseOp::Mu);
    let trunc_mu = |order: u8| -> LabResult<DynExpr> {
        Ok(DynExpr::dynamic(DynamicOp::trunc_mu_power(
            order, cutoff_den,
        )?))
    };
    let x = DynExpr::Conv(vec![trunc_mu(1)?, one.clone()]);
    let tail_sum = DynExpr::Sum(vec![(1, mu), (-1, trunc_mu(1)?)]);
    let y = DynExpr::Conv(vec![tail_sum, one.clone()]);
    match mode {
        IdentityMode::VaughanK1 => Ok(IdentitySpecs {
            specs: vec![
                ("lhs_constant_epsilon".to_string(), epsilon.clone()),
                ("lhs_trunc_mu_conv_zeta".to_string(), x.clone()),
                ("lhs_mu_tail_conv_zeta".to_string(), y.clone()),
            ],
            expected: vec![1, -1, -1],
            lhs: DynExpr::Sum(vec![(1, epsilon), (-1, x)]),
            rhs: y,
        }),
        IdentityMode::HeathBrownK3 => Ok(IdentitySpecs {
            specs: vec![
                ("lhs_constant_epsilon".to_string(), epsilon.clone()),
                ("lhs_trunc_mu_conv_zeta_power_1".to_string(), x.clone()),
                (
                    "lhs_trunc_mu_conv_zeta_power_2".to_string(),
                    DynExpr::Conv(vec![trunc_mu(2)?, one.clone(), one.clone()]),
                ),
                (
                    "lhs_trunc_mu_conv_zeta_power_3".to_string(),
                    DynExpr::Conv(vec![trunc_mu(3)?, one.clone(), one.clone(), one.clone()]),
                ),
                (
                    "rhs_mu_tail_conv_zeta_cube".to_string(),
                    y.clone().power(3)?,
                ),
            ],
            expected: vec![1, -3, 3, -1, -1],
            lhs: DynExpr::Sum(vec![(1, epsilon), (-1, x)]).power(3)?,
            rhs: y.power(3)?,
        }),
    }
}

fn evaluate_identity_specs(
    specs: &[(String, DynExpr)],
    bound: u32,
) -> LabResult<(Vec<IdentityTerm>, Vec<Vec<i128>>)> {
    let mut terms = Vec::with_capacity(specs.len());
    let mut vectors = Vec::with_capacity(specs.len());
    for (role, expr) in specs {
        let normalized = expr.normalize()?;
        let vector = evaluate_canonical_ast(&normalized, bound)?;
        terms.push(IdentityTerm {
            role: role.clone(),
            canonical_expr: normalized.canonical_string(),
            canonical_fingerprint: normalized.canonical_fingerprint(),
        });
        vectors.push(vector);
    }
    Ok((terms, vectors))
}

fn decode_coefficients(mut code: u64, count: usize, width: u64, bound: i64) -> Vec<i64> {
    let mut coefficients = Vec::with_capacity(count);
    for _ in 0..count {
        let digit = (code % width) as i64;
        code /= width;
        coefficients.push(digit - bound);
    }
    coefficients
}

fn linear_combo(vectors: &[Vec<i128>], coefficients: &[i64]) -> LabResult<Vec<i128>> {
    let dimension = vectors.first().map(Vec::len).unwrap_or(0);
    let mut sum = vec![0i128; dimension];
    for (vector, coefficient) in vectors.iter().zip(coefficients) {
        if *coefficient == 0 {
            continue;
        }
        let coefficient_wide = i128::from(*coefficient);
        for (slot, value) in sum.iter_mut().zip(vector) {
            let term = coefficient_wide
                .checked_mul(*value)
                .ok_or_else(|| LabError::Invalid("identity search coefficient overflow".into()))?;
            *slot = slot
                .checked_add(term)
                .ok_or_else(|| LabError::Invalid("identity search coefficient overflow".into()))?;
        }
    }
    Ok(sum)
}

struct RelationSearch {
    relations: Vec<Vec<i64>>,
    search_space: u64,
    mitm_vector_entries: u64,
}

/// Meet-in-the-middle enumeration of all coefficient vectors in
/// `[-coefficient_bound, coefficient_bound]^terms` whose signed combination of
/// basis vectors vanishes coefficient-by-coefficient.
fn search_signed_zero_relations(
    vectors: &[Vec<i128>],
    coefficient_bound: i64,
) -> LabResult<RelationSearch> {
    if vectors.is_empty() {
        return Err(LabError::Invalid("identity basis must not be empty".into()));
    }
    let dimension = vectors[0].len();
    if vectors.iter().any(|vector| vector.len() != dimension) {
        return Err(LabError::Invalid(
            "identity basis vectors must share one dimension".into(),
        ));
    }
    let term_count = vectors.len();
    let split = term_count / 2;
    let width = u64::try_from(2 * coefficient_bound + 1)
        .map_err(|_| LabError::Invalid("coefficient bound is out of range".into()))?;
    let left_space = width
        .checked_pow(split as u32)
        .ok_or_else(|| LabError::Invalid("identity search space overflow".into()))?;
    let right_space = width
        .checked_pow((term_count - split) as u32)
        .ok_or_else(|| LabError::Invalid("identity search space overflow".into()))?;
    let mut left_table: HashMap<Vec<i128>, Vec<Vec<i64>>> = HashMap::new();
    for code in 0..left_space {
        let coefficients = decode_coefficients(code, split, width, coefficient_bound);
        let sum = linear_combo(&vectors[..split], &coefficients)?;
        left_table.entry(sum).or_default().push(coefficients);
    }
    let mut relations = Vec::new();
    for code in 0..right_space {
        let coefficients = decode_coefficients(code, term_count - split, width, coefficient_bound);
        let sum = linear_combo(&vectors[split..], &coefficients)?;
        let negated: Vec<i128> = sum
            .iter()
            .map(|value| {
                value
                    .checked_neg()
                    .ok_or_else(|| LabError::Invalid("identity search coefficient overflow".into()))
            })
            .collect::<LabResult<Vec<i128>>>()?;
        if let Some(matches) = left_table.get(&negated) {
            for left in matches {
                let mut combined = left.clone();
                combined.extend(coefficients.iter().copied());
                if combined.iter().all(|coefficient| *coefficient == 0) {
                    continue;
                }
                relations.push(combined);
            }
        }
    }
    relations.sort();
    relations.dedup();
    Ok(RelationSearch {
        relations,
        search_space: width.saturating_pow(term_count as u32),
        mitm_vector_entries: left_space.saturating_add(right_space),
    })
}

fn residual_of(
    coefficients: &[i64],
    vectors: &[Vec<i128>],
    bound: u32,
) -> LabResult<(i128, i128, bool)> {
    let n = bound as usize;
    let mut residual = vec![0i128; n + 1];
    for (coefficient, vector) in coefficients.iter().zip(vectors) {
        let coefficient_wide = i128::from(*coefficient);
        for (slot, value) in residual.iter_mut().zip(vector) {
            let term = coefficient_wide
                .checked_mul(*value)
                .ok_or_else(|| LabError::Invalid("identity residual overflow".into()))?;
            *slot = slot
                .checked_add(term)
                .ok_or_else(|| LabError::Invalid("identity residual overflow".into()))?;
        }
    }
    let mut l1 = 0i128;
    let mut max_abs = 0i128;
    for value in residual.iter().skip(1) {
        let magnitude = value
            .checked_abs()
            .ok_or_else(|| LabError::Invalid("identity residual overflow".into()))?;
        l1 = l1
            .checked_add(magnitude)
            .ok_or_else(|| LabError::Invalid("identity residual overflow".into()))?;
        if magnitude > max_abs {
            max_abs = magnitude;
        }
    }
    Ok((l1, max_abs, l1 == 0))
}

/// Rediscovers a Vaughan (`K = 1`) or Heath-Brown (`K = 3`) convolution
/// identity by searching signed combinations in the truncated power space
/// generated by `TruncMuPower { order, cutoff_den }` and `One`, then verifies
/// the integer coefficient residual of the discovered relation.
pub fn search_identity_relation(
    mode: IdentityMode,
    cutoff_den: u8,
    bound: u32,
) -> LabResult<IdentityDiscovery> {
    if !(8..=MAX_IDENTITY_BOUND).contains(&bound) {
        return Err(LabError::Invalid(format!(
            "identity evaluation bound must be in 8..={MAX_IDENTITY_BOUND}"
        )));
    }
    if cutoff_den == 0 {
        return Err(LabError::Invalid("cutoff_den must be >= 1".into()));
    }
    let truncation_u = bound / u32::from(cutoff_den);
    if truncation_u == 0 {
        return Err(LabError::Invalid(format!(
            "cutoff_den {cutoff_den} leaves truncation U = 0 at bound {bound}"
        )));
    }
    let specs = build_identity_specs(mode, cutoff_den)?;
    let (terms, vectors) = evaluate_identity_specs(&specs.specs, bound)?;
    let lhs_vector = evaluate_dynamic_expression(&specs.lhs, bound)?;
    let rhs_vector = evaluate_dynamic_expression(&specs.rhs, bound)?;
    let lhs_rhs_equal = lhs_vector == rhs_vector;
    let coefficient_bound: i64 = if mode.order() == 3 { 3 } else { 1 };
    let relation_search = search_signed_zero_relations(&vectors, coefficient_bound)?;
    let matches_expected_relation = relation_search
        .relations
        .iter()
        .any(|relation| relation.as_slice() == specs.expected.as_slice());
    let coefficients = relation_search
        .relations
        .iter()
        .find(|relation| relation.as_slice() == specs.expected.as_slice())
        .cloned()
        .or_else(|| relation_search.relations.first().cloned())
        .unwrap_or_default();
    let (residual_l1, max_abs_residual, residual_zero) = if coefficients.len() == vectors.len() {
        residual_of(&coefficients, &vectors, bound)?
    } else {
        (-1, -1, false)
    };
    let cross_check = if bound < MAX_IDENTITY_BOUND {
        let cross_bound = (bound + 64).min(MAX_IDENTITY_BOUND);
        let (_, cross_vectors) = evaluate_identity_specs(&specs.specs, cross_bound)?;
        let cross_lhs = evaluate_dynamic_expression(&specs.lhs, cross_bound)?;
        let cross_rhs = evaluate_dynamic_expression(&specs.rhs, cross_bound)?;
        let (_, _, cross_residual_zero) = if coefficients.len() == cross_vectors.len() {
            residual_of(&coefficients, &cross_vectors, cross_bound)?
        } else {
            (-1, -1, false)
        };
        Some(IdentityCrossCheck {
            bound: cross_bound,
            cutoff_den,
            residual_zero: cross_residual_zero,
            lhs_rhs_equal: cross_lhs == cross_rhs,
            matches_expected_relation,
        })
    } else {
        None
    };
    let cross_ok = cross_check.as_ref().is_none_or(|check| {
        check.residual_zero && check.lhs_rhs_equal && check.matches_expected_relation
    });
    let verified = residual_zero && matches_expected_relation && lhs_rhs_equal && cross_ok;
    Ok(IdentityDiscovery {
        mode: mode.as_str().to_string(),
        order: mode.order(),
        statement: mode.statement().to_string(),
        bound,
        cutoff_den,
        truncation_u,
        basis: terms,
        coefficients,
        expected_coefficients: specs.expected,
        matches_expected_relation,
        residual_l1,
        max_abs_residual,
        residual_zero,
        checked_indices: bound,
        coefficient_bound,
        search_space: relation_search.search_space,
        mitm_vector_entries: relation_search.mitm_vector_entries,
        zero_relations_found: relation_search.relations.len(),
        search_method: "meet_in_the_middle_signed_combination_search".to_string(),
        lhs_rhs_equal,
        cross_check,
        verified,
    })
}

// ---------------------------------------------------------------------------
// Dynamic grammar expansion with canonical-family dedup and throughput
// enumeration benchmark.
// ---------------------------------------------------------------------------

const INSTANCES_PER_OPERATOR_KIND: usize = 4;
const RAW_VARIANTS_PER_INSTANCE: usize = 9;

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    fn pick(&mut self, choices: &[u32]) -> u32 {
        let index = (self.next_u64() % choices.len() as u64) as usize;
        choices[index]
    }
}

fn sample_dynamic_op(kind_index: usize, rng: &mut SplitMix64) -> LabResult<DynamicOp> {
    match kind_index {
        0 => {
            let modulus = rng.pick(&[3, 4, 5, 7, 8, 9, 11, 12, 13, 16]);
            let char_index = (rng.next_u64() % u64::from(modulus)) as u32;
            DynamicOp::dirichlet_twist(modulus, char_index)
        }
        1 => {
            let exponents: &[(u32, u32)] = &[
                (0, 1),
                (1, 8),
                (1, 6),
                (1, 5),
                (1, 4),
                (1, 3),
                (2, 5),
                (1, 2),
                (3, 5),
                (2, 3),
                (3, 4),
                (4, 5),
            ];
            let (u_num, u_den) = exponents[(rng.next_u64() % exponents.len() as u64) as usize];
            let (v_num, v_den) = exponents[(rng.next_u64() % exponents.len() as u64) as usize];
            DynamicOp::bilinear_slice(u_num, u_den, v_num, v_den)
        }
        2 => {
            let dens: &[u32] = &[2, 3, 4, 5, 6, 8, 10, 12];
            let u_den = rng.pick(dens);
            let v_den = rng.pick(dens);
            let w_den = rng.pick(dens);
            DynamicOp::trilinear_slice(u_den, v_den, w_den)
        }
        3 => DynamicOp::smooth_weight((1 + rng.next_u64() % 8) as u8),
        4 => DynamicOp::ramanujan_weight(rng.pick(&[1, 2, 3, 4, 5, 6, 8, 9, 10, 12, 16, 18, 24])),
        5 => {
            let order = (1 + rng.next_u64() % 5) as u8;
            let cutoff_den = rng.pick(&[2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 32, 64]) as u8;
            DynamicOp::trunc_mu_power(order, cutoff_den)
        }
        _ => Err(LabError::Invalid(
            "dynamic operator kind index is out of range".into(),
        )),
    }
}

fn raw_variants_for(op: &DynamicOp) -> LabResult<Vec<DynExpr>> {
    let base = DynExpr::Conv(vec![
        DynExpr::Dynamic(op.clone()),
        DynExpr::Base(BaseOp::One),
    ]);
    let one = DynExpr::Base(BaseOp::One);
    let variants = vec![
        // Base family: commutation, truncation idempotence and double negation.
        base.clone(),
        DynExpr::Conv(vec![one.clone(), DynExpr::Dynamic(op.clone())]),
        base.clone().truncate(16).truncate(16),
        base.clone().truncate(16),
        DynExpr::Sum(vec![(-1, DynExpr::Sum(vec![(-1, base.clone())]))]),
        // Associativity family: (One * O) * One and One * (O * One).
        DynExpr::Conv(vec![
            DynExpr::Conv(vec![
                DynExpr::Base(BaseOp::One),
                DynExpr::Dynamic(op.clone()),
            ]),
            DynExpr::Base(BaseOp::One),
        ]),
        DynExpr::Conv(vec![
            DynExpr::Base(BaseOp::One),
            DynExpr::Conv(vec![
                DynExpr::Dynamic(op.clone()),
                DynExpr::Base(BaseOp::One),
            ]),
        ]),
        // Signed-sum family: term order and subtraction normalization.
        DynExpr::Sum(vec![(1, base.clone()), (-1, one.clone())]),
        DynExpr::Sum(vec![(-1, one), (1, base)]),
    ];
    Ok(variants)
}

#[derive(Clone, Debug)]
pub struct OperatorFamilyCandidate {
    pub operator_kind: String,
    pub parameters: Json,
    pub canonical_expr: String,
    pub canonical_fingerprint: String,
    pub family_id: String,
    pub raw_variants: usize,
}

impl OperatorFamilyCandidate {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("operator_kind", Json::String(self.operator_kind.clone())),
            ("parameters", self.parameters.clone()),
            ("canonical_expr", Json::String(self.canonical_expr.clone())),
            (
                "canonical_fingerprint",
                Json::String(self.canonical_fingerprint.clone()),
            ),
            ("family_id", Json::String(self.family_id.clone())),
            ("raw_variants", Json::Int(self.raw_variants as i64)),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct DynamicGrammarReport {
    pub seed: u64,
    pub budget: usize,
    pub grammar_instances: usize,
    pub total_generated: usize,
    pub unique_families: usize,
    pub duplicate_occurrences: usize,
    pub dedup_rate: Rational,
    pub families_by_operator: Vec<(String, usize)>,
    pub candidates: Vec<OperatorFamilyCandidate>,
    pub budget_exhausted: bool,
    pub exhausted: bool,
    pub stop_reason: Option<String>,
    pub max_raw_variants: usize,
}

impl DynamicGrammarReport {
    pub fn dedup_rate_ppm(&self) -> i128 {
        if self.total_generated == 0 {
            return 0;
        }
        (i128::from(self.duplicate_occurrences as i64) * 1_000_000)
            / i128::from(self.total_generated as i64)
    }

    pub fn to_json(&self) -> Json {
        let by_operator = self
            .families_by_operator
            .iter()
            .map(|(kind, count)| {
                Json::object(vec![
                    ("operator_kind", Json::String(kind.clone())),
                    ("families", Json::Int(*count as i64)),
                ])
            })
            .collect();
        Json::object(vec![
            ("seed", Json::String(self.seed.to_string())),
            (
                "budget",
                Json::Int(i64::try_from(self.budget).unwrap_or(i64::MAX)),
            ),
            (
                "grammar_instances",
                Json::Int(self.grammar_instances as i64),
            ),
            ("total_generated", Json::Int(self.total_generated as i64)),
            ("unique_families", Json::Int(self.unique_families as i64)),
            (
                "duplicate_occurrences",
                Json::Int(self.duplicate_occurrences as i64),
            ),
            ("dedup_rate", Json::String(self.dedup_rate.to_string())),
            ("dedup_rate_ppm", json_i128(self.dedup_rate_ppm())),
            ("families_by_operator", Json::Array(by_operator)),
            (
                "candidates",
                Json::Array(
                    self.candidates
                        .iter()
                        .map(OperatorFamilyCandidate::to_json)
                        .collect(),
                ),
            ),
            ("budget_exhausted", Json::Bool(self.budget_exhausted)),
            ("exhausted", Json::Bool(self.exhausted)),
            (
                "stop_reason",
                self.stop_reason
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
                    .unwrap_or(Json::Null),
            ),
            ("max_raw_variants", Json::Int(self.max_raw_variants as i64)),
        ])
    }
}

/// Expands the seeded dynamic grammar, normalizes every raw syntax variant to
/// its canonical AST and keeps exactly one representative per algebraic family
/// (identified by the SHA-256 `canonical_fingerprint`).  Budget exhaustion is
/// reported explicitly and never mistaken for grammar exhaustion.
pub fn expand_dynamic_grammar(seed: u64, budget: usize) -> LabResult<DynamicGrammarReport> {
    let mut rng = SplitMix64::new(seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut instances = Vec::new();
    for kind_index in 0..DYNAMIC_OPERATOR_KINDS.len() {
        for _ in 0..INSTANCES_PER_OPERATOR_KIND {
            instances.push(sample_dynamic_op(kind_index, &mut rng)?);
        }
    }
    let mut fingerprint_to_index: HashMap<String, usize> = HashMap::new();
    let mut candidates: Vec<OperatorFamilyCandidate> = Vec::new();
    let mut families_by_operator: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_generated = 0usize;
    let mut duplicate_occurrences = 0usize;
    let mut budget_exhausted = false;
    if budget == 0 {
        budget_exhausted = true;
    } else {
        'outer: for op in &instances {
            let variants = raw_variants_for(op)?;
            if variants.len() != RAW_VARIANTS_PER_INSTANCE {
                return Err(LabError::Invalid(format!(
                    "raw variant template produced {} variants instead of {RAW_VARIANTS_PER_INSTANCE}",
                    variants.len()
                )));
            }
            for variant in &variants {
                if total_generated >= budget {
                    budget_exhausted = true;
                    break 'outer;
                }
                total_generated += 1;
                let normalized = variant.normalize()?;
                let fingerprint = normalized.canonical_fingerprint();
                if let Some(index) = fingerprint_to_index.get(&fingerprint) {
                    candidates[*index].raw_variants += 1;
                    duplicate_occurrences += 1;
                } else {
                    let family_id = normalized.family_id();
                    let index = candidates.len();
                    fingerprint_to_index.insert(fingerprint.clone(), index);
                    *families_by_operator
                        .entry(op.kind().to_string())
                        .or_insert(0) += 1;
                    candidates.push(OperatorFamilyCandidate {
                        operator_kind: op.kind().to_string(),
                        parameters: op.parameters_json(),
                        canonical_expr: normalized.canonical_string(),
                        canonical_fingerprint: fingerprint,
                        family_id,
                        raw_variants: 1,
                    });
                }
            }
        }
    }
    let unique_families = candidates.len();
    let dedup_rate = if total_generated == 0 {
        Rational::ZERO
    } else {
        Rational::new(duplicate_occurrences as i128, total_generated as i128)
            .map_err(LabError::Invalid)?
    };
    let exhausted = !budget_exhausted;
    let stop_reason = if budget == 0 {
        Some("budget_zero".to_string())
    } else if budget_exhausted {
        Some("budget_exhausted".to_string())
    } else if total_generated == 0 {
        Some("no_dynamic_candidates".to_string())
    } else {
        Some("grammar_exhausted".to_string())
    };
    let max_raw_variants = candidates
        .iter()
        .map(|candidate| candidate.raw_variants)
        .max()
        .unwrap_or(0);
    Ok(DynamicGrammarReport {
        seed,
        budget,
        grammar_instances: instances.len(),
        total_generated,
        unique_families,
        duplicate_occurrences,
        dedup_rate,
        families_by_operator: families_by_operator.into_iter().collect(),
        candidates,
        budget_exhausted,
        exhausted,
        stop_reason,
        max_raw_variants,
    })
}

fn throughput_operator(index: u64, seed: u64) -> LabResult<DynamicOp> {
    let kind = index % DYNAMIC_OPERATOR_KINDS.len() as u64;
    let slot = index / DYNAMIC_OPERATOR_KINDS.len() as u64;
    let mixed = slot.wrapping_add(seed.rotate_left(17) ^ 0xD1B5_4A32_D192_ED03);
    match kind {
        0 => {
            let modulus = 3 + (mixed % 14) as u32;
            let char_index = ((mixed / 14) % u64::from(modulus)) as u32;
            DynamicOp::dirichlet_twist(modulus, char_index)
        }
        1 => {
            let dens: [u32; 8] = [2, 3, 4, 5, 6, 8, 10, 12];
            let u_den = dens[(mixed % 8) as usize];
            let u_num = ((mixed / 8) % u64::from(u_den + 1)) as u32;
            let v_den = dens[((mixed / 64) % 8) as usize];
            let v_num = ((mixed / 512) % u64::from(v_den + 1)) as u32;
            DynamicOp::bilinear_slice(u_num, u_den, v_num, v_den)
        }
        2 => {
            let dens: [u32; 8] = [2, 3, 4, 5, 6, 8, 10, 12];
            let u_den = dens[(mixed % 8) as usize];
            let v_den = dens[((mixed / 8) % 8) as usize];
            let w_den = dens[((mixed / 64) % 8) as usize];
            DynamicOp::trilinear_slice(u_den, v_den, w_den)
        }
        3 => DynamicOp::smooth_weight((1 + mixed % 8) as u8),
        4 => DynamicOp::ramanujan_weight(1 + (mixed % 24) as u32),
        _ => {
            let order = (1 + mixed % 5) as u8;
            let cutoffs: [u8; 12] = [2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 32, 64];
            let cutoff_den = cutoffs[((mixed / 8) % 12) as usize];
            DynamicOp::trunc_mu_power(order, cutoff_den)
        }
    }
}

#[derive(Clone, Debug)]
pub struct CandidateEnumerationBenchmark {
    pub seed: u64,
    pub candidates_enumerated: u64,
    pub unique_fingerprints: usize,
    pub minimum_required: u64,
    pub elapsed_ms: f64,
    pub candidates_per_sec: f64,
    pub meets_minimum: bool,
    pub enumeration_mode: String,
}

impl CandidateEnumerationBenchmark {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("seed", Json::String(self.seed.to_string())),
            (
                "candidates_enumerated",
                json_i128(i128::from(self.candidates_enumerated)),
            ),
            (
                "unique_fingerprints",
                Json::Int(self.unique_fingerprints as i64),
            ),
            (
                "minimum_required",
                json_i128(i128::from(self.minimum_required)),
            ),
            ("elapsed_ms", Json::Float(self.elapsed_ms)),
            ("candidates_per_sec", Json::Float(self.candidates_per_sec)),
            ("meets_minimum", Json::Bool(self.meets_minimum)),
            (
                "enumeration_mode",
                Json::String(self.enumeration_mode.clone()),
            ),
        ])
    }
}

/// Enumerates, canonicalizes and SHA-256 fingerprints `candidates_enumerated`
/// seeded dynamic operator expressions.  Timing is measured with
/// `std::time::Instant`; the candidate count and fingerprint set are fully
/// deterministic for a fixed seed.
pub fn benchmark_candidate_enumeration(
    seed: u64,
    candidates_enumerated: u64,
    minimum_required: u64,
) -> LabResult<CandidateEnumerationBenchmark> {
    let started = std::time::Instant::now();
    let mut fingerprints: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(candidates_enumerated as usize);
    for index in 0..candidates_enumerated {
        let op = throughput_operator(index, seed)?;
        let expression = match (index / 6) % 3 {
            0 => DynExpr::Conv(vec![DynExpr::Dynamic(op), DynExpr::Base(BaseOp::One)]),
            1 => DynExpr::Conv(vec![DynExpr::Base(BaseOp::One), DynExpr::Dynamic(op)]).truncate(16),
            _ => DynExpr::Sum(vec![
                (
                    1,
                    DynExpr::Conv(vec![DynExpr::Dynamic(op), DynExpr::Base(BaseOp::One)]),
                ),
                (-1, DynExpr::Base(BaseOp::One)),
            ]),
        };
        let normalized = expression.normalize()?;
        fingerprints.insert(normalized.canonical_fingerprint());
    }
    let elapsed = started.elapsed();
    let elapsed_seconds = elapsed.as_secs_f64();
    let candidates_per_sec = if elapsed_seconds > 0.0 {
        candidates_enumerated as f64 / elapsed_seconds
    } else {
        0.0
    };
    let unique_fingerprints = fingerprints.len();
    Ok(CandidateEnumerationBenchmark {
        seed,
        candidates_enumerated,
        unique_fingerprints,
        minimum_required,
        elapsed_ms: elapsed_seconds * 1000.0,
        candidates_per_sec,
        meets_minimum: candidates_enumerated >= minimum_required,
        enumeration_mode: "normalize_ast_and_sha256_fingerprint".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbolic_dict::{
        build_dictionary, separator_vector, target_vector, verify_separator,
    };

    #[test]
    fn separator_driven_expansion_keeps_only_nonzero_candidates() {
        let terms = build_dictionary();
        let y = separator_vector();
        verify_separator(&terms, &target_vector(), &y).unwrap();
        let report = expand_dictionary_from_separator(&terms, &y, 24).unwrap();
        assert!(!report.candidates.is_empty());
        assert!(report.candidates.len() <= 24);
        for candidate in &report.candidates {
            assert_ne!(candidate.dot_with_separator, 0);
            assert!(candidate.family_id.starts_with("parity725-op-"));
        }
        let unique: BTreeSet<&str> = report.new_families.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), report.new_families.len());
        assert!(report.lean_scaffold.contains("#print axioms op_0"));
        assert!(report
            .lean_scaffold
            .contains("syntax placeholder only; no analytic theorem is claimed"));
        assert!(report
            .lean_scaffold
            .contains(&report.candidates[0].canonical_expr));
        let json = report.to_json();
        assert_eq!(
            json.get("stop_reason").and_then(Json::as_str),
            Some("budget_exhausted")
        );
    }

    #[test]
    fn repeated_expansion_reaches_equivalent_rewrites_only_stop() {
        let terms = build_dictionary();
        let y = separator_vector();
        let first = expand_dictionary_from_separator(&terms, &y, usize::MAX / 2).unwrap();
        assert!(!first.new_families.is_empty());
        assert_eq!(first.stop_reason.as_deref(), Some("grammar_exhausted"));
        assert!(first.exhausted);
        assert!(!first.budget_exhausted);

        let mut extended = terms.clone();
        for candidate in &first.candidates {
            extended.push(DictTerm {
                expr: candidate.canonical_expr.clone(),
                kind: crate::symbolic_dict::TermKind::Short,
                mask: [0i8; 9],
            });
        }
        let second = expand_dictionary_from_separator(&extended, &y, usize::MAX / 2).unwrap();
        assert!(second.new_families.is_empty());
        assert!(second.candidates.is_empty());
        assert_eq!(
            second.stop_reason.as_deref(),
            Some("equivalent_rewrites_only")
        );
    }

    #[test]
    fn grammar_masks_and_canonical_forms_are_deterministic() {
        for base in [
            BaseOp::Mu,
            BaseOp::Lambda,
            BaseOp::One,
            BaseOp::Log,
            BaseOp::Liouville,
            BaseOp::DivisorK(2),
            BaseOp::DirichletChar(3),
        ] {
            assert_eq!(base.mask(), base.mask());
            assert!(!base.canonical().is_empty());
        }
        let expr = Expr::Conv(
            Box::new(Expr::Base(BaseOp::Log)),
            Box::new(Expr::Base(BaseOp::Mu)),
        );
        let swapped = Expr::Conv(
            Box::new(Expr::Base(BaseOp::Mu)),
            Box::new(Expr::Base(BaseOp::Log)),
        );
        assert_eq!(expr.canonical(), swapped.canonical());
        assert_eq!(family_id_for_expr(&expr), family_id_for_expr(&swapped));
        assert_eq!(expr.mask(), swapped.mask());
    }

    #[test]
    fn budget_zero_exact_cap_exhaustion_and_overflow_are_explicit() {
        let terms = build_dictionary();
        let y = separator_vector();
        let all = expand_dictionary_from_separator(&terms, &y, usize::MAX / 2).unwrap();
        let accepted = all.candidates.len();
        assert!(accepted > 0);
        assert_eq!(all.explored_expressions, accepted + all.pruned_expressions);
        assert!(all.pruned_expressions > 0);

        let zero = expand_dictionary_from_separator(&terms, &y, 0).unwrap();
        assert!(zero.candidates.is_empty());
        assert_eq!(zero.explored_expressions, 0);
        assert_eq!(zero.pruned_expressions, 0);
        assert!(zero.budget_exhausted);
        assert!(!zero.exhausted);
        assert_eq!(zero.stop_reason.as_deref(), Some("budget_zero"));

        let exact = expand_dictionary_from_separator(&terms, &y, accepted).unwrap();
        assert_eq!(exact.candidates.len(), accepted);
        assert!(exact.budget_exhausted);
        assert!(!exact.exhausted);
        assert_eq!(exact.stop_reason.as_deref(), Some("budget_exhausted"));

        let cap = expand_dictionary_from_separator(&terms, &y, accepted - 1).unwrap();
        assert_eq!(cap.candidates.len(), accepted - 1);
        assert!(cap.budget_exhausted);
        assert!(!cap.exhausted);
        assert_eq!(cap.stop_reason.as_deref(), Some("budget_exhausted"));

        let over = expand_dictionary_from_separator(&terms, &y, accepted + 1000).unwrap();
        assert!(over.exhausted);
        assert!(!over.budget_exhausted);
        assert_eq!(over.candidates.len(), accepted);
        assert_eq!(over.stop_reason.as_deref(), Some("grammar_exhausted"));

        // High parameters must not overflow the mask arithmetic.
        let expand = Expr::Conv(
            Box::new(Expr::Base(BaseOp::DivisorK(u8::MAX))),
            Box::new(Expr::Base(BaseOp::DirichletChar(u32::MAX))),
        );
        let _ = expand.mask();
        let rough = Expr::Rough(
            u32::MAX,
            Box::new(Expr::WeightedShift(
                i32::MIN,
                Box::new(Expr::Base(BaseOp::Log)),
            )),
        );
        let _ = rough.mask();
        let smooth = Expr::Smooth(
            u32::MAX,
            Box::new(Expr::Reflect(u32::MAX, Box::new(Expr::Base(BaseOp::One)))),
        );
        let _ = smooth.mask();
    }

    #[test]
    fn existing_family_ids_use_canonical_conv_order() {
        let terms = build_dictionary();
        let y = separator_vector();
        let all = expand_dictionary_from_separator(&terms, &y, usize::MAX / 2).unwrap();
        let conv_mu_log = all
            .candidates
            .iter()
            .find(|candidate| candidate.canonical_expr == "conv(log, mu)")
            .expect("conv(log, mu) candidate");
        let mut extended = terms.clone();
        extended.push(DictTerm {
            expr: "conv(mu, log)".to_string(),
            kind: crate::symbolic_dict::TermKind::Short,
            mask: [0i8; 9],
        });
        for candidate in &all.candidates {
            if candidate.family_id == conv_mu_log.family_id {
                continue;
            }
            extended.push(DictTerm {
                expr: candidate.canonical_expr.clone(),
                kind: crate::symbolic_dict::TermKind::Short,
                mask: [0i8; 9],
            });
        }
        let report = expand_dictionary_from_separator(&extended, &y, usize::MAX / 2).unwrap();
        assert!(report.candidates.is_empty());
        assert!(report.new_families.is_empty());
        assert!(report.duplicate_families.contains(&conv_mu_log.family_id));
        assert_eq!(
            report.stop_reason.as_deref(),
            Some("equivalent_rewrites_only")
        );
    }

    fn sample_dynamic_ops() -> Vec<DynamicOp> {
        vec![
            DynamicOp::dirichlet_twist(5, 1).unwrap(),
            DynamicOp::bilinear_slice(1, 2, 1, 3).unwrap(),
            DynamicOp::trilinear_slice(2, 3, 4).unwrap(),
            DynamicOp::smooth_weight(2).unwrap(),
            DynamicOp::ramanujan_weight(5).unwrap(),
            DynamicOp::trunc_mu_power(3, 4).unwrap(),
        ]
    }

    #[test]
    fn dynamic_operator_constructors_validate_parameters_and_are_canonical() {
        assert_eq!(DYNAMIC_OPERATOR_KINDS.len(), 6);
        assert!(DynamicOp::dirichlet_twist(0, 0).is_err());
        assert!(DynamicOp::dirichlet_twist(3, 3).is_err());
        assert!(DynamicOp::dirichlet_twist(3, 2).is_ok());
        assert!(DynamicOp::bilinear_slice(1, 2, 2, 3).is_ok());
        assert!(DynamicOp::bilinear_slice(1, 0, 1, 2).is_err());
        assert!(DynamicOp::bilinear_slice(3, 2, 1, 2).is_err());
        assert!(DynamicOp::bilinear_slice(1, 2, 4, 3).is_err());
        assert!(DynamicOp::trilinear_slice(2, 0, 3).is_err());
        assert!(DynamicOp::trilinear_slice(2, 3, 4).is_ok());
        assert!(DynamicOp::smooth_weight(0).is_err());
        assert!(DynamicOp::smooth_weight(2).is_ok());
        assert!(DynamicOp::ramanujan_weight(0).is_err());
        assert!(DynamicOp::ramanujan_weight(5).is_ok());
        assert!(DynamicOp::trunc_mu_power(0, 4).is_err());
        assert!(DynamicOp::trunc_mu_power(2, 0).is_err());
        assert!(DynamicOp::trunc_mu_power(3, 4).is_ok());

        let ops = sample_dynamic_ops();
        let kinds: BTreeSet<String> = ops.iter().map(|op| op.kind().to_string()).collect();
        let expected: BTreeSet<String> = DYNAMIC_OPERATOR_KINDS
            .iter()
            .map(|kind| kind.to_string())
            .collect();
        assert_eq!(kinds, expected);
        assert_eq!(
            ops[0].canonical(),
            "dirichlet_twist(modulus=5,char_index=1)"
        );
        assert_eq!(ops[1].canonical(), "bilinear_slice(u=1/2,v=1/3)");
        assert_eq!(ops[2].canonical(), "trilinear_slice(u=1/2,v=1/3,w=1/4)");
        assert_eq!(ops[3].canonical(), "smooth_weight(degree=2)");
        assert_eq!(ops[4].canonical(), "ramanujan_weight(modulus=5)");
        assert_eq!(ops[5].canonical(), "trunc_mu_power(order=3,cutoff_den=4)");
        for op in &ops {
            op.validate().unwrap();
            assert!(!op.parameters_json().as_object().unwrap().is_empty());
        }
    }

    #[test]
    fn canonical_ast_normalizes_commutativity_associativity_signs_and_truncation() {
        let one = DynExpr::base(BaseOp::One);
        let mu = DynExpr::base(BaseOp::Mu);
        let twist = DynExpr::dynamic(DynamicOp::dirichlet_twist(5, 1).unwrap());
        let trunc = DynExpr::dynamic(DynamicOp::trunc_mu_power(2, 4).unwrap());

        let left = DynExpr::conv(vec![
            twist.clone(),
            DynExpr::conv(vec![mu.clone(), one.clone()]),
        ]);
        let right = DynExpr::conv(vec![
            DynExpr::conv(vec![one.clone(), twist.clone()]),
            mu.clone(),
        ]);
        let normalized_left = left.normalize().unwrap();
        let normalized_right = right.normalize().unwrap();
        assert_eq!(normalized_left, normalized_right);
        assert_eq!(
            normalized_left.canonical_string(),
            normalized_right.canonical_string()
        );
        assert_eq!(
            normalized_left.canonical_fingerprint(),
            normalized_right.canonical_fingerprint()
        );
        assert_eq!(normalized_left.canonical_fingerprint().len(), 64);
        assert!(normalized_left.family_id().starts_with("parity725-ast-"));
        assert_eq!(
            normalized_left.canonical_string(),
            "sum(1*conv(mu, one, dirichlet_twist(modulus=5,char_index=1)))"
        );

        // Truncation idempotence and distribution over signed sums.
        let base = DynExpr::conv(vec![mu.clone(), one.clone()]);
        assert_eq!(
            base.clone().truncate(32).truncate(32).normalize().unwrap(),
            base.clone().truncate(32).normalize().unwrap()
        );
        assert_eq!(
            base.clone()
                .truncate(32)
                .normalize()
                .unwrap()
                .canonical_string(),
            "sum(1*trunc(32, conv(mu, one)))"
        );
        let signed = DynExpr::sum(vec![(1, base.clone()), (-1, trunc.clone())]);
        let distributed = DynExpr::sum(vec![
            (1, base.clone().truncate(8)),
            (-1, trunc.clone().truncate(8)),
        ]);
        assert_eq!(
            signed.clone().truncate(8).normalize().unwrap(),
            distributed.normalize().unwrap()
        );

        // Sign normalization: subtraction order, like-term merging, double negation.
        let signed_reordered = DynExpr::Sum(vec![
            (-1, trunc.clone()),
            (1, base.clone()),
            (1, base.clone()),
            (-1, base.clone()),
        ]);
        assert_eq!(
            signed.normalize().unwrap(),
            signed_reordered.normalize().unwrap()
        );
        assert_eq!(
            base.clone().negate().negate().normalize().unwrap(),
            base.normalize().unwrap()
        );
        let doubled = DynExpr::sum(vec![(1, base.clone()), (1, base.clone())])
            .normalize()
            .unwrap();
        assert_eq!(doubled.terms.len(), 1);
        assert_eq!(doubled.terms[0].0, 2);
        let cancelled = DynExpr::sum(vec![(1, base.clone()), (-1, base.clone())])
            .normalize()
            .unwrap();
        assert!(cancelled.is_zero());
        assert_eq!(cancelled.canonical_string(), "zero");
        assert_ne!(
            base.normalize().unwrap().canonical_fingerprint(),
            base.clone()
                .negate()
                .normalize()
                .unwrap()
                .canonical_fingerprint()
        );
        assert!(DynExpr::conv(vec![]).normalize().is_err());
        assert!(DynExpr::base(BaseOp::Mu).power(0).is_err());
    }

    #[test]
    fn dynamic_grammar_keeps_one_representative_per_algebraic_family() {
        let report = expand_dynamic_grammar(725, usize::MAX / 2).unwrap();
        assert_eq!(report.grammar_instances, 24);
        assert_eq!(report.total_generated, 24 * RAW_VARIANTS_PER_INSTANCE);
        assert_eq!(report.candidates.len(), report.unique_families);
        assert_eq!(
            report.duplicate_occurrences,
            report.total_generated - report.unique_families
        );
        assert!(
            report.unique_families >= 24 && report.unique_families <= 24 * 4,
            "unexpected unique family count {}",
            report.unique_families
        );
        assert!(report.exhausted);
        assert!(!report.budget_exhausted);
        assert_eq!(report.stop_reason.as_deref(), Some("grammar_exhausted"));
        assert_eq!(
            report.dedup_rate,
            Rational::new(
                report.duplicate_occurrences as i128,
                report.total_generated as i128
            )
            .unwrap()
        );
        assert!(report.dedup_rate.is_positive());
        assert_eq!(
            report.dedup_rate_ppm(),
            (i128::from(report.duplicate_occurrences as i64) * 1_000_000)
                / i128::from(report.total_generated as i64)
        );
        assert_eq!(report.families_by_operator.len(), 6);
        assert!(report
            .families_by_operator
            .iter()
            .all(|(_, count)| *count > 0));
        let observed_max = report
            .candidates
            .iter()
            .map(|candidate| candidate.raw_variants)
            .max()
            .unwrap();
        assert_eq!(report.max_raw_variants, observed_max);
        assert!(
            (2..=6).contains(&report.max_raw_variants),
            "unexpected max raw variants {}",
            report.max_raw_variants
        );
        let fingerprints: BTreeSet<&str> = report
            .candidates
            .iter()
            .map(|candidate| candidate.canonical_fingerprint.as_str())
            .collect();
        assert_eq!(fingerprints.len(), report.unique_families);
        for candidate in &report.candidates {
            assert_eq!(candidate.canonical_fingerprint.len(), 64);
            assert!(candidate.family_id.starts_with("parity725-ast-"));
            assert!(candidate.raw_variants >= 1);
            assert!(!candidate.canonical_expr.is_empty());
        }
        let again = expand_dynamic_grammar(725, usize::MAX / 2).unwrap();
        assert_eq!(report.to_json(), again.to_json());
        let other_seed = expand_dynamic_grammar(726, usize::MAX / 2).unwrap();
        assert_ne!(report.to_json(), other_seed.to_json());

        let zero = expand_dynamic_grammar(725, 0).unwrap();
        assert_eq!(zero.total_generated, 0);
        assert!(zero.budget_exhausted);
        assert!(!zero.exhausted);
        assert_eq!(zero.stop_reason.as_deref(), Some("budget_zero"));
        let capped = expand_dynamic_grammar(725, 10).unwrap();
        assert_eq!(capped.total_generated, 10);
        assert!(capped.budget_exhausted);
        assert!(!capped.exhausted);
        assert_eq!(capped.stop_reason.as_deref(), Some("budget_exhausted"));
        let exact = expand_dynamic_grammar(725, report.total_generated).unwrap();
        assert_eq!(exact.total_generated, report.total_generated);
        assert!(exact.exhausted);
        assert_eq!(exact.stop_reason.as_deref(), Some("grammar_exhausted"));
    }

    #[test]
    fn vaughan_identity_is_rediscovered_with_exact_integer_residual() {
        let discovery = search_identity_relation(IdentityMode::VaughanK1, 64, 256).unwrap();
        assert_eq!(discovery.order, 1);
        assert_eq!(discovery.truncation_u, 4);
        assert_eq!(discovery.basis.len(), 3);
        assert_eq!(discovery.coefficients, vec![1, -1, -1]);
        assert_eq!(discovery.expected_coefficients, vec![1, -1, -1]);
        assert!(discovery.matches_expected_relation);
        assert!(discovery.residual_zero);
        assert_eq!(discovery.residual_l1, 0);
        assert_eq!(discovery.max_abs_residual, 0);
        assert!(discovery.lhs_rhs_equal);
        assert_eq!(discovery.search_space, 27);
        assert_eq!(discovery.zero_relations_found, 2);
        assert!(discovery.verified);
        let cross = discovery.cross_check.as_ref().expect("cross check");
        assert_eq!(cross.bound, 320);
        assert!(cross.residual_zero);
        assert!(cross.lhs_rhs_equal);
        assert!(cross.matches_expected_relation);
        let again = search_identity_relation(IdentityMode::VaughanK1, 64, 256).unwrap();
        assert_eq!(discovery.to_json(), again.to_json());
        assert_eq!(
            discovery.to_json().get("verified").and_then(Json::as_bool),
            Some(true)
        );
    }

    #[test]
    fn heath_brown_k3_identity_is_rediscovered_with_exact_integer_residual() {
        let discovery = search_identity_relation(IdentityMode::HeathBrownK3, 64, 256).unwrap();
        assert_eq!(discovery.order, 3);
        assert_eq!(discovery.truncation_u, 4);
        assert_eq!(discovery.basis.len(), 5);
        assert_eq!(discovery.coefficients, vec![1, -3, 3, -1, -1]);
        assert_eq!(discovery.expected_coefficients, vec![1, -3, 3, -1, -1]);
        assert!(discovery.matches_expected_relation);
        assert!(discovery.residual_zero);
        assert_eq!(discovery.residual_l1, 0);
        assert_eq!(discovery.max_abs_residual, 0);
        assert!(discovery.lhs_rhs_equal);
        assert_eq!(discovery.search_space, 16807);
        assert_eq!(discovery.mitm_vector_entries, 392);
        assert_eq!(discovery.zero_relations_found, 2);
        assert!(discovery.verified);
        assert!(discovery
            .basis
            .iter()
            .any(|term| term.role == "rhs_mu_tail_conv_zeta_cube"));
        let cross = discovery.cross_check.as_ref().expect("cross check");
        assert_eq!(cross.bound, 320);
        assert!(cross.residual_zero);
        assert!(cross.lhs_rhs_equal);

        // The rediscovery is non-trivial at U = 4, bound = 256: the tail cube
        // has non-zero integer coefficients beyond the base-point vanishing range.
        let tail = DynExpr::Conv(vec![
            DynExpr::Sum(vec![
                (1, DynExpr::base(BaseOp::Mu)),
                (
                    -1,
                    DynExpr::dynamic(DynamicOp::trunc_mu_power(1, 64).unwrap()),
                ),
            ]),
            DynExpr::base(BaseOp::One),
        ])
        .power(3)
        .unwrap();
        let tail_values = evaluate_dynamic_expression(&tail, 256).unwrap();
        assert!(tail_values.iter().skip(1).any(|value| *value != 0));
        assert_eq!(tail_values.len(), 257);
    }

    #[test]
    fn identity_search_rejects_degenerate_parameters() {
        assert!(search_identity_relation(IdentityMode::VaughanK1, 0, 64).is_err());
        assert!(search_identity_relation(IdentityMode::VaughanK1, 64, 7).is_err());
        assert!(search_identity_relation(IdentityMode::VaughanK1, 128, 64).is_err());
        assert!(search_identity_relation(IdentityMode::HeathBrownK3, 64, 64).is_ok());
        assert_eq!(
            search_identity_relation(IdentityMode::HeathBrownK3, 64, 64)
                .unwrap()
                .truncation_u,
            1
        );
    }

    #[test]
    fn candidate_enumeration_benchmark_is_deterministic_and_reports_minimum() {
        let first = benchmark_candidate_enumeration(725, 5_000, 5_000).unwrap();
        let second = benchmark_candidate_enumeration(725, 5_000, 5_000).unwrap();
        assert_eq!(first.candidates_enumerated, 5_000);
        assert_eq!(first.unique_fingerprints, second.unique_fingerprints);
        assert!(first.unique_fingerprints > 0);
        assert!(first.meets_minimum);
        assert!(first.candidates_per_sec > 0.0);
        assert_eq!(
            first.enumeration_mode,
            "normalize_ast_and_sha256_fingerprint"
        );
        let short = benchmark_candidate_enumeration(725, 10, 100_000).unwrap();
        assert!(!short.meets_minimum);
        assert_eq!(short.minimum_required, 100_000);
        assert_eq!(
            short
                .to_json()
                .get("candidates_enumerated")
                .and_then(Json::as_i64),
            Some(10)
        );
    }
}
