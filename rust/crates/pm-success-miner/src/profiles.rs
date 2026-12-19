//! Target obstacle profiles for the success-case miner.
//!
//! Three built-in profiles capture the Round 6 parity-wall targets; custom
//! profiles can be supplied as the same JSON object on the command line.

use crate::index::CaseRecord;
use crate::techniques::{is_proof_role, is_technique};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const TARGET_PROFILES: [&str; 3] = [
    "strong_goldbach_reflected_parity",
    "blue_linnik_short_shift_minor_arc",
    "harman_bilinear_sieve_improvement",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TechniqueWeight {
    pub technique: String,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouteRequirement {
    /// Stable requirement id, e.g. `REQ-VAUGHAN-BILINEAR`.
    pub id: String,
    /// What the reusable component / missing bridge must provide.
    pub description: String,
    /// The bridge lemma that has to exist before the target obstacle is crossed.
    pub bridge_lemma: String,
    /// Every listed technique must be present on a case to satisfy this requirement.
    pub techniques: Vec<String>,
    /// Optional required proof role.
    #[serde(default)]
    pub proof_role: Option<String>,
    /// Relative importance of the requirement for weighted coverage.
    pub weight: f64,
    /// Which target step stays blocked while this requirement is missing.
    pub blocked_route: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TargetProfile {
    pub name: String,
    pub title: String,
    pub obstacle: String,
    /// e.g. `large_reflected_shift`, `short_shift_minor_arc`, `sieve_constants`.
    pub target_shift_regime: String,
    /// Profile default; `--exclude-grh` can still force a GRH-free view on the CLI.
    /// Built-in profiles default to false: GRH and RH are Lean-proved in the
    /// Goldbach main site (`Main`/`New.grh` and `ResearchSupport.GRH`), so GRH/RH
    /// cases are admissible evidence and their labels are dependency metadata.
    #[serde(default)]
    pub default_exclude_grh: bool,
    pub techniques: Vec<TechniqueWeight>,
    pub requirements: Vec<RouteRequirement>,
    #[serde(default)]
    pub supportive_keywords: Vec<String>,
}

impl RouteRequirement {
    pub fn matches(&self, case: &CaseRecord) -> bool {
        if let Some(role) = &self.proof_role {
            if case.proof_role != *role {
                return false;
            }
        }
        self.techniques
            .iter()
            .all(|t| case.techniques.iter().any(|ct| ct == t))
    }
}

impl TargetProfile {
    pub fn builtin_names() -> &'static [&'static str] {
        &TARGET_PROFILES
    }

    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "strong_goldbach_reflected_parity" => Some(strong_goldbach_reflected_parity()),
            "blue_linnik_short_shift_minor_arc" => Some(blue_linnik_short_shift_minor_arc()),
            "harman_bilinear_sieve_improvement" => Some(harman_bilinear_sieve_improvement()),
            _ => None,
        }
    }

    pub fn from_value(value: Value) -> Result<Self, String> {
        let profile: TargetProfile =
            serde_json::from_value(value).map_err(|e| format!("invalid target profile: {e}"))?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid target profile json: {e}"))?;
        Self::from_value(value)
    }

    /// `--target` argument: a built-in name, a JSON object literal, or a JSON file path.
    pub fn from_arg(arg: &str) -> Result<Self, String> {
        let trimmed = arg.trim();
        if let Some(profile) = Self::builtin(trimmed) {
            return Ok(profile);
        }
        if trimmed.starts_with('{') {
            return Self::from_json_str(trimmed);
        }
        let path = Path::new(trimmed);
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read target profile {}: {e}", path.display()))?;
        Self::from_json_str(&raw)
    }

    pub fn validate(&self) -> Result<(), String> {
        let valid_name = !self.name.is_empty()
            && self.name.len() <= 96
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid_name {
            return Err("target profile name must be 1..=96 of [A-Za-z0-9_-]".into());
        }
        if self.title.trim().is_empty() || self.obstacle.trim().is_empty() {
            return Err("target profile requires a non-empty title and obstacle".into());
        }
        if self.target_shift_regime.trim().is_empty() {
            return Err("target profile requires a target_shift_regime".into());
        }
        if self.techniques.is_empty() {
            return Err("target profile requires at least one weighted technique".into());
        }
        let mut seen = BTreeSet::new();
        for tw in &self.techniques {
            if !is_technique(&tw.technique) {
                return Err(format!(
                    "unknown technique {} (expected one of: {})",
                    tw.technique,
                    crate::techniques::TECHNIQUES.join(", ")
                ));
            }
            if !seen.insert(tw.technique.as_str()) {
                return Err(format!("duplicate technique weight {}", tw.technique));
            }
            if !tw.weight.is_finite() || tw.weight <= 0.0 {
                return Err(format!(
                    "technique weight for {} must be a positive finite number",
                    tw.technique
                ));
            }
        }
        if self.requirements.is_empty() {
            return Err("target profile requires at least one route requirement".into());
        }
        let mut req_ids = BTreeSet::new();
        for req in &self.requirements {
            if req.id.trim().is_empty() || req.id.len() > 96 {
                return Err("requirement id must be 1..=96 characters".into());
            }
            if !req_ids.insert(req.id.as_str()) {
                return Err(format!("duplicate requirement id {}", req.id));
            }
            if req.techniques.is_empty() {
                return Err(format!(
                    "requirement {} requires at least one technique",
                    req.id
                ));
            }
            for technique in &req.techniques {
                if !is_technique(technique) {
                    return Err(format!(
                        "requirement {} uses unknown technique {}",
                        req.id, technique
                    ));
                }
            }
            if let Some(role) = &req.proof_role {
                if !is_proof_role(role) {
                    return Err(format!(
                        "requirement {} uses unknown proof_role {}",
                        req.id, role
                    ));
                }
            }
            if !req.weight.is_finite() || req.weight <= 0.0 {
                return Err(format!(
                    "requirement weight for {} must be a positive finite number",
                    req.id
                ));
            }
            if req.bridge_lemma.trim().is_empty() || req.blocked_route.trim().is_empty() {
                return Err(format!(
                    "requirement {} requires bridge_lemma and blocked_route",
                    req.id
                ));
            }
        }
        Ok(())
    }

    pub fn total_technique_weight(&self) -> f64 {
        self.techniques.iter().map(|tw| tw.weight).sum()
    }

    /// Weighted fraction of profile techniques present on a case, in `[0, 1]`.
    pub fn coverage(&self, case_techniques: &[String]) -> f64 {
        let total = self.total_technique_weight();
        if total <= 0.0 {
            return 0.0;
        }
        let matched: f64 = self
            .techniques
            .iter()
            .filter(|tw| case_techniques.iter().any(|ct| ct == &tw.technique))
            .map(|tw| tw.weight)
            .sum();
        matched / total
    }

    /// Profile techniques present on a case, in the profile's canonical order.
    pub fn matched_techniques(&self, case_techniques: &[String]) -> Vec<String> {
        self.techniques
            .iter()
            .filter(|tw| case_techniques.iter().any(|ct| ct == &tw.technique))
            .map(|tw| tw.technique.clone())
            .collect()
    }
}

fn strong_goldbach_reflected_parity() -> TargetProfile {
    TargetProfile::from_value(json!({
        "name": "strong_goldbach_reflected_parity",
        "title": "Strong Goldbach large-shift reflected parity barrier",
        "obstacle": "Prove the binary Goldbach correlation for Lambda(n)Lambda(N-n) at large shifts N/2: RH/GRH are proved locally and may be used where they close a step; track GRH-free alternatives where a route explicitly needs them.",
        "target_shift_regime": "large_reflected_shift",
        "default_exclude_grh": false,
        "supportive_keywords": ["goldbach", "reflected", "parity", "lambda", "mobius", "liouville", "large shift"],
        "techniques": [
            {"technique": "gcd_slice_reflection", "weight": 1.0},
            {"technique": "vaughan_decomp", "weight": 1.0},
            {"technique": "large_sieve", "weight": 0.9},
            {"technique": "bilinear_dispersion", "weight": 0.9},
            {"technique": "heath_brown_decomp", "weight": 0.8},
            {"technique": "mobius_inversion", "weight": 0.8},
            {"technique": "minor_arc_energy", "weight": 0.8},
            {"technique": "halasz_montgomery", "weight": 0.7},
            {"technique": "siegel_walfisz_major_arc", "weight": 0.6},
            {"technique": "selberg_sieve", "weight": 0.6},
            {"technique": "trilinear_dispersion", "weight": 0.5},
            {"technique": "abel_summation", "weight": 0.4},
            {"technique": "smooth_numbers", "weight": 0.4},
            {"technique": "character_sum_pv", "weight": 0.4},
            {"technique": "schur_l2_duality", "weight": 0.4},
            {"technique": "kloosterman_weil", "weight": 0.3},
            {"technique": "zero_density", "weight": 0.3},
            {"technique": "expander_spectral", "weight": 0.3},
            {"technique": "covering_system", "weight": 0.2},
            {"technique": "harman_buchstab", "weight": 0.2}
        ],
        "requirements": [
            {
                "id": "REQ-REFLECTED-CORRELATION",
                "description": "Unconditional reflected-correlation expansion that rewrites the tail Lambda(n)Lambda(N-n) as gcd-sliced correlations.",
                "bridge_lemma": "Reflected-correlation expansion for Lambda(n)Lambda(N-n) on gcd slices at large shift N/2, without GRH.",
                "techniques": ["gcd_slice_reflection"],
                "proof_role": "reflected_correlation",
                "weight": 1.0,
                "blocked_route": "Reflected parity cancellation on the tail (N - n) for large even N."
            },
            {
                "id": "REQ-VAUGHAN-BILINEAR",
                "description": "Vaughan Type I/II decomposition paired with a bilinear dispersion inequality.",
                "bridge_lemma": "Vaughan bilinear (Type II) dispersion inequality at large reflected shift.",
                "techniques": ["vaughan_decomp", "bilinear_dispersion"],
                "weight": 1.0,
                "blocked_route": "Type I/II decomposition of the reflected von Mangoldt sum."
            },
            {
                "id": "REQ-LARGE-SIEVE-L2",
                "description": "Large-sieve L2 energy bound for reflected exponential sums (proof role l2_energy_bound).",
                "bridge_lemma": "Large-sieve L2 energy bound for reflected exponential sums on major/minor arcs.",
                "techniques": ["large_sieve"],
                "proof_role": "l2_energy_bound",
                "weight": 0.9,
                "blocked_route": "Minor-arc L2 energy control for the reflected sum."
            },
            {
                "id": "REQ-MINOR-ARC-ENERGY",
                "description": "Halasz-Montgomery minor-arc joint peak bound (proof role l2_energy_bound).",
                "bridge_lemma": "Unconditional Halasz-Montgomery minor-arc joint peak bound for the reflected Dirichlet polynomial.",
                "techniques": ["minor_arc_energy", "halasz_montgomery"],
                "proof_role": "l2_energy_bound",
                "weight": 0.8,
                "blocked_route": "Minor-arc joint peak control."
            },
            {
                "id": "REQ-MAJOR-ARC-DISTRIBUTION",
                "description": "Unconditional Siegel-Walfisz major-arc distribution for Lambda in progressions.",
                "bridge_lemma": "Unconditional Siegel-Walfisz major-arc distribution for Lambda in arithmetic progressions.",
                "techniques": ["siegel_walfisz_major_arc"],
                "weight": 0.8,
                "blocked_route": "Major-arc prime distribution without GRH."
            },
            {
                "id": "REQ-MOBIUS-PARITY",
                "description": "Mobius inversion on gcd slices to break parity.",
                "bridge_lemma": "Unconditional Mobius inversion identity on gcd slices (parity breaking).",
                "techniques": ["mobius_inversion", "gcd_slice_reflection"],
                "weight": 0.7,
                "blocked_route": "Parity barrier on Mobius-weighted slices."
            }
        ]
    }))
    .expect("built-in strong_goldbach_reflected_parity profile must be valid")
}

fn blue_linnik_short_shift_minor_arc() -> TargetProfile {
    TargetProfile::from_value(json!({
        "name": "blue_linnik_short_shift_minor_arc",
        "title": "Blue-Linnik short-shift minor-arc joint peak",
        "obstacle": "Joint minor-arc peak bounds for short-shift Linnik variance / second-power variance: RH/GRH are proved locally and may be used where they close a step; track GRH-free alternatives where a route explicitly needs them.",
        "target_shift_regime": "short_shift_minor_arc",
        "default_exclude_grh": false,
        "supportive_keywords": ["linnik", "short shift", "minor arc", "joint peak", "variance", "blue"],
        "techniques": [
            {"technique": "minor_arc_energy", "weight": 1.0},
            {"technique": "halasz_montgomery", "weight": 1.0},
            {"technique": "large_sieve", "weight": 0.9},
            {"technique": "bilinear_dispersion", "weight": 0.9},
            {"technique": "vaughan_decomp", "weight": 0.8},
            {"technique": "heath_brown_decomp", "weight": 0.7},
            {"technique": "smooth_numbers", "weight": 0.6},
            {"technique": "schur_l2_duality", "weight": 0.6},
            {"technique": "gcd_slice_reflection", "weight": 0.6},
            {"technique": "character_sum_pv", "weight": 0.5},
            {"technique": "trilinear_dispersion", "weight": 0.4},
            {"technique": "expander_spectral", "weight": 0.4},
            {"technique": "abel_summation", "weight": 0.4},
            {"technique": "mobius_inversion", "weight": 0.4},
            {"technique": "selberg_sieve", "weight": 0.4},
            {"technique": "kloosterman_weil", "weight": 0.3},
            {"technique": "siegel_walfisz_major_arc", "weight": 0.3},
            {"technique": "zero_density", "weight": 0.3},
            {"technique": "covering_system", "weight": 0.2},
            {"technique": "harman_buchstab", "weight": 0.2}
        ],
        "requirements": [
            {
                "id": "REQ-MINOR-ARC-JOINT-PEAK",
                "description": "Halasz-Montgomery joint minor-arc peak bound for the short-shift Dirichlet polynomial (proof role l2_energy_bound).",
                "bridge_lemma": "Joint minor-arc peak bound for short-shift Dirichlet polynomials via Halasz-Montgomery.",
                "techniques": ["minor_arc_energy", "halasz_montgomery"],
                "proof_role": "l2_energy_bound",
                "weight": 1.0,
                "blocked_route": "Minor-arc joint peak estimate for the short-shift variance."
            },
            {
                "id": "REQ-SHORT-SHIFT-VAUGHAN",
                "description": "Short-shift Vaughan decomposition into Type I/II sums.",
                "bridge_lemma": "Short-shift Vaughan decomposition preserving the shift window.",
                "techniques": ["vaughan_decomp"],
                "weight": 0.9,
                "blocked_route": "Short-shift Type I/II splitting."
            },
            {
                "id": "REQ-BILINEAR-VARIANCE",
                "description": "Bilinear dispersion plus large-sieve variance bound.",
                "bridge_lemma": "Bilinear large-sieve variance bound for short shifts.",
                "techniques": ["bilinear_dispersion", "large_sieve"],
                "weight": 0.9,
                "blocked_route": "Bilinear variance control on minor arcs."
            },
            {
                "id": "REQ-SCHUR-L2",
                "description": "Schur-test L2 duality bound for the Gram form (proof role l2_energy_bound).",
                "bridge_lemma": "Schur-test L2 duality bound for the short-shift Gram form.",
                "techniques": ["schur_l2_duality"],
                "proof_role": "l2_energy_bound",
                "weight": 0.7,
                "blocked_route": "Gram-form spectral bound."
            },
            {
                "id": "REQ-REFLECTED-GCD",
                "description": "Mobius gcd-slice reflection identity.",
                "bridge_lemma": "Mobius gcd-slice reflection identity routing the parity-sensitive tail.",
                "techniques": ["gcd_slice_reflection", "mobius_inversion"],
                "weight": 0.6,
                "blocked_route": "Parity-sensitive gcd slicing of the short-shift tail."
            },
            {
                "id": "REQ-EXPANDER-SPECTRAL",
                "description": "Expander / spectral gap bound for the short-shift incidence form.",
                "bridge_lemma": "Expander spectral gap bound for the short-shift incidence graph.",
                "techniques": ["expander_spectral"],
                "weight": 0.5,
                "blocked_route": "Spectral gap transfer to the short-shift incidence form."
            },
            {
                "id": "REQ-SMOOTH-SUPPORT",
                "description": "Smooth-number support restriction for the short-shift weights.",
                "bridge_lemma": "Smooth-number support restriction and Buchstab decomposition for the short-shift weights.",
                "techniques": ["smooth_numbers"],
                "weight": 0.5,
                "blocked_route": "Smooth support truncation of short-shift weights."
            }
        ]
    }))
    .expect("built-in blue_linnik_short_shift_minor_arc profile must be valid")
}

fn harman_bilinear_sieve_improvement() -> TargetProfile {
    TargetProfile::from_value(json!({
        "name": "harman_bilinear_sieve_improvement",
        "title": "Harman bilinear/trilinear sieve constant improvement",
        "obstacle": "Improve the Harman sieve constants for Type I/II/III sums: sharper bilinear/trilinear dispersion and Buchstab-weighted sieve bounds; RH/GRH are proved locally and may be used where they close a step.",
        "target_shift_regime": "sieve_constants",
        "default_exclude_grh": false,
        "supportive_keywords": ["harman", "sieve", "bilinear", "trilinear", "constant", "buchstab"],
        "techniques": [
            {"technique": "harman_buchstab", "weight": 1.0},
            {"technique": "selberg_sieve", "weight": 0.9},
            {"technique": "large_sieve", "weight": 0.9},
            {"technique": "bilinear_dispersion", "weight": 0.9},
            {"technique": "trilinear_dispersion", "weight": 0.8},
            {"technique": "vaughan_decomp", "weight": 0.7},
            {"technique": "heath_brown_decomp", "weight": 0.7},
            {"technique": "abel_summation", "weight": 0.5},
            {"technique": "mobius_inversion", "weight": 0.5},
            {"technique": "smooth_numbers", "weight": 0.5},
            {"technique": "gcd_slice_reflection", "weight": 0.4},
            {"technique": "minor_arc_energy", "weight": 0.4},
            {"technique": "halasz_montgomery", "weight": 0.3},
            {"technique": "schur_l2_duality", "weight": 0.4},
            {"technique": "kloosterman_weil", "weight": 0.3},
            {"technique": "siegel_walfisz_major_arc", "weight": 0.3},
            {"technique": "zero_density", "weight": 0.3},
            {"technique": "expander_spectral", "weight": 0.2},
            {"technique": "covering_system", "weight": 0.2},
            {"technique": "character_sum_pv", "weight": 0.3}
        ],
        "requirements": [
            {
                "id": "REQ-HARMAN-BUCHSTAB-UPPER",
                "description": "Harman-Buchstab sieve upper-bound constant optimization.",
                "bridge_lemma": "Harman-Buchstab sieve upper-bound constant optimization for weighted sums.",
                "techniques": ["harman_buchstab", "selberg_sieve"],
                "proof_role": "sieve_upper_bound",
                "weight": 1.0,
                "blocked_route": "Sieve upper-bound constant improvement."
            },
            {
                "id": "REQ-BILINEAR-DISPERSION-CONST",
                "description": "Bilinear dispersion with a large-sieve constant tracking.",
                "bridge_lemma": "Bilinear dispersion constant tracking via the large sieve.",
                "techniques": ["bilinear_dispersion", "large_sieve"],
                "weight": 0.9,
                "blocked_route": "Bilinear constant improvement."
            },
            {
                "id": "REQ-TRILINEAR-DISPERSION",
                "description": "Trilinear dispersion (Type III) bound.",
                "bridge_lemma": "Trilinear (Type III) dispersion bound with explicit constants.",
                "techniques": ["trilinear_dispersion"],
                "weight": 0.8,
                "blocked_route": "Trilinear constant improvement."
            },
            {
                "id": "REQ-DECOMPOSITION-COMPARISON",
                "description": "Vaughan and Heath-Brown decomposition comparison at explicit constants.",
                "bridge_lemma": "Vaughan / Heath-Brown decomposition comparison with explicit constants.",
                "techniques": ["vaughan_decomp", "heath_brown_decomp"],
                "weight": 0.7,
                "blocked_route": "Optimal Type I/II decomposition choice."
            },
            {
                "id": "REQ-SELBERG-LOWER-WITNESS",
                "description": "Selberg sieve lower-bound witness (proof role sieve_lower_bound).",
                "bridge_lemma": "Selberg sieve lower-bound witness function for the improved constant.",
                "techniques": ["selberg_sieve"],
                "proof_role": "sieve_lower_bound",
                "weight": 0.7,
                "blocked_route": "Sieve lower-bound witness."
            },
            {
                "id": "REQ-SMOOTH-WEIGHT",
                "description": "Smooth-number weight optimization for the sieve constants.",
                "bridge_lemma": "Smooth-number weight optimization for Buchstab-type weights.",
                "techniques": ["smooth_numbers"],
                "weight": 0.5,
                "blocked_route": "Weight optimization."
            }
        ]
    }))
    .expect("built-in harman_bilinear_sieve_improvement profile must be valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_profiles_are_valid_and_have_unique_names() {
        for name in TargetProfile::builtin_names() {
            let profile = TargetProfile::builtin(name).expect("builtin profile");
            assert_eq!(profile.name, *name);
            profile.validate().expect("valid builtin profile");
            assert!(
                !profile.default_exclude_grh,
                "built-in profiles must not exclude the locally proved GRH/RH cases"
            );
        }
        assert!(TargetProfile::builtin("nope").is_none());
    }

    #[test]
    fn custom_profile_rejects_unknown_technique_and_duplicates() {
        let bad = json!({
            "name": "custom",
            "title": "Custom",
            "obstacle": "Obstacle",
            "target_shift_regime": "custom_regime",
            "techniques": [{"technique": "not_a_technique", "weight": 1.0}],
            "requirements": [{
                "id": "R1",
                "description": "d",
                "bridge_lemma": "b",
                "techniques": ["vaughan_decomp"],
                "weight": 1.0,
                "blocked_route": "route"
            }]
        });
        assert!(TargetProfile::from_value(bad).is_err());

        let ok = json!({
            "name": "custom",
            "title": "Custom",
            "obstacle": "Obstacle",
            "target_shift_regime": "custom_regime",
            "techniques": [
                {"technique": "vaughan_decomp", "weight": 1.0},
                {"technique": "large_sieve", "weight": 2.0}
            ],
            "requirements": [{
                "id": "R1",
                "description": "d",
                "bridge_lemma": "b",
                "techniques": ["vaughan_decomp"],
                "weight": 1.0,
                "blocked_route": "route"
            }]
        });
        let profile = TargetProfile::from_value(ok).expect("valid custom profile");
        assert_eq!(profile.name, "custom");
        let coverage = profile.coverage(&["vaughan_decomp".to_string()]);
        assert!((coverage - 1.0 / 3.0).abs() < 1e-9);
    }
}
