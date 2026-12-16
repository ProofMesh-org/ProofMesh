//! Deterministic rational dual-certificate optimizer for the Harman/Buchstab
//! sieve-region relaxation (#725 Slice 2).
//!
//! Every number in the solver and its verifier is an exact `i128` rational.
//! No floating-point value participates in feasibility checks or certificates.

use crate::json::Json;
use std::cmp::Ordering;
use std::fmt;

const VARIABLES: usize = 3;

/// Exact rational number with positive denominator and canonical reduction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rational {
    num: i128,
    den: i128,
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    if a == 0 {
        1
    } else {
        a
    }
}

impl Rational {
    pub const ZERO: Rational = Rational { num: 0, den: 1 };
    pub const ONE: Rational = Rational { num: 1, den: 1 };

    pub fn new(num: i128, den: i128) -> Result<Self, String> {
        if den == 0 {
            return Err("rational denominator cannot be zero".into());
        }
        let (num, den) = if den < 0 {
            (
                num.checked_neg()
                    .ok_or_else(|| "rational overflow".to_string())?,
                den.checked_neg()
                    .ok_or_else(|| "rational overflow".to_string())?,
            )
        } else {
            (num, den)
        };
        let divisor = gcd_u128(num.unsigned_abs(), den as u128);
        let divisor = i128::try_from(divisor).map_err(|_| "rational overflow".to_string())?;
        Ok(Self {
            num: num / divisor,
            den: den / divisor,
        })
    }

    pub fn from_i128(num: i128) -> Self {
        Self { num, den: 1 }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("empty rational".into());
        }
        if let Some((left, right)) = trimmed.split_once('/') {
            let num = left
                .trim()
                .parse::<i128>()
                .map_err(|_| format!("invalid rational numerator in '{text}'"))?;
            let den = right
                .trim()
                .parse::<i128>()
                .map_err(|_| format!("invalid rational denominator in '{text}'"))?;
            return Self::new(num, den);
        }
        if let Some((left, right)) = trimmed.split_once('.') {
            if right.contains('.') {
                return Err(format!("invalid decimal rational '{text}'"));
            }
            let (negative, integer_part) = if let Some(rest) = left.strip_prefix('-') {
                (true, rest)
            } else if let Some(rest) = left.strip_prefix('+') {
                (false, rest)
            } else {
                (false, left)
            };
            if integer_part.is_empty() && right.is_empty() {
                return Err(format!("invalid decimal rational '{text}'"));
            }
            if !integer_part.chars().all(|ch| ch.is_ascii_digit())
                || !right.chars().all(|ch| ch.is_ascii_digit())
            {
                return Err(format!("invalid decimal rational '{text}'"));
            }
            let integer_value = if integer_part.is_empty() {
                0i128
            } else {
                integer_part
                    .parse::<i128>()
                    .map_err(|_| format!("decimal rational out of range '{text}'"))?
            };
            let digits = right.len() as u32;
            let scale = 10i128
                .checked_pow(digits)
                .ok_or_else(|| format!("decimal rational out of range '{text}'"))?;
            let fractional = if right.is_empty() {
                0i128
            } else {
                right
                    .parse::<i128>()
                    .map_err(|_| format!("decimal rational out of range '{text}'"))?
            };
            let magnitude = integer_value
                .checked_mul(scale)
                .and_then(|value| value.checked_add(fractional))
                .ok_or_else(|| format!("decimal rational out of range '{text}'"))?;
            return Self::new(if negative { -magnitude } else { magnitude }, scale);
        }
        let num = trimmed
            .parse::<i128>()
            .map_err(|_| format!("invalid rational '{text}'"))?;
        Ok(Self::from_i128(num))
    }

    pub fn num(self) -> i128 {
        self.num
    }

    pub fn den(self) -> i128 {
        self.den
    }

    pub fn is_zero(self) -> bool {
        self.num == 0
    }

    pub fn is_positive(self) -> bool {
        self.num > 0
    }

    pub fn is_negative(self) -> bool {
        self.num < 0
    }

    pub fn checked_add(self, other: Self) -> Result<Self, String> {
        let left = self
            .num
            .checked_mul(other.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        let right = other
            .num
            .checked_mul(self.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        let den = self
            .den
            .checked_mul(other.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        let num = left
            .checked_add(right)
            .ok_or_else(|| "rational overflow".to_string())?;
        Self::new(num, den)
    }

    pub fn checked_sub(self, other: Self) -> Result<Self, String> {
        self.checked_add(Self {
            num: other
                .num
                .checked_neg()
                .ok_or_else(|| "rational overflow".to_string())?,
            den: other.den,
        })
    }

    pub fn checked_mul(self, other: Self) -> Result<Self, String> {
        let num = self
            .num
            .checked_mul(other.num)
            .ok_or_else(|| "rational overflow".to_string())?;
        let den = self
            .den
            .checked_mul(other.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        Self::new(num, den)
    }

    pub fn checked_div(self, other: Self) -> Result<Self, String> {
        if other.num == 0 {
            return Err("division by zero rational".into());
        }
        let num = self
            .num
            .checked_mul(other.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        let den = self
            .den
            .checked_mul(other.num)
            .ok_or_else(|| "rational overflow".to_string())?;
        Self::new(num, den)
    }

    pub fn checked_neg(self) -> Result<Self, String> {
        Ok(Self {
            num: self
                .num
                .checked_neg()
                .ok_or_else(|| "rational overflow".to_string())?,
            den: self.den,
        })
    }

    pub fn checked_cmp(self, other: Self) -> Result<Ordering, String> {
        let left = self
            .num
            .checked_mul(other.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        let right = other
            .num
            .checked_mul(self.den)
            .ok_or_else(|| "rational overflow".to_string())?;
        Ok(left.cmp(&right))
    }

    pub fn to_json(self) -> Json {
        Json::String(self.to_string())
    }
}

impl fmt::Display for Rational {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 {
            write!(formatter, "{}", self.num)
        } else {
            write!(formatter, "{}/{}", self.num, self.den)
        }
    }
}

fn add(a: Rational, b: Rational) -> Result<Rational, String> {
    a.checked_add(b)
}

fn sub(a: Rational, b: Rational) -> Result<Rational, String> {
    a.checked_sub(b)
}

fn mul(a: Rational, b: Rational) -> Result<Rational, String> {
    a.checked_mul(b)
}

fn div(a: Rational, b: Rational) -> Result<Rational, String> {
    a.checked_div(b)
}

fn neg(a: Rational) -> Result<Rational, String> {
    a.checked_neg()
}

fn dot(left: &[Rational], right: &[Rational]) -> Result<Rational, String> {
    if left.len() != right.len() {
        return Err("rational dot product length mismatch".into());
    }
    let mut total = Rational::ZERO;
    for (a, b) in left.iter().zip(right) {
        total = add(total, mul(*a, *b)?)?;
    }
    Ok(total)
}

/// Exact rational dual certificate for a 3-variable linear program
/// `max c·x` subject to `A x <= b`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RationalDualCertificate {
    pub constraint_matrix: Vec<Vec<Rational>>,
    pub rhs: Vec<Rational>,
    pub objective: Vec<Rational>,
    pub primal: Vec<Rational>,
    pub dual: Vec<Rational>,
    pub primal_objective: Rational,
    pub dual_objective: Rational,
    pub discretization_error_bound: Rational,
}

impl RationalDualCertificate {
    pub fn to_json(&self) -> Json {
        let matrix = self
            .constraint_matrix
            .iter()
            .map(|row| Json::Array(row.iter().map(|value| value.to_json()).collect()))
            .collect();
        Json::object(vec![
            ("constraint_matrix", Json::Array(matrix)),
            (
                "rhs",
                Json::Array(self.rhs.iter().map(|value| value.to_json()).collect()),
            ),
            (
                "objective",
                Json::Array(self.objective.iter().map(|value| value.to_json()).collect()),
            ),
            (
                "primal",
                Json::Array(self.primal.iter().map(|value| value.to_json()).collect()),
            ),
            (
                "dual",
                Json::Array(self.dual.iter().map(|value| value.to_json()).collect()),
            ),
            ("primal_objective", self.primal_objective.to_json()),
            ("dual_objective", self.dual_objective.to_json()),
            (
                "discretization_error_bound",
                self.discretization_error_bound.to_json(),
            ),
        ])
    }
}

/// Independent exact integer/rational verifier for a [`RationalDualCertificate`].
pub fn verify_dual_certificate(certificate: &RationalDualCertificate) -> Result<(), String> {
    let rows = certificate.constraint_matrix.len();
    if rows != certificate.rhs.len() || rows != certificate.dual.len() {
        return Err("certificate row dimensions are inconsistent".into());
    }
    if certificate.objective.len() != VARIABLES || certificate.primal.len() != VARIABLES {
        return Err("certificate variable dimensions must be 3".into());
    }
    if certificate.discretization_error_bound.is_negative() {
        return Err("discretization_error_bound must be nonnegative".into());
    }
    for row in &certificate.constraint_matrix {
        if row.len() != VARIABLES {
            return Err("certificate constraint row must have 3 entries".into());
        }
    }
    // Primal feasibility: A x <= b (the nonnegativity rows are part of A).
    for (row, bound) in certificate.constraint_matrix.iter().zip(&certificate.rhs) {
        let lhs = dot(row, &certificate.primal)?;
        if lhs.checked_cmp(*bound)? == Ordering::Greater {
            return Err(format!("primal infeasible: {lhs} > {bound}"));
        }
    }
    // Dual feasibility: y >= 0 and A^T y == c.
    for value in &certificate.dual {
        if value.is_negative() {
            return Err("dual variable is negative".into());
        }
    }
    for column in 0..VARIABLES {
        let mut total = Rational::ZERO;
        for (row_index, row) in certificate.constraint_matrix.iter().enumerate() {
            let product = mul(row[column], certificate.dual[row_index])?;
            total = add(total, product)?;
        }
        let expected = certificate.objective[column];
        if total.checked_cmp(expected)? != Ordering::Equal {
            return Err(format!(
                "dual equality failure in column {column}: {total} != {expected}"
            ));
        }
    }
    let primal_objective = dot(&certificate.objective, &certificate.primal)?;
    let dual_objective = dot(&certificate.rhs, &certificate.dual)?;
    if primal_objective.checked_cmp(certificate.primal_objective)? != Ordering::Equal {
        return Err("stored primal objective does not match c·x".into());
    }
    if dual_objective.checked_cmp(certificate.dual_objective)? != Ordering::Equal {
        return Err("stored dual objective does not match b·y".into());
    }
    if primal_objective.checked_cmp(dual_objective)? != Ordering::Equal {
        return Err(format!(
            "strong duality mismatch: primal {primal_objective} != dual {dual_objective}"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarmanSolution {
    pub theta: Rational,
    pub alpha1: Rational,
    pub alpha2: Rational,
    pub certificate: RationalDualCertificate,
    pub discretization_error_bound: Rational,
    pub finite_relaxation_optimum: Rational,
    pub search_best_objective: Rational,
    pub general_trivial_upper_bound: Rational,
    pub enumerated_vertices: usize,
    pub search_exhausted: bool,
    pub optimality_scope: String,
}

impl HarmanSolution {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("theta", self.theta.to_json()),
            ("alpha1", self.alpha1.to_json()),
            ("alpha2", self.alpha2.to_json()),
            ("rational_dual_certificate", self.certificate.to_json()),
            (
                "discretization_error_bound",
                self.discretization_error_bound.to_json(),
            ),
            (
                "sieve_weight_upper_bound",
                self.certificate.primal_objective.to_json(),
            ),
            (
                "sieve_weight_lower_bound",
                Json::String(Rational::ZERO.to_string()),
            ),
            (
                "finite_relaxation_optimum",
                self.finite_relaxation_optimum.to_json(),
            ),
            (
                "search_best_objective",
                self.search_best_objective.to_json(),
            ),
            (
                "general_trivial_upper_bound",
                self.general_trivial_upper_bound.to_json(),
            ),
            (
                "enumerated_vertices",
                Json::Int(self.enumerated_vertices as i64),
            ),
            ("search_exhausted", Json::Bool(self.search_exhausted)),
            (
                "optimality_scope",
                Json::String(self.optimality_scope.clone()),
            ),
        ])
    }
}

fn validate_inputs(theta: Rational, alpha1: Rational, alpha2: Rational) -> Result<(), String> {
    if !theta.is_positive() || theta.checked_cmp(Rational::ONE)? == Ordering::Greater {
        return Err("theta must be in (0, 1]".into());
    }
    if !alpha1.is_positive() || alpha1.checked_cmp(alpha2)? != Ordering::Less {
        return Err("alpha1 and alpha2 must satisfy 0 < alpha1 < alpha2".into());
    }
    if alpha2.checked_cmp(Rational::ONE)? != Ordering::Less {
        return Err("alpha2 must be less than 1".into());
    }
    Ok(())
}

fn det3(matrix: &[[Rational; 3]; 3]) -> Result<Rational, String> {
    let first = mul(
        matrix[0][0],
        sub(
            mul(matrix[1][1], matrix[2][2])?,
            mul(matrix[1][2], matrix[2][1])?,
        )?,
    )?;
    let second = mul(
        matrix[0][1],
        sub(
            mul(matrix[1][0], matrix[2][2])?,
            mul(matrix[1][2], matrix[2][0])?,
        )?,
    )?;
    let third = mul(
        matrix[0][2],
        sub(
            mul(matrix[1][0], matrix[2][1])?,
            mul(matrix[1][1], matrix[2][0])?,
        )?,
    )?;
    add(sub(first, second)?, third)
}

fn solve_3x3(
    matrix: &[[Rational; 3]; 3],
    rhs: &[Rational; 3],
) -> Result<Option<[Rational; 3]>, String> {
    let determinant = det3(matrix)?;
    if determinant.is_zero() {
        return Ok(None);
    }
    let mut solution = [Rational::ZERO; 3];
    for column in 0..3 {
        let mut replaced = *matrix;
        for row in 0..3 {
            replaced[row][column] = rhs[row];
        }
        let numerator = det3(&replaced)?;
        solution[column] = div(numerator, determinant)?;
    }
    Ok(Some(solution))
}

const COMBINATIONS_7_3: [[usize; 3]; 35] = [
    [0, 1, 2],
    [0, 1, 3],
    [0, 1, 4],
    [0, 1, 5],
    [0, 1, 6],
    [0, 2, 3],
    [0, 2, 4],
    [0, 2, 5],
    [0, 2, 6],
    [0, 3, 4],
    [0, 3, 5],
    [0, 3, 6],
    [0, 4, 5],
    [0, 4, 6],
    [0, 5, 6],
    [1, 2, 3],
    [1, 2, 4],
    [1, 2, 5],
    [1, 2, 6],
    [1, 3, 4],
    [1, 3, 5],
    [1, 3, 6],
    [1, 4, 5],
    [1, 4, 6],
    [1, 5, 6],
    [2, 3, 4],
    [2, 3, 5],
    [2, 3, 6],
    [2, 4, 5],
    [2, 4, 6],
    [2, 5, 6],
    [3, 4, 5],
    [3, 4, 6],
    [3, 5, 6],
    [4, 5, 6],
];

fn build_rows(
    theta: Rational,
    alpha1: Rational,
    alpha2: Rational,
) -> Result<(Vec<[Rational; 3]>, Vec<Rational>), String> {
    let zero = Rational::ZERO;
    let one = Rational::ONE;
    let long_capacity = sub(one, alpha2)?;
    let rows = vec![
        [one, one, one],
        [one, zero, zero],
        [zero, alpha1, alpha2],
        [zero, zero, one],
        [neg(one)?, zero, zero],
        [zero, neg(one)?, zero],
        [zero, zero, neg(one)?],
    ];
    let rhs = vec![one, theta, theta, long_capacity, zero, zero, zero];
    Ok((rows, rhs))
}

/// Solve the bounded Harman/Buchstab sieve-region LP exactly and emit a
/// rational dual certificate.
pub fn solve_harman_lp(
    theta: Rational,
    alpha1: Rational,
    alpha2: Rational,
) -> Result<HarmanSolution, String> {
    validate_inputs(theta, alpha1, alpha2)?;
    let (rows, rhs) = build_rows(theta, alpha1, alpha2)?;
    let objective = vec![
        Rational::ONE,
        sub(Rational::ONE, alpha1)?,
        sub(Rational::ONE, alpha2)?,
    ];

    let mut best: Option<([Rational; 3], Rational, [usize; 3])> = None;
    let mut enumerated_vertices = 0usize;
    for combination in COMBINATIONS_7_3 {
        enumerated_vertices += 1;
        let matrix = [
            rows[combination[0]],
            rows[combination[1]],
            rows[combination[2]],
        ];
        let rhs3 = [
            rhs[combination[0]],
            rhs[combination[1]],
            rhs[combination[2]],
        ];
        let Some(candidate) = solve_3x3(&matrix, &rhs3)? else {
            continue;
        };
        let mut feasible = true;
        for (row, bound) in rows.iter().zip(&rhs) {
            if dot(row, &candidate)?.checked_cmp(*bound)? == Ordering::Greater {
                feasible = false;
                break;
            }
        }
        if !feasible {
            continue;
        }
        let value = dot(&objective, &candidate)?;
        let is_better = match &best {
            None => true,
            Some((_, current, _)) => value.checked_cmp(*current)? == Ordering::Greater,
        };
        if is_better {
            best = Some((candidate, value, combination));
        }
    }
    let Some((primal, primal_objective, _)) = best else {
        return Err("no feasible vertex found for Harman LP".into());
    };

    // Find three linearly independent active constraints whose dual solution is
    // nonnegative.
    let mut active: Vec<usize> = Vec::new();
    for (index, (row, bound)) in rows.iter().zip(&rhs).enumerate() {
        let value = dot(row, &primal)?;
        if value.checked_cmp(*bound)? == Ordering::Equal {
            active.push(index);
        }
    }
    let mut dual_certificate: Option<Vec<Rational>> = None;
    for left in 0..active.len() {
        for middle in (left + 1)..active.len() {
            for right in (middle + 1)..active.len() {
                let indices = [active[left], active[middle], active[right]];
                // Solving A_active^T y = c: rows of A_active are row vectors,
                // so the system matrix's row i is the i-th column of A_active.
                let system_matrix = [
                    [
                        rows[indices[0]][0],
                        rows[indices[1]][0],
                        rows[indices[2]][0],
                    ],
                    [
                        rows[indices[0]][1],
                        rows[indices[1]][1],
                        rows[indices[2]][1],
                    ],
                    [
                        rows[indices[0]][2],
                        rows[indices[1]][2],
                        rows[indices[2]][2],
                    ],
                ];
                let rhs_for_system = [objective[0], objective[1], objective[2]];
                let Some(partial) = solve_3x3(&system_matrix, &rhs_for_system)? else {
                    continue;
                };
                if partial.iter().any(|value| value.is_negative()) {
                    continue;
                }
                let mut full = vec![Rational::ZERO; rows.len()];
                full[indices[0]] = partial[0];
                full[indices[1]] = partial[1];
                full[indices[2]] = partial[2];
                dual_certificate = Some(full);
                break;
            }
            if dual_certificate.is_some() {
                break;
            }
        }
        if dual_certificate.is_some() {
            break;
        }
    }
    let Some(dual) = dual_certificate else {
        return Err("failed to construct nonnegative dual certificate".into());
    };
    let dual_objective = dot(&rhs, &dual)?;
    if dual_objective.checked_cmp(primal_objective)? != Ordering::Equal {
        return Err("strong duality did not hold for constructed certificate".into());
    }
    let certificate = RationalDualCertificate {
        constraint_matrix: rows.into_iter().map(|row| row.to_vec()).collect(),
        rhs,
        objective,
        primal: primal.to_vec(),
        dual,
        primal_objective,
        dual_objective,
        discretization_error_bound: Rational::ZERO,
    };
    verify_dual_certificate(&certificate)?;
    Ok(HarmanSolution {
        theta,
        alpha1,
        alpha2,
        finite_relaxation_optimum: primal_objective,
        search_best_objective: primal_objective,
        general_trivial_upper_bound: Rational::ONE,
        certificate,
        discretization_error_bound: Rational::ZERO,
        enumerated_vertices,
        search_exhausted: true,
        optimality_scope:
            "exact vertex enumeration over the bounded 3-variable relaxation; not a general number-theory upper bound"
                .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str) -> Rational {
        Rational::parse(text).unwrap()
    }

    #[test]
    fn rational_arithmetic_and_decimal_parsing_are_exact() {
        assert_eq!(r("0.35"), Rational::new(35, 100).unwrap());
        assert_eq!(r("1/3").to_string(), "1/3");
        let sum = add(r("1/3"), r("1/6")).unwrap();
        assert_eq!(sum, r("1/2"));
        let product = mul(r("-2/3"), r("3/4")).unwrap();
        assert_eq!(product, r("-1/2"));
        assert!(Rational::parse("1/0").is_err());
        assert!(Rational::parse("abc").is_err());
        assert_eq!(r("2/4").to_string(), "1/2");
        assert_eq!(Rational::new(i128::MIN, 1).unwrap().num(), i128::MIN);
        assert!(Rational::new(i128::MIN, -1).is_err());
        assert!(Rational::parse("--1.5").is_err());
        assert!(Rational::parse("+-1.5").is_err());
        assert!(Rational::parse("1.2.3").is_err());
    }

    #[test]
    fn harman_solution_carries_a_verified_rational_dual_certificate() {
        let solution = solve_harman_lp(r("1/2"), r("1/3"), r("1/2")).unwrap();
        verify_dual_certificate(&solution.certificate).unwrap();
        assert_eq!(
            solution.certificate.primal_objective,
            solution.certificate.dual_objective
        );
        assert_eq!(solution.discretization_error_bound, Rational::ZERO);
        // Hand-computable optimum: x = (1/2, 1/2, 0), dual y = (2/3, 1/3, 0, 0, 0, 0, 1/6).
        assert_eq!(
            solution.certificate.primal,
            vec![r("1/2"), r("1/2"), r("0")]
        );
        assert_eq!(
            solution.certificate.dual,
            vec![r("2/3"), r("1/3"), r("0"), r("0"), r("0"), r("0"), r("1/6")]
        );
        assert_eq!(solution.certificate.primal_objective, r("5/6"));
        assert_eq!(solution.finite_relaxation_optimum, r("5/6"));
        assert_eq!(solution.search_best_objective, r("5/6"));
        assert_eq!(solution.general_trivial_upper_bound, Rational::ONE);
        assert_eq!(solution.enumerated_vertices, 35);
        assert!(solution.search_exhausted);
        assert!(solution.optimality_scope.contains("not a general"));
        let again = solve_harman_lp(r("1/2"), r("1/3"), r("1/2")).unwrap();
        assert_eq!(solution.certificate, again.certificate);
        let json = solution.to_json();
        assert_eq!(
            json.get("rational_dual_certificate")
                .unwrap()
                .get("constraint_matrix")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            7
        );
        assert_eq!(
            json.get("sieve_weight_lower_bound").and_then(Json::as_str),
            Some("0")
        );
    }

    #[test]
    fn verifier_rejects_tampered_primal_dual_or_objective() {
        let solution = solve_harman_lp(r("1/2"), r("1/3"), r("1/2")).unwrap();
        let mut bad_primal = solution.certificate.clone();
        bad_primal.primal[0] = Rational::ONE;
        bad_primal.primal[1] = Rational::ONE;
        bad_primal.primal[2] = Rational::ONE;
        assert!(verify_dual_certificate(&bad_primal).is_err());

        let mut bad_dual = solution.certificate.clone();
        bad_dual.dual[0] = Rational::from_i128(1000);
        assert!(verify_dual_certificate(&bad_dual).is_err());

        let mut bad_objective = solution.certificate.clone();
        bad_objective.primal_objective = r("999");
        assert!(verify_dual_certificate(&bad_objective).is_err());

        let mut negative_error = solution.certificate.clone();
        negative_error.discretization_error_bound = r("-1/100");
        assert!(verify_dual_certificate(&negative_error).is_err());

        let mut bad_constraint = solution.certificate.clone();
        bad_constraint.constraint_matrix[0][0] = r("2/1");
        assert!(verify_dual_certificate(&bad_constraint).is_err());

        let mut bad_rhs = solution.certificate.clone();
        bad_rhs.rhs[0] = r("1/2");
        assert!(verify_dual_certificate(&bad_rhs).is_err());
    }

    #[test]
    fn input_validation_rejects_invalid_exponent_ranges() {
        assert!(solve_harman_lp(r("0"), r("1/3"), r("1/2")).is_err());
        assert!(solve_harman_lp(r("1/2"), r("1/2"), r("1/3")).is_err());
        assert!(solve_harman_lp(r("1/2"), r("1/3"), r("1")).is_err());
    }
}
