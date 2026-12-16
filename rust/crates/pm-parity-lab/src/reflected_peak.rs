//! Reflected-prime diagnostic and target-leaf budget gap reports (#725 Slice 2).
//!
//! The finite scan evaluates `∑_{p<N} log(p) λ(N+shift-p)` and shifted
//! correlations.  The report keeps the shift regime explicit and explains why
//! finite fixed-shift/seed evidence does not meet the uniform reflected-leaf
//! hypotheses of `short2_simultaneous_peaks` or `peak_mid_remote`.

use crate::json::Json;
use crate::sieve::{Deadline, Tables};
use crate::{LabError, LabResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftRegime {
    FixedH,
    AveragedH,
    SparseN,
    ReflectedAllEvenN,
}

impl ShiftRegime {
    pub fn as_str(self) -> &'static str {
        match self {
            ShiftRegime::FixedH => "fixed_h",
            ShiftRegime::AveragedH => "averaged_h",
            ShiftRegime::SparseN => "sparse_N",
            ShiftRegime::ReflectedAllEvenN => "reflected_all_even_N",
        }
    }

    pub fn parse(value: &str) -> LabResult<Self> {
        match value {
            "fixed_h" => Ok(ShiftRegime::FixedH),
            "averaged_h" => Ok(ShiftRegime::AveragedH),
            "sparse_N" => Ok(ShiftRegime::SparseN),
            "reflected_all_even_N" => Ok(ShiftRegime::ReflectedAllEvenN),
            other => Err(LabError::Invalid(format!("unknown shift regime '{other}'"))),
        }
    }

    pub fn missing_uniformity(self) -> &'static str {
        match self {
            ShiftRegime::FixedH => {
                "fixed-shift finite observation does not supply the uniform reflected-all-even-N estimate"
            }
            ShiftRegime::AveragedH => {
                "shift-averaged observation does not supply pointwise uniformity over sufficiently large even N"
            }
            ShiftRegime::SparseN => {
                "sparse-N sample does not establish all sufficiently large even N"
            }
            ShiftRegime::ReflectedAllEvenN => {
                "all-even-N regime still requires an analytic uniform reflected estimate and the missing implication to the frozen target leaf"
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct PeakScanRequest {
    pub target_node: String,
    pub n: u32,
    pub shift: i32,
    pub regime: ShiftRegime,
    pub budget_reference_n: Option<u64>,
    pub averaged_radius: u32,
}

impl PeakScanRequest {
    pub fn new(target_node: &str, n: u32, shift: i32, regime: ShiftRegime) -> Self {
        Self {
            target_node: target_node.to_string(),
            n,
            shift,
            regime,
            budget_reference_n: None,
            averaged_radius: 8,
        }
    }
}

/// Computes `(prime_mass, ∑_{p<N, p odd prime} log(p) λ(N+shift-p))`.
pub fn reflected_sum(
    tables: &Tables,
    n: u32,
    shift: i32,
    deadline: &Deadline,
) -> LabResult<(f64, f64)> {
    if n < 100 || n > tables.limit() {
        return Err(LabError::Invalid(format!(
            "reflected scan N={n} must be in 100..={}",
            tables.limit()
        )));
    }
    if !(-64..=64).contains(&shift) {
        return Err(LabError::Invalid(
            "reflected shift must be in -64..=64".into(),
        ));
    }
    deadline.check("reflected-sum probe")?;
    let mut prime_mass = 0.0f64;
    let mut signed_sum = 0.0f64;
    let lam_limit = tables.limit() as i64;
    let mut ticks: usize = 0;
    for p in (3..n).step_by(2) {
        ticks += 1;
        if ticks & 0x3fff == 0 {
            deadline.check("reflected-sum probe")?;
        }
        if !tables.is_prime(p) {
            continue;
        }
        let reflected = n as i64 + i64::from(shift) - i64::from(p);
        if reflected < 1 || reflected > lam_limit {
            continue;
        }
        let weight = (p as f64).ln();
        prime_mass += weight;
        signed_sum += weight * f64::from(tables.lambda_at(reflected as u32));
    }
    Ok((prime_mass, signed_sum))
}

/// Log-weighted correlation `Σ log(p) λ(N-p) λ(N+shift-p) / Σ log(p)` over
/// primes `p < N` for which both reflected arguments are inside the table.
pub fn shift_correlation(
    tables: &Tables,
    n: u32,
    shift: i32,
    deadline: &Deadline,
) -> LabResult<f64> {
    if n < 100 || n > tables.limit() {
        return Err(LabError::Invalid(format!(
            "shift correlation N={n} must be in 100..={}",
            tables.limit()
        )));
    }
    if !(-64..=64).contains(&shift) {
        return Err(LabError::Invalid(
            "reflected shift must be in -64..=64".into(),
        ));
    }
    deadline.check("shift-correlation probe")?;
    let mut numerator = 0.0f64;
    let mut denominator = 0.0f64;
    let lam_limit = tables.limit() as i64;
    let mut ticks: usize = 0;
    for p in (3..n).step_by(2) {
        ticks += 1;
        if ticks & 0x3fff == 0 {
            deadline.check("shift-correlation probe")?;
        }
        if !tables.is_prime(p) {
            continue;
        }
        let base = n as i64 - i64::from(p);
        let shifted = n as i64 + i64::from(shift) - i64::from(p);
        if base < 1 || base > lam_limit || shifted < 1 || shifted > lam_limit {
            continue;
        }
        let weight = (p as f64).ln();
        denominator += weight;
        numerator += weight
            * f64::from(tables.lambda_at(base as u32))
            * f64::from(tables.lambda_at(shifted as u32));
    }
    if denominator == 0.0 {
        Ok(0.0)
    } else {
        Ok(numerator / denominator)
    }
}

/// Average of reflected means over shifts `0..=radius`.
///
/// Note that `N + shift - p` flips parity when `shift` changes by one, so
/// this is an averaging diagnostic over the listed shifts, not a pointwise
/// all-even-N uniformity statement.
pub fn average_reflected_mean(
    tables: &Tables,
    n: u32,
    radius: u32,
    deadline: &Deadline,
) -> LabResult<Option<f64>> {
    if radius > 64 {
        return Err(LabError::Invalid(
            "averaged shift radius must be <= 64".into(),
        ));
    }
    let mut total = 0.0f64;
    let mut count = 0u32;
    for shift in 0..=radius {
        let (mass, signed_sum) = reflected_sum(tables, n, shift as i32, deadline)?;
        if mass > 0.0 {
            total += signed_sum / mass;
            count += 1;
        }
    }
    Ok(if count == 0 {
        None
    } else {
        Some(total / f64::from(count))
    })
}

fn floor_log2(n: u64) -> u32 {
    if n == 0 {
        0
    } else {
        63 - n.leading_zeros()
    }
}

/// `L = floor(log2 N / 20)` and `|D| = C(L, 2)` from the frozen
/// `short2_simultaneous_peaks` / `peak_mid_remote` statements.
pub fn jensen_parameters(n: u64) -> (u32, u64) {
    let level = floor_log2(n) / 20;
    let cardinal = if level >= 2 {
        u64::from(level) * u64::from(level - 1) / 2
    } else {
        0
    };
    (level, cardinal)
}

/// Leading target budget at scale `N` for the two frozen reflected leaves.
pub fn target_budget_for(target_node: &str, n: u64) -> LabResult<f64> {
    let (_, d_card) = jensen_parameters(n);
    let d_squared = (d_card as f64) * (d_card as f64);
    let coefficient = match target_node {
        "short2_simultaneous_peaks" => 1.9,
        "peak_mid_remote" => 0.9,
        other => {
            return Err(LabError::Invalid(format!(
                "unknown reflected target node '{other}'"
            )))
        }
    };
    Ok(coefficient * n as f64 * d_squared)
}

pub const FIRST_NONTRIVIAL_TARGET_N: u64 = 1 << 40;

fn target_budget_basis(target_node: &str) -> &'static str {
    match target_node {
        "short2_simultaneous_peaks" => {
            "frozen simultaneous-peak leaf leading constant: 1.9 * N * |D|^2, L=floor(log2 N / 20), |D|=C(L,2)"
        }
        "peak_mid_remote" => {
            "frozen peak_mid_remote leading constant at j=0: 9/10 * N * |D|^2, L=floor(log2 N / 20), |D|=C(L,2)"
        }
        _ => "unknown target",
    }
}

/// Runs the finite reflected diagnostic and emits a JSON budget-gap report.
pub fn analyze_reflected_peak(
    tables: &Tables,
    request: &PeakScanRequest,
    deadline: &Deadline,
) -> LabResult<Json> {
    if !(-64..=64).contains(&request.shift) {
        return Err(LabError::Invalid(
            "reflected shift must be in -64..=64".into(),
        ));
    }
    if request.averaged_radius > 64 {
        return Err(LabError::Invalid(
            "averaged shift radius must be <= 64".into(),
        ));
    }
    // Validate target/budget before scanning.
    let budget_n = request.budget_reference_n.unwrap_or(u64::from(request.n));
    if budget_n > i64::MAX as u64 {
        return Err(LabError::Invalid(
            "budget_reference_n exceeds the i64 JSON integer range".into(),
        ));
    }
    let target_budget = target_budget_for(&request.target_node, budget_n)?;
    let (prime_mass, signed_sum) = reflected_sum(tables, request.n, request.shift, deadline)?;
    let reflected_mean = if prime_mass > 0.0 {
        Some(signed_sum / prime_mass)
    } else {
        None
    };
    let shifted_correlation = shift_correlation(tables, request.n, request.shift, deadline)?;
    let averaged_shift_mean = if request.regime == ShiftRegime::AveragedH {
        average_reflected_mean(tables, request.n, request.averaged_radius, deadline)?
    } else {
        None
    };
    let observed_saving = match reflected_mean {
        Some(mean) => target_budget * (1.0 - mean.abs().min(1.0)),
        None => 0.0,
    };
    let saving_gap = target_budget - observed_saving;
    let (level, d_card) = jensen_parameters(budget_n);
    let optimal_mean = |value: Option<f64>| match value {
        Some(number) => Json::Float(number),
        None => Json::Null,
    };
    Ok(Json::object(vec![
        ("schema_version", Json::Int(1)),
        ("target_node", Json::String(request.target_node.clone())),
        ("n", Json::Int(i64::from(request.n))),
        ("shift", Json::Int(i64::from(request.shift))),
        ("regime", Json::String(request.regime.as_str().to_string())),
        ("prime_mass", Json::Float(prime_mass)),
        ("reflected_sum", Json::Float(signed_sum)),
        ("reflected_mean", optimal_mean(reflected_mean)),
        ("shifted_correlation", Json::Float(shifted_correlation)),
        ("averaged_shift_mean", optimal_mean(averaged_shift_mean)),
        ("budget_reference_n", Json::Int(budget_n as i64)),
        ("budget_level_L", Json::Int(i64::from(level))),
        ("budget_d_card", Json::Int(d_card as i64)),
        ("target_budget", Json::Float(target_budget)),
        (
            "target_budget_basis",
            Json::String(target_budget_basis(&request.target_node).to_string()),
        ),
        ("observed_saving", Json::Float(observed_saving)),
        ("saving_gap", Json::Float(saving_gap)),
        (
            "saving_gap_note",
            Json::String(
                "observed_saving is a finite normalization diagnostic; a small saving_gap does not close the analytic uniformity gap"
                    .to_string(),
            ),
        ),
        (
            "missing_uniformity",
            Json::String(request.regime.missing_uniformity().to_string()),
        ),
        (
            "first_nontrivial_target_n",
            Json::Int(FIRST_NONTRIVIAL_TARGET_N as i64),
        ),
        (
            "finite_scale_note",
            Json::String(
                "for N < 2^40, floor(log2 N / 20) < 2 so |D| = 0 and the frozen budget vanishes; \
                 pass budget_reference_n >= 2^40 to inspect the leading budget while keeping the \
                 finite scan at its validated sieve bound"
                    .to_string(),
            ),
        ),
        ("proof_status", Json::String("numerical".to_string())),
        (
            "control_precondition_match",
            Json::object(vec![
                ("shared_odd_support", Json::Bool(true)),
                ("prime_support_nonzero", Json::Bool(prime_mass > 0.0)),
                ("matched_mass_normalization", Json::Bool(prime_mass > 0.0)),
            ]),
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regimes_round_trip_and_explain_the_missing_uniformity() {
        for regime in [
            ShiftRegime::FixedH,
            ShiftRegime::AveragedH,
            ShiftRegime::SparseN,
            ShiftRegime::ReflectedAllEvenN,
        ] {
            assert_eq!(ShiftRegime::parse(regime.as_str()).unwrap(), regime);
            assert!(!regime.missing_uniformity().is_empty());
        }
        assert!(ShiftRegime::parse("unknown").is_err());
    }

    #[test]
    fn reflected_sum_and_shift_correlation_are_deterministic() {
        let tables = Tables::build(50_000, &Deadline::none()).unwrap();
        let first = reflected_sum(&tables, 10_000, 0, &Deadline::none()).unwrap();
        let second = reflected_sum(&tables, 10_000, 0, &Deadline::none()).unwrap();
        assert_eq!(first, second);
        assert!(first.0 > 0.0);
        assert!(first.1.abs() <= first.0 + 1e-9);
        let corr_zero = shift_correlation(&tables, 10_000, 0, &Deadline::none()).unwrap();
        assert!((corr_zero - 1.0).abs() < 1e-12);
        let corr_shifted = shift_correlation(&tables, 10_000, 2, &Deadline::none()).unwrap();
        assert!(corr_shifted.abs() <= 1.0 + 1e-12);
        let averaged = average_reflected_mean(&tables, 10_000, 4, &Deadline::none()).unwrap();
        assert!(averaged.is_some());
    }

    #[test]
    fn jensen_budget_and_gap_identities_hold() {
        assert_eq!(jensen_parameters(100), (0, 0));
        assert_eq!(jensen_parameters(1 << 40), (2, 1));
        assert_eq!(jensen_parameters(1 << 60), (3, 3));
        let budget = target_budget_for("short2_simultaneous_peaks", 1 << 40).unwrap();
        assert!((budget - 1.9 * (1u64 << 40) as f64).abs() < 1.0);
        assert!(target_budget_for("unknown", 1 << 40).is_err());

        let tables = Tables::build(20_000, &Deadline::none()).unwrap();
        let mut request =
            PeakScanRequest::new("short2_simultaneous_peaks", 10_000, 0, ShiftRegime::FixedH);
        request.budget_reference_n = Some(1 << 40);
        let report = analyze_reflected_peak(&tables, &request, &Deadline::none()).unwrap();
        let budget = report.get("target_budget").unwrap().as_f64().unwrap();
        let observed = report.get("observed_saving").unwrap().as_f64().unwrap();
        let gap = report.get("saving_gap").unwrap().as_f64().unwrap();
        assert!((budget - observed - gap).abs() <= 1e-6 * budget.max(1.0));
        assert_eq!(report.get("budget_level_L").and_then(Json::as_i64), Some(2));
        assert_eq!(report.get("regime").and_then(Json::as_str), Some("fixed_h"));
        assert!(report
            .get("missing_uniformity")
            .and_then(Json::as_str)
            .unwrap()
            .contains("fixed-shift"));

        // Finite N below the first nontrivial L has an honestly zero budget.
        let small_tables = Tables::build(20_000, &Deadline::none()).unwrap();
        let small_request =
            PeakScanRequest::new("short2_simultaneous_peaks", 10_000, 0, ShiftRegime::FixedH);
        let small_report =
            analyze_reflected_peak(&small_tables, &small_request, &Deadline::none()).unwrap();
        assert_eq!(
            small_report.get("target_budget").and_then(Json::as_f64),
            Some(0.0)
        );
        assert_eq!(
            small_report.get("budget_d_card").and_then(Json::as_i64),
            Some(0)
        );
    }

    #[test]
    fn peak_mid_remote_requests_report_averaged_shift_mean() {
        let tables = Tables::build(20_000, &Deadline::none()).unwrap();
        let mut request =
            PeakScanRequest::new("peak_mid_remote", 10_000, 0, ShiftRegime::AveragedH);
        request.averaged_radius = 4;
        let report = analyze_reflected_peak(&tables, &request, &Deadline::none()).unwrap();
        assert!(report
            .get("averaged_shift_mean")
            .unwrap()
            .as_f64()
            .is_some());
        assert!(analyze_reflected_peak(
            &tables,
            &PeakScanRequest::new("unknown", 10_000, 0, ShiftRegime::FixedH),
            &Deadline::none()
        )
        .is_err());
    }

    #[test]
    fn shift_and_budget_boundaries_reject_without_wrapping_or_panicking() {
        let tables = Tables::build(20_000, &Deadline::none()).unwrap();
        let mut request =
            PeakScanRequest::new("short2_simultaneous_peaks", 10_000, 0, ShiftRegime::FixedH);
        request.shift = i32::MIN;
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_err());
        request.shift = -65;
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_err());
        request.shift = 65;
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_err());
        request.shift = -64;
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_ok());
        request.shift = 64;
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_ok());

        request.shift = 0;
        request.budget_reference_n = Some(u64::MAX);
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_err());
        request.budget_reference_n = Some(i64::MAX as u64 + 1);
        assert!(analyze_reflected_peak(&tables, &request, &Deadline::none()).is_err());
        request.budget_reference_n = Some(i64::MAX as u64);
        let report = analyze_reflected_peak(&tables, &request, &Deadline::none()).unwrap();
        assert_eq!(
            report.get("budget_reference_n").and_then(Json::as_i64),
            Some(i64::MAX)
        );
    }
}
