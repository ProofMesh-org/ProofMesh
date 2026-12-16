//! Fixed-block segmented sieve producing Lambert/Liouville data for parity probes.
//!
//! The public bound is deliberately hard-capped at `10^8`.  Every caller must
//! validate its requested sieve limit before calling into this module, and the
//! inner marking loops poll the [`Deadline`] periodically so a too-small
//! timeout cannot be defeated by a hot loop.

use crate::sha256::{sha256_hex, Sha256};
use crate::{LabError, LabResult};
use std::cmp::Ordering;
use std::time::{Duration, Instant};

pub const MAX_SUPPORTED_N: u32 = 100_000_000;
pub const DEFAULT_BLOCK_SIZE: usize = 1 << 18;
pub const MAX_BLOCK_SIZE: usize = 1 << 24;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
pub const SUPPORTED_CHARACTER_MODULI: [u32; 4] = [3, 4, 5, 8];

/// Cooperative wall-clock deadline checked inside every hot loop.
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    end: Option<Instant>,
}

impl Deadline {
    pub fn none() -> Self {
        Self { end: None }
    }

    pub fn from_duration(duration: Duration) -> Self {
        Self {
            end: Some(Instant::now() + duration),
        }
    }

    pub fn from_secs(secs: u64) -> Self {
        Self::from_duration(Duration::from_secs(secs))
    }

    pub fn expired(&self) -> bool {
        self.end.is_some_and(|end| Instant::now() >= end)
    }

    pub fn check(&self, context: &str) -> LabResult<()> {
        if self.expired() {
            Err(LabError::Timeout(format!(
                "research time limit exceeded during {context}"
            )))
        } else {
            Ok(())
        }
    }
}

/// Exact arithmetic tables through `limit`.
///
/// * `lambda[n] = (-1)^Ω(n)` with `lambda[0] = 0`, `lambda[1] = 1`;
/// * `spf_cap[n]` is `0` for primes and for `n < 2`, otherwise the smallest
///   prime factor.  Since every composite `n <= 10^8` has smallest prime
///   factor `<= 10^4`, the value always fits in `u16`.
#[derive(Clone, Debug)]
pub struct Tables {
    limit: u32,
    lambda: Vec<i8>,
    spf_cap: Vec<u16>,
}

impl Tables {
    /// Build tables with the default fixed block size after validating bounds.
    pub fn build(limit: u32, deadline: &Deadline) -> LabResult<Self> {
        Self::build_with_block(limit, DEFAULT_BLOCK_SIZE, deadline)
    }

    /// Build tables with an explicit block size (used by cross-block tests).
    pub fn build_with_block(limit: u32, block_size: usize, deadline: &Deadline) -> LabResult<Self> {
        if limit > MAX_SUPPORTED_N {
            return Err(LabError::Invalid(format!(
                "sieve limit {limit} exceeds MAX_SUPPORTED_N={MAX_SUPPORTED_N}"
            )));
        }
        if block_size == 0 || block_size > MAX_BLOCK_SIZE {
            return Err(LabError::Invalid(format!(
                "block_size must be in 1..={MAX_BLOCK_SIZE}"
            )));
        }
        deadline.check("sieve setup")?;

        let length = limit as usize + 1;
        let mut lambda = vec![0i8; length];
        let mut spf_cap = vec![0u16; length];
        if limit >= 1 {
            lambda[1] = 1;
        }
        if limit < 2 {
            return Ok(Self {
                limit,
                lambda,
                spf_cap,
            });
        }

        let root = isqrt(limit);
        let mut composite = vec![false; root as usize + 1];
        let mut primes: Vec<u32> = Vec::new();
        for candidate in 2..=root {
            deadline.check("base sieve")?;
            if composite[candidate as usize] {
                continue;
            }
            primes.push(candidate);
            let square = candidate as u64 * candidate as u64;
            if square <= root as u64 {
                let mut multiple = square as usize;
                while multiple <= root as usize {
                    composite[multiple] = true;
                    multiple += candidate as usize;
                }
            }
        }

        let mut block_lo: u32 = 2;
        while block_lo <= limit {
            deadline.check("segmented sieve block")?;
            let block_hi = ((block_lo as u64) + (block_size as u64) - 1).min(limit as u64) as u32;
            let len = (block_hi - block_lo) as usize + 1;
            let mut rem: Vec<u32> = (block_lo..=block_hi).collect();
            let mut block_lambda = vec![1i8; len];
            let mut block_spf = vec![0u16; len];

            for &prime in &primes {
                let prime64 = prime as u64;
                if prime64 * prime64 > block_hi as u64 {
                    break;
                }
                let mut first = (block_lo as u64).div_ceil(prime64) * prime64;
                if first < prime64 * prime64 {
                    first = prime64 * prime64;
                }
                if first > block_hi as u64 {
                    continue;
                }
                let mut ticks: usize = 0;
                let mut multiple = first;
                while multiple <= block_hi as u64 {
                    let index = (multiple - block_lo as u64) as usize;
                    if block_spf[index] == 0 {
                        block_spf[index] = prime as u16;
                    }
                    while rem[index].is_multiple_of(prime) {
                        rem[index] /= prime;
                        block_lambda[index] = -block_lambda[index];
                    }
                    ticks += 1;
                    if ticks & 0x0fff == 0 {
                        deadline.check("segmented sieve marking")?;
                    }
                    multiple += prime64;
                }
            }

            for offset in 0..len {
                let mut value = block_lambda[offset];
                if rem[offset] > 1 {
                    value = -value;
                }
                let base = block_lo as usize + offset;
                lambda[base] = value;
                spf_cap[base] = block_spf[offset];
            }
            block_lo = block_hi + 1;
        }

        Ok(Self {
            limit,
            lambda,
            spf_cap,
        })
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn lambda_slice(&self) -> &[i8] {
        &self.lambda
    }

    pub fn spf_cap_slice(&self) -> &[u16] {
        &self.spf_cap
    }

    pub fn lambda_at(&self, n: u32) -> i8 {
        if n <= self.limit {
            self.lambda[n as usize]
        } else {
            0
        }
    }

    pub fn is_prime(&self, n: u32) -> bool {
        n >= 2 && n <= self.limit && self.spf_cap[n as usize] == 0
    }

    pub fn smallest_prime_factor(&self, n: u32) -> u32 {
        if n < 2 || n > self.limit {
            return n;
        }
        let capped = self.spf_cap[n as usize];
        if capped == 0 {
            n
        } else {
            capped as u32
        }
    }

    pub fn prime_count(&self) -> usize {
        (2..=self.limit).filter(|&n| self.is_prime(n)).count()
    }

    /// Deterministic fingerprint over both tables (no extra allocation).
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"pm-parity-lab/tables/v1\0");
        hasher.update(&self.limit.to_le_bytes());
        for &value in &self.lambda {
            hasher.update(&[value as u8]);
        }
        for &value in &self.spf_cap {
            hasher.update(&value.to_le_bytes());
        }
        sha256_hex(&hasher.finalize())
    }

    pub fn table_bytes(&self) -> usize {
        self.lambda.len() + self.spf_cap.len() * std::mem::size_of::<u16>()
    }
}

pub fn isqrt(n: u32) -> u32 {
    let mut root = (n as f64).sqrt() as u32;
    while (root as u64 + 1) * (root as u64 + 1) <= n as u64 {
        root += 1;
    }
    while root as u64 * root as u64 > n as u64 {
        root -= 1;
    }
    root
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut root = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (root + n / root) / 2;
        if next >= root {
            return root;
        }
        root = next;
    }
}

/// Exact big-unsigned integer used only when a power comparison overflows
/// `u128`.  Limbs are little-endian base `2^32`.
#[derive(Clone, Debug)]
struct BigUnsigned {
    limbs: Vec<u32>,
}

impl BigUnsigned {
    fn from_u64(value: u64) -> Self {
        let mut limbs = Vec::with_capacity(2);
        limbs.push(value as u32);
        let high = (value >> 32) as u32;
        if high != 0 {
            limbs.push(high);
        }
        Self { limbs }
    }

    fn normalize(mut self) -> Self {
        while self.limbs.len() > 1 && self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        self
    }

    fn mul(&self, other: &Self) -> Self {
        let mut product = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &left) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &right) in other.limbs.iter().enumerate() {
                let current = product[i + j] + u64::from(left) * u64::from(right) + carry;
                product[i + j] = current & 0xffff_ffff;
                carry = current >> 32;
            }
            product[i + other.limbs.len()] += carry;
        }
        Self {
            limbs: product.into_iter().map(|value| value as u32).collect(),
        }
        .normalize()
    }

    fn compare(&self, other: &Self) -> Ordering {
        let left = &self.limbs;
        let right = &other.limbs;
        if left.len() != right.len() {
            return left.len().cmp(&right.len());
        }
        for (a, b) in left.iter().rev().zip(right.iter().rev()) {
            if a != b {
                return a.cmp(b);
            }
        }
        Ordering::Equal
    }

    fn pow_u64(base: u64, exponent: u32) -> Self {
        let mut result = Self::from_u64(1);
        let mut factor = Self::from_u64(base);
        let mut remaining = exponent;
        while remaining > 0 {
            if remaining & 1 == 1 {
                result = result.mul(&factor);
            }
            remaining >>= 1;
            if remaining > 0 {
                factor = factor.mul(&factor);
            }
        }
        result
    }
}

fn checked_pow_u128(base: u64, exponent: u32) -> Option<u128> {
    let mut result: u128 = 1;
    let mut factor = u128::from(base);
    let mut remaining = exponent;
    while remaining > 0 {
        if remaining & 1 == 1 {
            result = result.checked_mul(factor)?;
        }
        remaining >>= 1;
        if remaining > 0 {
            factor = factor.checked_mul(factor)?;
        }
    }
    Some(result)
}

/// Exact comparison of `left_base^left_exp` with `right_base^right_exp`.
/// The common path compares native `u128` powers; the limb-vector fallback is
/// only entered when at least one side exceeds `u128::MAX`.
fn compare_powers(left_base: u64, left_exp: u32, right_base: u64, right_exp: u32) -> Ordering {
    let left = checked_pow_u128(left_base, left_exp);
    let right = checked_pow_u128(right_base, right_exp);
    match (left, right) {
        (Some(a), Some(b)) => a.cmp(&b),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (None, None) => BigUnsigned::pow_u64(left_base, left_exp)
            .compare(&BigUnsigned::pow_u64(right_base, right_exp)),
    }
}

fn floor_pow_rational_bounded(n: u64, num: u32, den: u32, upper: u64) -> u64 {
    let mut low = 0u64;
    let mut high = upper.min(n);
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        // middle^(num/den) <= n  <=>  middle^den <= n^num
        if compare_powers(middle, den, n, num) == Ordering::Greater {
            high = middle - 1;
        } else {
            low = middle;
        }
    }
    low
}

/// Maps a real exponent in `(0, 1)` onto a small exact rational `p/q`
/// (`q <= 1000`, `gcd(p, q) = 1`) when one is within `1e-12` of the value.
/// The default probe exponents are `0.15 = 3/20` and `0.25 = 1/4`.
pub fn rational_exponent(exponent: f64) -> Option<(u32, u32)> {
    if !exponent.is_finite() || exponent <= 0.0 || exponent >= 1.0 {
        return None;
    }
    for den in 1u32..=1000 {
        let rounded = (exponent * f64::from(den)).round();
        if rounded >= 1.0
            && rounded < f64::from(den)
            && (rounded / f64::from(den) - exponent).abs() <= 1e-12
        {
            let num = rounded as u32;
            let divisor = gcd_u32(num, den);
            return Some((num / divisor, den / divisor));
        }
    }
    None
}

/// Pure-integer `floor(n^(num/den))` for `n: u64` and `0 <= num <= den`.
///
/// The search is a binary search over integers; the predicate
/// `x^den <= n^num` is evaluated with `u128` arithmetic first and falls back
/// to an exact limb-vector comparison when either power overflows `u128`.
/// This removes the platform-dependent `f64::powf` rounding drift that made
/// `10000^0.25` evaluate to `9.999...` on Windows GNU targets.
///
/// `den == 0` and `num > den` are outside the contract and return `0`.
pub fn floor_pow_rational(n: u64, num: u32, den: u32) -> u64 {
    if den == 0 {
        return 0;
    }
    let divisor = gcd_u32(num, den).max(1);
    let (num, den) = (num / divisor, den / divisor);
    if num == 0 {
        return 1;
    }
    if n <= 1 {
        return n;
    }
    if num == den {
        return n;
    }
    if num > den {
        return 0;
    }
    if (u64::from(num)).saturating_mul(2) <= u64::from(den) {
        floor_pow_rational_bounded(n, num, den, isqrt_u64(n))
    } else {
        floor_pow_rational_bounded(n, num, den, n)
    }
}

/// Pure-integer floor power for a real exponent in `(0, 1)`.
///
/// Small rational exponents are mapped exactly through [`rational_exponent`];
/// anything else is approximated deterministically on the `1/1000` grid.  No
/// `f64::powf` is used, so the result is identical on every target.
pub fn floor_pow_rational_approx(n: u64, exponent: f64) -> u64 {
    if !exponent.is_finite() {
        return 0;
    }
    if exponent <= 0.0 {
        return 1;
    }
    if exponent >= 1.0 || n <= 1 {
        return n;
    }
    let (num, den) = match rational_exponent(exponent) {
        Some(pair) => pair,
        None => {
            let scaled = (exponent * 1000.0).round() as u32;
            if scaled == 0 {
                return 1;
            }
            if scaled >= 1000 {
                return n;
            }
            let divisor = gcd_u32(scaled, 1000);
            (scaled / divisor, 1000 / divisor)
        }
    };
    if (u64::from(num)).saturating_mul(2) <= u64::from(den) {
        floor_pow_rational_bounded(n, num, den, isqrt_u64(n))
    } else {
        floor_pow_rational_bounded(n, num, den, n)
    }
}

/// Real-valued low-conductor Dirichlet characters mod 3, 4, 5 and 8.
/// Values are `0` when `modulus | n`, otherwise `±1`.
pub fn dirichlet_character(modulus: u32, n: u32) -> Option<i8> {
    match modulus {
        3 => Some(match n % 3 {
            0 => 0,
            1 => 1,
            _ => -1,
        }),
        4 => Some(match n % 4 {
            0 | 2 => 0,
            1 => 1,
            _ => -1,
        }),
        5 => Some(match n % 5 {
            0 => 0,
            1 | 4 => 1,
            _ => -1,
        }),
        8 => Some(match n % 8 {
            0 | 2 | 4 | 6 => 0,
            1 | 7 => 1,
            _ => -1,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_liouville_and_primes() {
        let tables = Tables::build(30, &Deadline::none()).unwrap();
        let get = |n: u32| tables.lambda_at(n);
        assert_eq!(
            [1u32, 2, 3, 4, 6, 8, 12, 30]
                .iter()
                .map(|&n| get(n))
                .collect::<Vec<_>>(),
            vec![1, -1, -1, 1, 1, -1, -1, -1]
        );
        let primes: Vec<u32> = (2..=30).filter(|&n| tables.is_prime(n)).collect();
        assert_eq!(primes, vec![2, 3, 5, 7, 11, 13, 17, 19, 23, 29]);
        assert_eq!(tables.smallest_prime_factor(12), 2);
        assert_eq!(tables.smallest_prime_factor(25), 5);
        assert_eq!(tables.smallest_prime_factor(29), 29);
        assert_eq!(tables.smallest_prime_factor(1), 1);
    }

    #[test]
    fn block_boundaries_do_not_change_tables() {
        let default = Tables::build(20_000, &Deadline::none()).unwrap();
        let tiny = Tables::build_with_block(20_000, 7, &Deadline::none()).unwrap();
        let medium = Tables::build_with_block(20_000, 1009, &Deadline::none()).unwrap();
        assert_eq!(default.lambda_slice(), tiny.lambda_slice());
        assert_eq!(default.spf_cap_slice(), tiny.spf_cap_slice());
        assert_eq!(default.lambda_slice(), medium.lambda_slice());
        assert_eq!(default.fingerprint(), tiny.fingerprint());
    }

    #[test]
    fn bounds_and_timeout_are_checked_before_large_allocations() {
        let err = Tables::build(MAX_SUPPORTED_N + 1, &Deadline::none()).unwrap_err();
        assert!(matches!(err, LabError::Invalid(_)));
        let err = Tables::build(100_000, &Deadline::from_secs(0)).unwrap_err();
        assert!(matches!(err, LabError::Timeout(_)));
        let err = Tables::build_with_block(100, 0, &Deadline::none()).unwrap_err();
        assert!(matches!(err, LabError::Invalid(_)));
    }

    #[test]
    fn low_conductor_characters_have_expected_values() {
        assert_eq!(dirichlet_character(3, 1), Some(1));
        assert_eq!(dirichlet_character(3, 2), Some(-1));
        assert_eq!(dirichlet_character(3, 3), Some(0));
        assert_eq!(dirichlet_character(4, 3), Some(-1));
        assert_eq!(dirichlet_character(4, 2), Some(0));
        assert_eq!(dirichlet_character(5, 4), Some(1));
        assert_eq!(dirichlet_character(5, 2), Some(-1));
        assert_eq!(dirichlet_character(8, 7), Some(1));
        assert_eq!(dirichlet_character(8, 5), Some(-1));
        assert_eq!(dirichlet_character(6, 1), None);
        assert_eq!(dirichlet_character(0, 1), None);
        assert_eq!(dirichlet_character(0, 7), None);
        assert_eq!(dirichlet_character(u32::MAX, 7), None);
    }

    fn brute_floor_pow(n: u64, num: u32, den: u32, upper: u64) -> u64 {
        let mut best = 0u64;
        for candidate in 0..=upper {
            let mut left: u128 = 1;
            let mut right: u128 = 1;
            for _ in 0..den {
                left = left
                    .checked_mul(u128::from(candidate))
                    .expect("test power fits u128");
            }
            for _ in 0..num {
                right = right
                    .checked_mul(u128::from(n))
                    .expect("test power fits u128");
            }
            if left <= right {
                best = candidate;
            }
        }
        best
    }

    #[test]
    fn floor_pow_rational_handles_zero_one_and_small_values() {
        assert_eq!(floor_pow_rational(0, 3, 20), 0);
        assert_eq!(floor_pow_rational(0, 1, 4), 0);
        assert_eq!(floor_pow_rational(0, 0, 1), 1);
        assert_eq!(floor_pow_rational(1, 3, 20), 1);
        assert_eq!(floor_pow_rational(1, 1, 4), 1);
        assert_eq!(floor_pow_rational(2, 1, 4), 1);
        assert_eq!(floor_pow_rational(15, 1, 4), 1);
        assert_eq!(floor_pow_rational(16, 1, 4), 2);
        assert_eq!(floor_pow_rational(80, 1, 4), 2);
        assert_eq!(floor_pow_rational(81, 1, 4), 3);
        assert_eq!(floor_pow_rational(8, 1, 3), 2);
        assert_eq!(floor_pow_rational(7, 1, 3), 1);
        assert_eq!(floor_pow_rational(1_000_000, 1, 4), 31);
        assert_eq!(floor_pow_rational(100_000_000, 1, 4), 100);
        assert_eq!(floor_pow_rational(100, 1, 4), 3);
        // Documented out-of-contract inputs return zero.
        assert_eq!(floor_pow_rational(100, 1, 0), 0);
        assert_eq!(floor_pow_rational(100, 3, 2), 0);
    }

    #[test]
    fn floor_pow_rational_matches_probe_fixture_thresholds() {
        // Values exercised by the checked-in v0.2 probe fixtures.
        assert_eq!(floor_pow_rational(10_000, 3, 20), 3);
        assert_eq!(floor_pow_rational(10_000, 1, 4), 10);
        assert_eq!(floor_pow_rational(10_002, 3, 20), 3);
        assert_eq!(floor_pow_rational(10_002, 1, 4), 10);
        assert_eq!(floor_pow_rational(100_000, 3, 20), 5);
        assert_eq!(floor_pow_rational(100_000, 1, 4), 17);
        assert_eq!(floor_pow_rational(100_002, 3, 20), 5);
        assert_eq!(floor_pow_rational(100_002, 1, 4), 17);
        assert_eq!(floor_pow_rational(500_000, 3, 20), 7);
        assert_eq!(floor_pow_rational(500_000, 1, 4), 26);
        assert_eq!(floor_pow_rational(500_002, 3, 20), 7);
        assert_eq!(floor_pow_rational(999_996, 3, 20), 7);
        assert_eq!(floor_pow_rational(999_996, 1, 4), 31);
        assert_eq!(floor_pow_rational(1_000_000, 3, 20), 7);
        assert_eq!(floor_pow_rational(1_000_000, 1, 4), 31);
        assert_eq!(floor_pow_rational(5_000_000, 3, 20), 10);
        assert_eq!(floor_pow_rational(5_000_000, 1, 4), 47);
        assert_eq!(floor_pow_rational(5_000_004, 3, 20), 10);
        assert_eq!(floor_pow_rational(5_000_004, 1, 4), 47);
        assert_eq!(floor_pow_rational(100_000_000, 3, 20), 15);
    }

    #[test]
    fn floor_pow_rational_matches_u128_brute_force_on_a_dense_range() {
        for n in 0..=2_000u64 {
            assert_eq!(
                floor_pow_rational(n, 3, 20),
                brute_floor_pow(n, 3, 20, 20),
                "n={n} num=3 den=20"
            );
            assert_eq!(
                floor_pow_rational(n, 1, 4),
                brute_floor_pow(n, 1, 4, 20),
                "n={n} num=1 den=4"
            );
        }
        // For larger n only the low candidate range is scanned; include every
        // boundary value up to 10^5 for the two default exponents.
        for n in (2_000..=100_000u64).step_by(97) {
            assert_eq!(
                floor_pow_rational(n, 3, 20),
                brute_floor_pow(n, 3, 20, 10),
                "n={n} num=3 den=20"
            );
            assert_eq!(
                floor_pow_rational(n, 1, 4),
                brute_floor_pow(n, 1, 4, 20),
                "n={n} num=1 den=4"
            );
        }
    }

    #[test]
    fn floor_pow_rational_boundary_invariants_hold_beyond_u128() {
        for (num, den) in [(3u32, 20u32), (1, 4), (7, 20), (9, 20), (1, 2)] {
            for n in [
                10_000u64,
                100_000,
                1_000_000,
                5_000_004,
                100_000_000,
                u64::MAX,
            ] {
                let root = floor_pow_rational(n, num, den);
                assert_ne!(compare_powers(root, den, n, num), Ordering::Greater);
                assert_eq!(compare_powers(root + 1, den, n, num), Ordering::Greater);
                if root > 0 {
                    assert_ne!(compare_powers(root - 1, den, n, num), Ordering::Greater);
                }
            }
        }
    }

    #[test]
    fn rational_exponent_and_approx_floor_power_are_platform_independent() {
        assert_eq!(rational_exponent(0.15), Some((3, 20)));
        assert_eq!(rational_exponent(0.25), Some((1, 4)));
        assert_eq!(rational_exponent(0.35), Some((7, 20)));
        assert_eq!(rational_exponent(0.5), Some((1, 2)));
        assert_eq!(rational_exponent(0.01), Some((1, 100)));
        assert_eq!(rational_exponent(0.0), None);
        assert_eq!(rational_exponent(1.0), None);
        assert_eq!(rational_exponent(f64::NAN), None);
        assert_eq!(rational_exponent(f64::INFINITY), None);
        assert_eq!(floor_pow_rational_approx(10_000, 0.15), 3);
        assert_eq!(floor_pow_rational_approx(10_000, 0.25), 10);
        assert_eq!(floor_pow_rational_approx(100_000, 0.15), 5);
        assert_eq!(floor_pow_rational_approx(100_000, 0.25), 17);
        assert_eq!(floor_pow_rational_approx(100_000_000, 0.15), 15);
        assert_eq!(floor_pow_rational_approx(5_000_000, 0.25), 47);
        assert_eq!(floor_pow_rational_approx(1_000_000, 0.35), 125);
        assert_eq!(floor_pow_rational_approx(u64::MAX, 0.5), 4_294_967_295);
        assert_eq!(floor_pow_rational_approx(100, -0.1), 1);
        assert_eq!(floor_pow_rational_approx(100, 1.5), 100);
    }
}
