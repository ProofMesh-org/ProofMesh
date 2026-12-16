//! The three #712 parity probes, ported to Rust with matched support and provenance.

use crate::calibration::ControlPreconditionMatch;
use crate::json::Json;
use crate::provenance::{
    engine_source_sha256, report_sha256, validate_candidate_id, validate_catalog_pins,
    validate_catalog_text, validate_sha256_hex, ENGINE_SOURCE_TEXT,
};
use crate::sieve::{
    dirichlet_character, floor_pow_rational_approx, rational_exponent, Deadline, Tables,
    MAX_SUPPORTED_N, SUPPORTED_CHARACTER_MODULI,
};
use crate::{DataSplit, LabError, LabResult};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path};

pub use crate::sieve::floor_pow_rational;

pub const MAX_CANDIDATE_BYTES: u64 = 1_000_000;
pub const PROBE_TYPES: [&str; 3] = [
    "reflection_mobius",
    "bilinear_type2",
    "short_interval_entropy",
];
pub const DEFAULT_ROUGHNESS: [f64; 2] = [0.15, 0.25];
pub const MIN_PROBE_EVEN_N: u32 = 100;
pub const MIN_EVEN_N_COUNT: usize = 4;
pub const MAX_EVEN_N_COUNT: usize = 32;
pub const REFERENCE_KIT_ID: &str = "short2-finite-variance-transfer";
pub const SCORING_RULE: &str = "requires roughness 0.15 and 0.25; last three decade bins have same-sign difference >5*sqrt(1/prime_count_floor+1/rough_count), counts>=100, loglog slope>-0.1; finite triage only";

const REFLECTION_OPTIONS: [&str; 3] = ["shift", "statistic", "small_prime_cutoff"];
const BILINEAR_OPTIONS: [&str; 3] = ["alpha", "beta", "m_exp"];
const ENTROPY_OPTIONS: [&str; 2] = ["window", "offset"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeType {
    ReflectionMobius,
    BilinearType2,
    ShortIntervalEntropy,
}

impl ProbeType {
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeType::ReflectionMobius => "reflection_mobius",
            ProbeType::BilinearType2 => "bilinear_type2",
            ProbeType::ShortIntervalEntropy => "short_interval_entropy",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "reflection_mobius" => Some(ProbeType::ReflectionMobius),
            "bilinear_type2" => Some(ProbeType::BilinearType2),
            "short_interval_entropy" => Some(ProbeType::ShortIntervalEntropy),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Statistic {
    Liouville,
    SmallFactor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaMode {
    Liouville,
    One,
    Mod3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BetaMode {
    Liouville,
    One,
}

/// Fully validated schema-2 probe candidate.
#[derive(Clone, Debug)]
pub struct CandidateSpec {
    pub id: String,
    pub statement: String,
    pub target_task: String,
    pub target_node: String,
    pub node_version: u32,
    pub deduction: String,
    pub required_saving: String,
    pub missing_inputs: Vec<String>,
    pub probe_type: ProbeType,
    pub even_n: Vec<u32>,
    pub roughness_exp: Vec<f64>,
    pub shift: i32,
    pub statistic: Statistic,
    pub small_prime_cutoff: u32,
    pub alpha: AlphaMode,
    pub beta: BetaMode,
    pub m_exp: f64,
    pub window: Option<u32>,
    pub offset: u32,
    pub config_sha256: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoughControl {
    pub z: u32,
    pub mean: Option<f64>,
    pub mass: f64,
    pub difference: Option<f64>,
}

impl RoughControl {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("z", Json::Int(self.z as i64)),
            ("mean", opt_float(self.mean)),
            ("mass", Json::Float(self.mass)),
            ("difference", opt_float(self.difference)),
        ])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CharacterControl {
    pub prime_mean: Option<f64>,
    pub difference_vs_lambda: Option<f64>,
}

impl CharacterControl {
    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("prime_mean", opt_float(self.prime_mean)),
            ("difference_vs_lambda", opt_float(self.difference_vs_lambda)),
        ])
    }
}

#[derive(Clone, Debug)]
pub struct RowData {
    pub n: u32,
    pub prime_mean: Option<f64>,
    pub prime_mass: f64,
    pub global_mean: Option<f64>,
    pub global_mass: f64,
    pub rough: Vec<(String, RoughControl)>,
    pub detail: Json,
    pub control_precondition_match: ControlPreconditionMatch,
    pub character_controls: Vec<(String, CharacterControl)>,
}

impl RowData {
    pub fn to_json(&self) -> Json {
        let mut entries = vec![
            ("N", Json::Int(self.n as i64)),
            ("prime_mean", opt_float(self.prime_mean)),
            ("prime_mass", Json::Float(self.prime_mass)),
            ("global_nu_plus_mean", opt_float(self.global_mean)),
            ("global_nu_plus_mass", Json::Float(self.global_mass)),
            (
                "rough_controls",
                Json::Object(
                    self.rough
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_json()))
                        .collect(),
                ),
            ),
            ("detail", self.detail.clone()),
            (
                "control_precondition_match",
                self.control_precondition_match.to_json(),
            ),
        ];
        if !self.character_controls.is_empty() {
            entries.push((
                "character_controls",
                Json::Object(
                    self.character_controls
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_json()))
                        .collect(),
                ),
            ));
        }
        Json::object(entries)
    }
}

fn opt_float(value: Option<f64>) -> Json {
    match value {
        Some(number) => Json::Float(number),
        None => Json::Null,
    }
}

fn opt_mean(signed: f64, mass: f64) -> Option<f64> {
    if mass > 0.0 {
        Some(signed / mass)
    } else {
        None
    }
}

pub fn format_delta(delta: f64) -> String {
    format!("{delta}")
}

pub fn z_threshold(n: u32, delta: f64) -> u32 {
    floor_pow_rational_approx(u64::from(n), delta).min(u64::from(u32::MAX)) as u32
}

fn required<'a>(value: &'a Json, key: &str) -> LabResult<&'a Json> {
    value
        .get(key)
        .ok_or_else(|| LabError::Invalid(format!("candidate lacks required field {key}")))
}

fn required_str<'a>(value: &'a Json, key: &str) -> LabResult<&'a str> {
    required(value, key)?
        .as_str()
        .ok_or_else(|| LabError::Invalid(format!("{key} must be a string")))
}

fn optional_str<'a>(value: &'a Json, key: &str) -> LabResult<Option<&'a str>> {
    match value.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(item) => item
            .as_str()
            .map(Some)
            .ok_or_else(|| LabError::Invalid(format!("{key} must be a string"))),
    }
}

fn required_int(value: &Json, key: &str) -> LabResult<i64> {
    match required(value, key)? {
        Json::Int(number) => Ok(*number),
        _ => Err(LabError::Invalid(format!("{key} must be an integer"))),
    }
}

fn optional_int(value: &Json, key: &str, default: i64) -> LabResult<i64> {
    match value.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(Json::Int(number)) => Ok(*number),
        Some(_) => Err(LabError::Invalid(format!("{key} must be an integer"))),
    }
}

fn validate_catalog_texts(value: &Json) -> LabResult<()> {
    let id = required_str(value, "id")?;
    validate_candidate_id(id)?;
    for field in [
        "statement",
        "target_task",
        "target_node",
        "deduction",
        "required_saving",
    ] {
        let text = required_str(value, field)?;
        validate_catalog_text(text, field, 4096)?;
    }
    let missing = required(value, "missing_inputs")?
        .as_array()
        .ok_or_else(|| LabError::Invalid("missing_inputs must be an array".into()))?;
    if missing.is_empty() || missing.len() > 32 {
        return Err(LabError::Invalid("invalid catalog missing_inputs".into()));
    }
    let mut seen_relaxed = BTreeSet::new();
    for item in missing {
        let text = item
            .as_str()
            .ok_or_else(|| LabError::Invalid("invalid catalog missing_inputs".into()))?;
        validate_catalog_text(text, "missing_inputs", 1024)?;
        if !seen_relaxed.insert(text.trim().to_string()) {
            return Err(LabError::Invalid("duplicate catalog missing_inputs".into()));
        }
    }
    Ok(())
}

fn validate_even_n(value: &Json) -> LabResult<Vec<u32>> {
    let values = required(value, "even_n")?.as_array().ok_or_else(|| {
        LabError::Invalid("probe requires four sorted distinct even N within bounds".into())
    })?;
    if !(MIN_EVEN_N_COUNT..=MAX_EVEN_N_COUNT).contains(&values.len()) {
        return Err(LabError::Invalid(format!(
            "probe requires {MIN_EVEN_N_COUNT}..={MAX_EVEN_N_COUNT} sorted distinct even N within bounds"
        )));
    }
    let mut out = Vec::with_capacity(values.len());
    for item in values {
        let Json::Int(number) = item else {
            return Err(LabError::Invalid(
                "probe requires four sorted distinct even N within bounds".into(),
            ));
        };
        if *number < MIN_PROBE_EVEN_N as i64 || *number > MAX_SUPPORTED_N as i64 || *number % 2 != 0
        {
            return Err(LabError::Invalid(
                "probe requires four sorted distinct even N within bounds".into(),
            ));
        }
        out.push(*number as u32);
    }
    if out.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(LabError::Invalid(
            "probe requires four sorted distinct even N within bounds".into(),
        ));
    }
    Ok(out)
}

fn validate_roughness(value: &Json) -> LabResult<Vec<f64>> {
    let Some(raw) = value.get("roughness_exp") else {
        return Ok(DEFAULT_ROUGHNESS.to_vec());
    };
    let items = raw.as_array().ok_or_else(|| {
        LabError::Invalid(
            "roughness_exp must contain 1..8 distinct finite exponents in (0,0.5)".into(),
        )
    })?;
    if items.is_empty() || items.len() > 8 {
        return Err(LabError::Invalid(
            "roughness_exp must contain 1..8 distinct finite exponents in (0,0.5)".into(),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for item in items {
        let Json::Float(number) = item else {
            return Err(LabError::Invalid(
                "roughness_exp must contain 1..8 distinct finite exponents in (0,0.5)".into(),
            ));
        };
        if !number.is_finite()
            || !(0.0 < *number && *number < 0.5)
            || rational_exponent(*number).is_none()
        {
            return Err(LabError::Invalid(
                "roughness_exp must contain 1..8 distinct finite rational exponents in (0,0.5) with denominator <= 1000".into(),
            ));
        }
        if !seen.insert(format_delta(*number)) {
            return Err(LabError::Invalid(
                "roughness_exp must contain 1..8 distinct finite exponents in (0,0.5)".into(),
            ));
        }
        out.push(*number);
    }
    Ok(out)
}

fn check_option_keys(value: &Json, probe: ProbeType) -> LabResult<()> {
    let object = value
        .as_object()
        .ok_or_else(|| LabError::Invalid("candidate must be a JSON object".into()))?;
    for (key, _) in object {
        let belongs_reflection = REFLECTION_OPTIONS.contains(&key.as_str());
        let belongs_bilinear = BILINEAR_OPTIONS.contains(&key.as_str());
        let belongs_entropy = ENTROPY_OPTIONS.contains(&key.as_str());
        let allowed = match probe {
            ProbeType::ReflectionMobius => belongs_reflection,
            ProbeType::BilinearType2 => belongs_bilinear,
            ProbeType::ShortIntervalEntropy => belongs_entropy,
        };
        if (belongs_reflection || belongs_bilinear || belongs_entropy) && !allowed {
            return Err(LabError::Invalid(
                "probe-specific option used for another probe_type".into(),
            ));
        }
    }
    Ok(())
}

/// Validate a parsed candidate JSON object into a typed [`CandidateSpec`].
pub fn candidate_from_json(value: &Json, config_sha256: String) -> LabResult<CandidateSpec> {
    validate_sha256_hex("config_sha256", &config_sha256)?;
    let schema = required_int(value, "schema_version")?;
    let mode = required_str(value, "mode")?;
    if schema != 2 || mode != "probe" {
        return Err(LabError::Invalid(
            "probe requires schema 2 and probe mode".into(),
        ));
    }
    let probe_type_raw = required_str(value, "probe_type")?;
    let probe_type = ProbeType::parse(probe_type_raw)
        .ok_or_else(|| LabError::Invalid("unknown probe_type".into()))?;
    let proof_status = required_str(value, "proof_status")?;
    if proof_status != "numerical" {
        return Err(LabError::Invalid(
            "finite experiments must have numerical proof_status".into(),
        ));
    }
    validate_catalog_texts(value)?;
    let node_version = required_int(value, "node_version")?;
    if node_version < 1 {
        return Err(LabError::Invalid("invalid node_version".into()));
    }
    let even_n = validate_even_n(value)?;
    let roughness_exp = validate_roughness(value)?;
    check_option_keys(value, probe_type)?;

    let mut spec = CandidateSpec {
        id: required_str(value, "id")?.to_string(),
        statement: required_str(value, "statement")?.to_string(),
        target_task: required_str(value, "target_task")?.to_string(),
        target_node: required_str(value, "target_node")?.to_string(),
        node_version: node_version as u32,
        deduction: required_str(value, "deduction")?.to_string(),
        required_saving: required_str(value, "required_saving")?.to_string(),
        missing_inputs: required(value, "missing_inputs")?
            .as_array()
            .ok_or_else(|| LabError::Invalid("missing_inputs must be an array".into()))?
            .iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| LabError::Invalid("missing_inputs must contain strings".into()))?,
        probe_type,
        even_n,
        roughness_exp,
        shift: 0,
        statistic: Statistic::Liouville,
        small_prime_cutoff: 3,
        alpha: AlphaMode::Mod3,
        beta: BetaMode::Liouville,
        m_exp: 0.35,
        window: None,
        offset: 2,
        config_sha256,
    };

    match probe_type {
        ProbeType::BilinearType2 => {
            if let Some(alpha) = optional_str(value, "alpha")? {
                spec.alpha = match alpha {
                    "liouville" => AlphaMode::Liouville,
                    "one" => AlphaMode::One,
                    "mod3" => AlphaMode::Mod3,
                    _ => {
                        return Err(LabError::Invalid(
                            "unsupported bilinear weights or range".into(),
                        ))
                    }
                };
            }
            if let Some(beta) = optional_str(value, "beta")? {
                spec.beta = match beta {
                    "liouville" => BetaMode::Liouville,
                    "one" => BetaMode::One,
                    _ => {
                        return Err(LabError::Invalid(
                            "unsupported bilinear weights or range".into(),
                        ))
                    }
                };
            }
            if let Some(raw) = value.get("m_exp") {
                let Json::Float(exponent) = raw else {
                    return Err(LabError::Invalid(
                        "unsupported bilinear weights or range".into(),
                    ));
                };
                if !exponent.is_finite() || !(0.25..=0.5).contains(exponent) {
                    return Err(LabError::Invalid(
                        "unsupported bilinear weights or range".into(),
                    ));
                }
                spec.m_exp = *exponent;
            }
        }
        ProbeType::ShortIntervalEntropy => {
            let offset = optional_int(value, "offset", 2)?;
            if !(2..=64).contains(&offset) {
                return Err(LabError::Invalid("invalid entropy window or offset".into()));
            }
            spec.offset = offset as u32;
            if let Some(raw) = value.get("window") {
                let Json::Int(window) = raw else {
                    return Err(LabError::Invalid("invalid entropy window or offset".into()));
                };
                if !(16..=100_000).contains(window) {
                    return Err(LabError::Invalid("invalid entropy window or offset".into()));
                }
                spec.window = Some(*window as u32);
            }
        }
        ProbeType::ReflectionMobius => {
            let shift = optional_int(value, "shift", 0)?;
            if !(-64..=64).contains(&shift) {
                return Err(LabError::Invalid(
                    "invalid reflection shift or statistic".into(),
                ));
            }
            spec.shift = shift as i32;
            if let Some(statistic) = optional_str(value, "statistic")? {
                spec.statistic = match statistic {
                    "liouville" => Statistic::Liouville,
                    "small_factor" => Statistic::SmallFactor,
                    _ => {
                        return Err(LabError::Invalid(
                            "invalid reflection shift or statistic".into(),
                        ))
                    }
                };
            }
            let cutoff = optional_int(value, "small_prime_cutoff", 3)?;
            if !(2..=100).contains(&cutoff) {
                return Err(LabError::Invalid(
                    "invalid reflection shift or statistic".into(),
                ));
            }
            spec.small_prime_cutoff = cutoff as u32;
        }
    }
    Ok(spec)
}

/// Load and normalise a candidate JSON file, rejecting oversized inputs before parsing.
pub fn load_candidate_file(path: &Path) -> LabResult<CandidateSpec> {
    let metadata = fs::metadata(path)
        .map_err(|error| LabError::Io(format!("candidate {}: {error}", path.display())))?;
    if metadata.len() > MAX_CANDIDATE_BYTES {
        return Err(LabError::Invalid("candidate JSON exceeds 1 MB".into()));
    }
    let bytes = fs::read(path)
        .map_err(|error| LabError::Io(format!("candidate {}: {error}", path.display())))?;
    load_candidate_bytes(&bytes)
}

/// Load candidate bytes with CRLF normalisation and pin the normalised config digest.
pub fn load_candidate_bytes(bytes: &[u8]) -> LabResult<CandidateSpec> {
    if bytes.len() as u64 > MAX_CANDIDATE_BYTES {
        return Err(LabError::Invalid("candidate JSON exceeds 1 MB".into()));
    }
    let normalized = crate::sha256::normalize_crlf(bytes);
    let text = std::str::from_utf8(&normalized)
        .map_err(|_| LabError::Invalid("candidate JSON must be UTF-8".into()))?;
    let value = Json::parse(text).map_err(LabError::Invalid)?;
    if value.as_object().is_none() {
        return Err(LabError::Invalid("candidate must be a JSON object".into()));
    }
    let digest = crate::sha256::sha256_hex(&normalized);
    candidate_from_json(&value, digest)
}

/// Validate the sieve bound before any table allocation.
pub fn validate_probe_bounds(spec: &CandidateSpec, max_n: u32) -> LabResult<u32> {
    if !(MIN_PROBE_EVEN_N..=MAX_SUPPORTED_N).contains(&max_n) {
        return Err(LabError::Invalid(format!(
            "max_n must be in {MIN_PROBE_EVEN_N}..={MAX_SUPPORTED_N}"
        )));
    }
    let max_even = spec
        .even_n
        .iter()
        .copied()
        .max()
        .ok_or_else(|| LabError::Invalid("candidate has no even_n values".into()))?;
    if max_even > max_n {
        return Err(LabError::Invalid(format!(
            "even_n {max_even} exceeds validated max_n {max_n}"
        )));
    }
    let sieve_limit64 = if spec.probe_type == ProbeType::ReflectionMobius {
        max_even as u64 + spec.shift.max(0) as u64
    } else {
        max_even as u64
    };
    if sieve_limit64 > max_n as u64 || sieve_limit64 > MAX_SUPPORTED_N as u64 {
        return Err(LabError::Invalid(
            "shift would exceed the sieve N bound".into(),
        ));
    }
    Ok(sieve_limit64 as u32)
}

#[allow(clippy::too_many_arguments)]
fn build_row(
    n: u32,
    deltas: &[f64],
    zs: &[u32],
    prime_mean: Option<f64>,
    prime_mass: f64,
    global_mean: Option<f64>,
    global_mass: f64,
    rough_pairs: Vec<(Option<f64>, f64)>,
    detail: Json,
    character_controls: Vec<(String, CharacterControl)>,
) -> RowData {
    let mut rough = Vec::with_capacity(deltas.len());
    for ((delta, z), (control, mass)) in deltas.iter().zip(zs.iter()).zip(rough_pairs) {
        let difference = match (prime_mean, control) {
            (Some(prime), Some(control)) => Some(prime - control),
            _ => None,
        };
        rough.push((
            format_delta(*delta),
            RoughControl {
                z: *z,
                mean: control,
                mass,
                difference,
            },
        ));
    }
    let rough_support = rough.iter().all(|(_, control)| control.mass > 0.0);
    let precondition = ControlPreconditionMatch::new(
        prime_mass > 0.0 && prime_mean.is_some(),
        global_mass > 0.0 && global_mean.is_some(),
        rough_support,
    );
    RowData {
        n,
        prime_mean,
        prime_mass,
        global_mean,
        global_mass,
        rough,
        detail,
        control_precondition_match: precondition,
        character_controls,
    }
}

fn probe_reflection(
    tables: &Tables,
    n: u32,
    deltas: &[f64],
    zs: &[u32],
    spec: &CandidateSpec,
    deadline: &Deadline,
) -> LabResult<RowData> {
    deadline.check("reflection probe")?;
    let mut prime_mass = 0.0f64;
    let mut prime_signed = 0.0f64;
    let mut global_mass = 0.0f64;
    let mut global_signed = 0.0f64;
    let mut rough_mass = vec![0.0f64; zs.len()];
    let mut rough_signed = vec![0.0f64; zs.len()];
    let mut character_signed = [0.0f64; 4];
    let lam_max = tables.limit() as i64;
    let shift = spec.shift as i64;
    let cutoff = spec.small_prime_cutoff;
    let small_factor = spec.statistic == Statistic::SmallFactor;
    let mut ticks: usize = 0;

    for k in (3..n).step_by(2) {
        ticks += 1;
        if ticks & 0x3fff == 0 {
            deadline.check("reflection probe")?;
        }
        let reflected = n as i64 + shift - k as i64;
        if reflected < 1 || reflected > lam_max {
            continue;
        }
        let r = reflected as u32;
        let sign: f64 = if small_factor {
            if tables.smallest_prime_factor(k) <= cutoff {
                1.0
            } else {
                -1.0
            }
        } else {
            tables.lambda_at(r) as f64
        };
        let p_fac = tables.smallest_prime_factor(k);
        if tables.is_prime(k) {
            let weight = (k as f64).ln();
            prime_mass += weight;
            prime_signed += weight * sign;
            for (index, modulus) in SUPPORTED_CHARACTER_MODULI.iter().enumerate() {
                let chi = dirichlet_character(*modulus, r).unwrap_or(0) as f64;
                character_signed[index] += weight * chi;
            }
        } else if tables.lambda_at(k) == 1 {
            global_mass += 2.0;
            global_signed += 2.0 * sign;
            for (index, z) in zs.iter().enumerate() {
                if p_fac > (*z).max(2) {
                    rough_mass[index] += 2.0;
                    rough_signed[index] += 2.0 * sign;
                }
            }
        }
    }

    let prime_mean = opt_mean(prime_signed, prime_mass);
    let global_mean = opt_mean(global_signed, global_mass);
    let rough_pairs: Vec<(Option<f64>, f64)> = rough_signed
        .iter()
        .zip(rough_mass.iter())
        .map(|(&signed, &mass)| (opt_mean(signed, mass), mass))
        .collect();
    let detail = Json::object(vec![
        ("residue_mod_6", Json::Int((n % 6) as i64)),
        ("shift", Json::Int(spec.shift as i64)),
        (
            "prime_variance",
            match prime_mean {
                Some(mean) => Json::Float(1.0 - mean * mean),
                None => Json::Null,
            },
        ),
    ]);
    let mut character_controls = Vec::new();
    for (index, modulus) in SUPPORTED_CHARACTER_MODULI.iter().enumerate() {
        let chi_mean = opt_mean(character_signed[index], prime_mass);
        let difference = match (chi_mean, prime_mean) {
            (Some(chi), Some(lambda_mean)) => Some(chi - lambda_mean),
            _ => None,
        };
        character_controls.push((
            format!("chi{modulus}"),
            CharacterControl {
                prime_mean: chi_mean,
                difference_vs_lambda: difference,
            },
        ));
    }
    Ok(build_row(
        n,
        deltas,
        zs,
        prime_mean,
        prime_mass,
        global_mean,
        global_mass,
        rough_pairs,
        detail,
        character_controls,
    ))
}

fn probe_bilinear(
    tables: &Tables,
    n: u32,
    deltas: &[f64],
    zs: &[u32],
    spec: &CandidateSpec,
    deadline: &Deadline,
) -> LabResult<RowData> {
    deadline.check("bilinear probe")?;
    let lo = (floor_pow_rational_approx(u64::from(n), spec.m_exp) as u32).max(2);
    let hi = (n / 2).min(lo.saturating_mul(2));
    let mut prime_mass = 0.0f64;
    let mut prime_signed = 0.0f64;
    let mut global_mass = 0.0f64;
    let mut global_signed = 0.0f64;
    let mut rough_mass = vec![0.0f64; zs.len()];
    let mut rough_signed = vec![0.0f64; zs.len()];
    let mut pair_count = 0u64;
    let mut distinct_r: HashSet<u32> = HashSet::new();
    let mut ticks: usize = 0;

    for m in lo..hi {
        deadline.check("bilinear probe")?;
        let alpha: i32 = match spec.alpha {
            AlphaMode::Liouville => tables.lambda_at(m) as i32,
            AlphaMode::One => 1,
            AlphaMode::Mod3 => match m % 3 {
                1 => 1,
                2 => -1,
                _ => 0,
            },
        };
        if alpha == 0 {
            continue;
        }
        let k_lo = (n / (2 * m)).max(2);
        let k_hi = ((n - 3) / m).min(n);
        for k in k_lo..=k_hi {
            ticks += 1;
            if ticks & 0x3fff == 0 {
                deadline.check("bilinear probe")?;
            }
            let shifted = n - m * k;
            if shifted.is_multiple_of(2) {
                continue;
            }
            pair_count += 1;
            distinct_r.insert(shifted);
            let beta: i32 = match spec.beta {
                BetaMode::Liouville => tables.lambda_at(k) as i32,
                BetaMode::One => 1,
            };
            let sign = (alpha * beta) as f64;
            let p_fac = tables.smallest_prime_factor(shifted);
            if tables.is_prime(shifted) {
                let weight = (shifted as f64).ln();
                prime_mass += weight;
                prime_signed += weight * sign;
            } else if tables.lambda_at(shifted) == 1 {
                global_mass += 2.0;
                global_signed += 2.0 * sign;
                for (index, z) in zs.iter().enumerate() {
                    if p_fac > (*z).max(2) {
                        rough_mass[index] += 2.0;
                        rough_signed[index] += 2.0 * sign;
                    }
                }
            }
        }
    }

    let prime_mean = opt_mean(prime_signed, prime_mass);
    let global_mean = opt_mean(global_signed, global_mass);
    let rough_pairs: Vec<(Option<f64>, f64)> = rough_signed
        .iter()
        .zip(rough_mass.iter())
        .map(|(&signed, &mass)| (opt_mean(signed, mass), mass))
        .collect();
    let distinct_count = distinct_r.len() as u64;
    let detail = Json::object(vec![
        (
            "m_range",
            Json::Array(vec![Json::Int(lo as i64), Json::Int(hi as i64)]),
        ),
        ("n_window", Json::String("N/(2m)<=k<=(N-3)/m".to_string())),
        (
            "target",
            Json::String("shifted r = N - m*k >= 3".to_string()),
        ),
        ("pair_count", Json::Int(pair_count as i64)),
        ("distinct_r_count", Json::Int(distinct_count as i64)),
        (
            "repeated_pair_count",
            Json::Int(pair_count.saturating_sub(distinct_count) as i64),
        ),
        (
            "related_sample_note",
            Json::String(
                "pair_count counts (m,k) with alpha(m) != 0 and odd r=N-mk>=3; \
                 distinct_r_count counts unique r values so repeated r samples are \
                 not treated as independent observations"
                    .to_string(),
            ),
        ),
    ]);
    Ok(build_row(
        n,
        deltas,
        zs,
        prime_mean,
        prime_mass,
        global_mean,
        global_mass,
        rough_pairs,
        detail,
        Vec::new(),
    ))
}

fn mutual_information(counts: &[f64; 4]) -> (Option<f64>, f64) {
    let total: f64 = counts.iter().sum();
    if total == 0.0 {
        return (None, 0.0);
    }
    let probabilities = [
        counts[0] / total,
        counts[1] / total,
        counts[2] / total,
        counts[3] / total,
    ];
    let px = [
        probabilities[0] + probabilities[1],
        probabilities[2] + probabilities[3],
    ];
    let py = [
        probabilities[0] + probabilities[2],
        probabilities[1] + probabilities[3],
    ];
    let mut info = 0.0f64;
    for (index, probability) in probabilities.iter().enumerate() {
        if *probability > 0.0 {
            let denominator = px[index / 2] * py[index % 2];
            info += probability * (probability / denominator).log2();
        }
    }
    (Some(info), total)
}

fn probe_entropy(
    tables: &Tables,
    n: u32,
    deltas: &[f64],
    zs: &[u32],
    spec: &CandidateSpec,
    deadline: &Deadline,
) -> LabResult<RowData> {
    deadline.check("entropy probe")?;
    let window = spec.window.unwrap_or_else(|| {
        let from_log = ((n as f64).ln().powi(2)).floor() as u32;
        from_log.max(16)
    });
    let offset = spec.offset;
    let starts = vec![
        n / 4,
        n / 2,
        (n as i64 - window as i64 - offset as i64 - 1).max(3) as u32,
    ];
    let mut sorted_starts = starts.clone();
    sorted_starts.sort_unstable();
    let mut prime_counts = [0.0f64; 4];
    let mut global_counts = [0.0f64; 4];
    let mut rough_counts = vec![[0.0f64; 4]; zs.len()];
    let mut effective_windows: Vec<Json> = Vec::new();
    let mut last_end: u32 = 0;
    let mut ticks: usize = 0;

    for start in sorted_starts {
        let begin = 3u32.max(start).max(last_end);
        let end = n.saturating_sub(offset).min(start.saturating_add(window));
        if begin >= end {
            continue;
        }
        effective_windows.push(Json::Array(vec![
            Json::Int(begin as i64),
            Json::Int(end as i64),
        ]));
        last_end = end;
        for k in begin..end {
            if k % 2 == 0 {
                continue;
            }
            ticks += 1;
            if ticks & 0x0fff == 0 {
                deadline.check("entropy probe")?;
            }
            let pattern = ((tables.lambda_at(k + 1) == 1) as usize) * 2
                + ((tables.lambda_at(k + offset) == 1) as usize);
            let p_fac = tables.smallest_prime_factor(k);
            if tables.is_prime(k) {
                prime_counts[pattern] += (k as f64).ln();
            } else if tables.lambda_at(k) == 1 {
                global_counts[pattern] += 2.0;
                for (index, z) in zs.iter().enumerate() {
                    if p_fac > (*z).max(2) {
                        rough_counts[index][pattern] += 2.0;
                    }
                }
            }
        }
    }

    let (prime_mean, prime_mass) = mutual_information(&prime_counts);
    let (global_mean, global_mass) = mutual_information(&global_counts);
    let rough_pairs: Vec<(Option<f64>, f64)> =
        rough_counts.iter().map(mutual_information).collect();
    let detail = Json::object(vec![
        ("window", Json::Int(window as i64)),
        ("offset", Json::Int(offset as i64)),
        (
            "window_starts",
            Json::Array(
                starts
                    .iter()
                    .map(|value| Json::Int(*value as i64))
                    .collect(),
            ),
        ),
        ("effective_windows", Json::Array(effective_windows)),
        (
            "metric",
            Json::String(
                "empirical mutual information in bits of lambda(k+1),lambda(k+offset)".to_string(),
            ),
        ),
    ]);
    Ok(build_row(
        n,
        deltas,
        zs,
        prime_mean,
        prime_mass,
        global_mean,
        global_mass,
        rough_pairs,
        detail,
        Vec::new(),
    ))
}

fn trend_for(rows: &[RowData], key: &str) -> Option<f64> {
    let mut points: Vec<(f64, f64)> = Vec::new();
    for row in rows {
        let Some((_, control)) = row.rough.iter().find(|(candidate, _)| candidate == key) else {
            continue;
        };
        if let Some(difference) = control.difference {
            if difference != 0.0 {
                let x = (row.n as f64).ln().ln();
                let y = difference.abs().ln();
                points.push((x, y));
            }
        }
    }
    if points.len() < 2 {
        return None;
    }
    let count = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| *x).sum::<f64>() / count;
    let mean_y = points.iter().map(|(_, y)| *y).sum::<f64>() / count;
    let denominator: f64 = points.iter().map(|(x, _)| (x - mean_x).powi(2)).sum();
    if denominator == 0.0 {
        None
    } else {
        Some(
            points
                .iter()
                .map(|(x, y)| (x - mean_x) * (y - mean_y))
                .sum::<f64>()
                / denominator,
        )
    }
}

fn decade_of(n: u32) -> u32 {
    let mut decade = 0u32;
    let mut bound = 10u64;
    while bound <= n as u64 {
        decade += 1;
        bound *= 10;
    }
    decade
}

/// The deliberately conservative finite-data triage from #712.
pub fn triage_verdict(
    rows: &[RowData],
    deltas: &[f64],
    trends: &BTreeMap<String, Option<f64>>,
) -> &'static str {
    let has_baseline = deltas.contains(&0.15) && deltas.contains(&0.25);
    if !has_baseline {
        return "negative_finding";
    }
    let mut by_decade: BTreeMap<u32, &RowData> = BTreeMap::new();
    for row in rows {
        by_decade.insert(decade_of(row.n), row);
    }
    if by_decade.len() < 3 {
        return "negative_finding";
    }
    let selected: Vec<&RowData> = by_decade.values().rev().take(3).rev().copied().collect();
    for delta in deltas {
        let key = format_delta(*delta);
        let slope = trends.get(&key).copied().flatten();
        if slope.is_none() || slope.is_some_and(|value| value <= -0.1) {
            return "negative_finding";
        }
        let mut tail = Vec::with_capacity(selected.len());
        for row in &selected {
            let Some((_, control)) = row.rough.iter().find(|(candidate, _)| *candidate == key)
            else {
                return "negative_finding";
            };
            let prime_count_floor = row.prime_mass / (row.n as f64).ln();
            let rough_count = control.mass / 2.0;
            if prime_count_floor < 100.0 || rough_count < 100.0 {
                return "negative_finding";
            }
            let Some(difference) = control.difference else {
                return "negative_finding";
            };
            let threshold = 5.0 * (1.0 / prime_count_floor + 1.0 / rough_count).sqrt();
            if difference.abs() <= threshold {
                return "negative_finding";
            }
            tail.push(difference > 0.0);
        }
        let mut signs = BTreeSet::new();
        for positive in tail {
            signs.insert(positive);
        }
        if signs.len() != 1 {
            return "negative_finding";
        }
    }
    "candidate_positive"
}

fn build_groups_json(rows: &[RowData]) -> Json {
    let mut groups: Vec<(String, Json)> = Vec::new();
    for residue in [0u32, 2, 4] {
        let samples: Vec<f64> = rows
            .iter()
            .filter(|row| row.n % 6 == residue)
            .filter_map(|row| row.prime_mean)
            .collect();
        if samples.is_empty() {
            continue;
        }
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        let variance = samples
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / samples.len() as f64;
        groups.push((
            residue.to_string(),
            Json::object(vec![
                ("count", Json::Int(samples.len() as i64)),
                ("mean", Json::Float(mean)),
                ("variance", Json::Float(variance)),
            ]),
        ));
    }
    Json::Object(groups)
}

/// Run one validated candidate with the standard engine-source digest.
pub fn run_probe(
    spec: &CandidateSpec,
    max_n: u32,
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<Json> {
    run_probe_with_source(spec, max_n, split, &engine_source_sha256(), deadline)
}

/// Run one validated candidate with an explicit source digest.
pub fn run_probe_with_source(
    spec: &CandidateSpec,
    max_n: u32,
    split: DataSplit,
    source_sha256: &str,
    deadline: &Deadline,
) -> LabResult<Json> {
    validate_sha256_hex("source_sha256", source_sha256)?;
    validate_sha256_hex("config_sha256", &spec.config_sha256)?;
    let sieve_limit = validate_probe_bounds(spec, max_n)?;
    deadline.check("probe setup")?;
    let tables = Tables::build(sieve_limit, deadline)?;

    let mut rows = Vec::with_capacity(spec.even_n.len());
    for n in &spec.even_n {
        let zs: Vec<u32> = spec
            .roughness_exp
            .iter()
            .map(|delta| z_threshold(*n, *delta))
            .collect();
        let row = match spec.probe_type {
            ProbeType::ReflectionMobius => {
                probe_reflection(&tables, *n, &spec.roughness_exp, &zs, spec, deadline)?
            }
            ProbeType::BilinearType2 => {
                probe_bilinear(&tables, *n, &spec.roughness_exp, &zs, spec, deadline)?
            }
            ProbeType::ShortIntervalEntropy => {
                probe_entropy(&tables, *n, &spec.roughness_exp, &zs, spec, deadline)?
            }
        };
        rows.push(row);
    }

    let mut trends: BTreeMap<String, Option<f64>> = BTreeMap::new();
    for delta in &spec.roughness_exp {
        let key = format_delta(*delta);
        let slope = trend_for(&rows, &key);
        trends.insert(key, slope);
    }
    let verdict = triage_verdict(&rows, &spec.roughness_exp, &trends);
    let groups = if spec.probe_type == ProbeType::ReflectionMobius {
        build_groups_json(&rows)
    } else {
        Json::Object(Vec::new())
    };
    let all_preconditions = rows
        .iter()
        .all(|row| row.control_precondition_match.matched());

    let report = Json::object(vec![
        ("schema_version", Json::Int(2)),
        ("candidate_id", Json::String(spec.id.clone())),
        ("candidate_sha256", Json::String(spec.config_sha256.clone())),
        ("config_sha256", Json::String(spec.config_sha256.clone())),
        ("source_sha256", Json::String(source_sha256.to_string())),
        (
            "probe_type",
            Json::String(spec.probe_type.as_str().to_string()),
        ),
        ("rough_control_verdict", Json::String(verdict.to_string())),
        ("proof_status", Json::String("numerical".to_string())),
        ("split", Json::String(split.as_str().to_string())),
        ("target_task", Json::String(spec.target_task.clone())),
        ("target_node", Json::String(spec.target_node.clone())),
        ("statement", Json::String(spec.statement.clone())),
        ("deduction", Json::String(spec.deduction.clone())),
        (
            "required_saving",
            Json::String(spec.required_saving.clone()),
        ),
        (
            "missing_inputs",
            Json::Array(
                spec.missing_inputs
                    .iter()
                    .map(|item| Json::String(item.clone()))
                    .collect(),
            ),
        ),
        (
            "roughness_exp",
            Json::Array(
                spec.roughness_exp
                    .iter()
                    .map(|delta| Json::Float(*delta))
                    .collect(),
            ),
        ),
        (
            "trend_loglog_slope",
            Json::Object(
                trends
                    .iter()
                    .map(|(key, value)| (key.clone(), opt_float(*value)))
                    .collect(),
            ),
        ),
        (
            "rows",
            Json::Array(rows.iter().map(RowData::to_json).collect()),
        ),
        ("residue_mod_6_groups", groups),
        ("scoring_rule", Json::String(SCORING_RULE.to_string())),
        ("control_precondition_match", Json::Bool(all_preconditions)),
    ]);
    let mut report = report;
    let digest = report_sha256(&report)?;
    report.set("report_sha256", Json::String(digest));
    Ok(report)
}

/// Convenience wrapper loading and running a candidate file.
pub fn run_candidate_file(
    path: &Path,
    max_n: u32,
    split: DataSplit,
    deadline: &Deadline,
) -> LabResult<Json> {
    let spec = load_candidate_file(path)?;
    run_probe(&spec, max_n, split, deadline)
}

fn report_string<'a>(report: &'a Json, key: &str) -> LabResult<&'a str> {
    report
        .get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| LabError::Invalid(format!("report missing string field {key}")))
}

fn clean_relative_report_path(path: &Path) -> LabResult<String> {
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LabError::Invalid(
            "report_path must be relative to the repository".into(),
        ));
    }
    let rendered = path.to_string_lossy().replace('\\', "/");
    validate_catalog_text(&rendered, "report_path", 1024)?;
    Ok(rendered)
}

/// Build a Host-searchable `kind: "research"` catalog entry from a probe report.
pub fn build_research_entry(report: &Json, report_path: Option<&Path>) -> LabResult<Json> {
    let id = report_string(report, "candidate_id")?;
    validate_candidate_id(id)?;
    let summary = report_string(report, "statement")?;
    validate_catalog_text(summary, "summary", 4096)?;
    let report_digest = report_string(report, "report_sha256")?;
    validate_sha256_hex("report_sha256", report_digest)?;
    let config_digest = report
        .get("config_sha256")
        .and_then(Json::as_str)
        .or_else(|| report.get("candidate_sha256").and_then(Json::as_str))
        .ok_or_else(|| LabError::Invalid("report missing config_sha256".into()))?;
    validate_sha256_hex("config_sha256", config_digest)?;
    let missing_inputs = report
        .get("missing_inputs")
        .and_then(Json::as_array)
        .ok_or_else(|| LabError::Invalid("report missing missing_inputs".into()))?
        .to_vec();
    let mut entry = Json::object(vec![
        ("kind", Json::String("research".to_string())),
        ("id", Json::String(id.to_string())),
        (
            "title",
            Json::String("Prime vs Liouville parity-control diagnostic for Goldbach".to_string()),
        ),
        ("summary", Json::String(summary.to_string())),
        ("status", Json::String("numerical".to_string())),
        (
            "target_task",
            Json::String(report_string(report, "target_task")?.to_string()),
        ),
        (
            "target_node",
            Json::String(report_string(report, "target_node")?.to_string()),
        ),
        (
            "deduction",
            Json::String(report_string(report, "deduction")?.to_string()),
        ),
        (
            "required_saving",
            Json::String(report_string(report, "required_saving")?.to_string()),
        ),
        ("missing_inputs", Json::Array(missing_inputs)),
        ("report_sha256", Json::String(report_digest.to_string())),
        ("config_sha256", Json::String(config_digest.to_string())),
        (
            "tags",
            Json::Array(
                ["goldbach", "parity", "blue-linnik", "signed-correlation"]
                    .iter()
                    .map(|tag| Json::String((*tag).to_string()))
                    .collect(),
            ),
        ),
    ]);
    if let Some(probe_type) = report.get("probe_type").and_then(Json::as_str) {
        entry.set("probe_type", Json::String(probe_type.to_string()));
    }
    if let Some(verdict) = report.get("rough_control_verdict").and_then(Json::as_str) {
        entry.set("rough_control_verdict", Json::String(verdict.to_string()));
    }
    if let Some(path) = report_path {
        entry.set(
            "report_path",
            Json::String(clean_relative_report_path(path)?),
        );
    }
    Ok(entry)
}

fn reference_kit_entry(signature: &str) -> Json {
    Json::object(vec![
        ("kind", Json::String("kit".to_string())),
        ("id", Json::String(REFERENCE_KIT_ID.to_string())),
        ("stage", Json::String("finite_variance".to_string())),
        (
            "source_kind",
            Json::String("lean_checked_snapshot".to_string()),
        ),
        (
            "summary",
            Json::String(
                "Lean-checked finite variance reduction recorded in the Blue Linnik \
                 node snapshot; reference-only until its source module is indexed and \
                 importable."
                    .to_string(),
            ),
        ),
        (
            "symbols",
            Json::Array(vec![Json::String(
                "short2_finite_variance_transfer".to_string(),
            )]),
        ),
        (
            "checked_signature",
            Json::String(signature.trim().to_string()),
        ),
        (
            "references",
            Json::Array(vec![Json::String(
                "L-goldbach-blue-linnik-short-two-power-variance / \
                 short2_finite_variance_transfer / node version 1"
                    .to_string(),
            )]),
        ),
    ])
}

/// Assemble a pinned toolkit catalog payload containing research references.
pub fn batch_catalog_payload(
    reports: &[(&Json, Option<&Path>)],
    revision: Option<&str>,
    lean_toolchain: Option<&str>,
    mathlib_rev: Option<&str>,
    reference_signature: Option<&str>,
) -> LabResult<Json> {
    validate_catalog_pins(revision, lean_toolchain, mathlib_rev)?;
    let revision = revision.unwrap_or_default();
    let lean_toolchain = lean_toolchain.unwrap_or_default();
    let mut entries = Vec::with_capacity(reports.len() + 1);
    let mut seen_ids = BTreeSet::from([REFERENCE_KIT_ID.to_string()]);
    for (report, report_path) in reports {
        let entry = build_research_entry(report, *report_path)?;
        let id = entry
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        if !seen_ids.insert(id.clone()) {
            return Err(LabError::Invalid(format!(
                "duplicate candidate_id in batch catalog: {id}"
            )));
        }
        entries.push(entry);
    }
    if let Some(signature) = reference_signature {
        entries.push(reference_kit_entry(signature));
    }
    Ok(Json::object(vec![
        ("schema_version", Json::Int(1)),
        ("revision", Json::String(revision.to_string())),
        (
            "source_repo",
            Json::String("https://github.com/ProofMesh-org/ProofMesh".to_string()),
        ),
        ("lean_toolchain", Json::String(lean_toolchain.to_string())),
        (
            "mathlib_rev",
            match mathlib_rev {
                Some(value) => Json::String(value.to_string()),
                None => Json::Null,
            },
        ),
        ("entries", Json::Array(entries)),
    ]))
}

/// Embedded engine source text used by provenance tests.
pub fn engine_source_text() -> &'static str {
    ENGINE_SOURCE_TEXT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::{assess_report, CalibrationOutcome};
    use crate::json::Json;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
    }

    fn fixture_spec(name: &str) -> CandidateSpec {
        let text = fixture(name);
        load_candidate_bytes(text.as_bytes()).unwrap()
    }

    fn close(left: Option<f64>, right: Option<f64>) -> bool {
        match (left, right) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let diff = (a - b).abs();
                diff <= 1e-9 || diff <= 1e-12 * a.abs().max(b.abs())
            }
            _ => false,
        }
    }

    fn assert_report_close(actual: &Json, expected: &Json) {
        for key in [
            "schema_version",
            "candidate_id",
            "candidate_sha256",
            "probe_type",
            "rough_control_verdict",
            "proof_status",
            "target_task",
            "target_node",
            "statement",
            "deduction",
            "required_saving",
            "missing_inputs",
            "roughness_exp",
            "scoring_rule",
        ] {
            assert_eq!(actual.get(key), expected.get(key), "field {key}");
        }
        let actual_rows = actual.get("rows").unwrap().as_array().unwrap();
        let expected_rows = expected.get("rows").unwrap().as_array().unwrap();
        assert_eq!(actual_rows.len(), expected_rows.len());
        for (row, expected_row) in actual_rows.iter().zip(expected_rows) {
            assert_eq!(row.get("N"), expected_row.get("N"));
            for key in [
                "prime_mean",
                "prime_mass",
                "global_nu_plus_mean",
                "global_nu_plus_mass",
            ] {
                assert!(
                    close(
                        row.get(key).and_then(Json::as_f64),
                        expected_row.get(key).and_then(Json::as_f64)
                    ),
                    "row field {key}: {:?} vs {:?}",
                    row.get(key),
                    expected_row.get(key)
                );
            }
            let actual_rough = row.get("rough_controls").unwrap();
            let expected_rough = expected_row.get("rough_controls").unwrap();
            for delta in ["0.15", "0.25"] {
                let left = actual_rough.get(delta).unwrap();
                let right = expected_rough.get(delta).unwrap();
                assert_eq!(left.get("z"), right.get("z"), "z for {delta}");
                for key in ["mean", "mass", "difference"] {
                    assert!(
                        close(
                            left.get(key).and_then(Json::as_f64),
                            right.get(key).and_then(Json::as_f64)
                        ),
                        "rough {delta}.{key}: {:?} vs {:?}",
                        left.get(key),
                        right.get(key)
                    );
                }
            }
        }
        let actual_trends = actual.get("trend_loglog_slope").unwrap();
        let expected_trends = expected.get("trend_loglog_slope").unwrap();
        for delta in ["0.15", "0.25"] {
            assert!(close(
                actual_trends.get(delta).and_then(Json::as_f64),
                expected_trends.get(delta).and_then(Json::as_f64)
            ));
        }
    }

    #[test]
    fn three_v02_probes_match_python_fixture_reports() {
        for name in [
            "reflection_mobius",
            "bilinear_type2",
            "short_interval_entropy",
        ] {
            let config = fixture(&format!("{name}.v02.json"));
            let report_fixture = Json::parse(&fixture(&format!("{name}.v02.report.json"))).unwrap();
            let spec = load_candidate_bytes(config.as_bytes()).unwrap();
            let report = run_probe(
                &spec,
                MAX_SUPPORTED_N,
                DataSplit::Explore,
                &Deadline::none(),
            )
            .unwrap();
            assert_eq!(
                report.get("report_sha256").unwrap().as_str().unwrap().len(),
                64
            );
            assert_eq!(report.get("config_sha256"), report.get("candidate_sha256"));
            assert_eq!(
                report.get("source_sha256").unwrap().as_str().unwrap().len(),
                64
            );
            assert_eq!(
                report
                    .get("control_precondition_match")
                    .and_then(Json::as_bool),
                Some(true)
            );
            assert_eq!(
                report.get("rough_control_verdict").unwrap().as_str(),
                Some("negative_finding")
            );
            assert_eq!(
                spec.config_sha256,
                report_fixture
                    .get("candidate_sha256")
                    .unwrap()
                    .as_str()
                    .unwrap()
            );
            assert_report_close(&report, &report_fixture);
            if name == "reflection_mobius" {
                let rows = report.get("rows").unwrap().as_array().unwrap();
                let controls = rows[0].get("character_controls").unwrap();
                for modulus in ["chi3", "chi4", "chi5", "chi8"] {
                    assert!(controls.get(modulus).is_some());
                }
                assert!(report
                    .get("residue_mod_6_groups")
                    .unwrap()
                    .get("0")
                    .is_some());
            }
            if name == "bilinear_type2" {
                let rows = report.get("rows").unwrap().as_array().unwrap();
                let last_detail = rows.last().unwrap().get("detail").unwrap();
                assert!(
                    last_detail
                        .get("pair_count")
                        .and_then(Json::as_i64)
                        .unwrap()
                        > 0
                );
                assert!(
                    last_detail
                        .get("distinct_r_count")
                        .and_then(Json::as_i64)
                        .unwrap()
                        <= last_detail
                            .get("pair_count")
                            .and_then(Json::as_i64)
                            .unwrap()
                );
            }
        }
    }

    #[test]
    fn deadlined_probe_errors_before_hot_loops() {
        let spec = fixture_spec("reflection_mobius.v02.json");
        let err = run_probe(
            &spec,
            MAX_SUPPORTED_N,
            DataSplit::Explore,
            &Deadline::from_secs(0),
        )
        .unwrap_err();
        assert!(matches!(err, LabError::Timeout(_)));

        let config = fixture("reflection_mobius.v02.json");
        let value = Json::parse(&config).unwrap();
        let mut with_shift = value.clone();
        with_shift.set("shift", Json::Int(10_i64));
        let spec2 = candidate_from_json(&with_shift, "a".repeat(64)).unwrap();
        assert!(validate_probe_bounds(&spec2, 1_000_000).is_err());

        let mut bad_shift = value.clone();
        bad_shift.set("shift", Json::String("bad".into()));
        assert!(candidate_from_json(&bad_shift, "a".repeat(64)).is_err());

        let mut cross_probe = value.clone();
        cross_probe.set("probe_type", Json::String("bilinear_type2".into()));
        cross_probe.set("shift", Json::Int(0));
        assert!(candidate_from_json(&cross_probe, "a".repeat(64)).is_err());

        let mut bad_exp = value.clone();
        bad_exp.set("probe_type", Json::String("bilinear_type2".into()));
        bad_exp.set("m_exp", Json::String("0.35".into()));
        assert!(candidate_from_json(&bad_exp, "a".repeat(64)).is_err());

        let mut large_id = value;
        large_id.set("id", Json::String("bad id with spaces!".into()));
        assert!(candidate_from_json(&large_id, "a".repeat(64)).is_err());
    }

    #[test]
    fn small_factor_false_discriminator_is_parity_blind() {
        let original = fixture("reflection_mobius.v02.json");
        let mut value = Json::parse(&original).unwrap();
        value.set("statistic", Json::String("small_factor".into()));
        value.set("small_prime_cutoff", Json::Int(5));
        let spec = candidate_from_json(&value, "a".repeat(64)).unwrap();
        let report = run_probe(
            &spec,
            MAX_SUPPORTED_N,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        assert_eq!(
            report.get("rough_control_verdict").and_then(Json::as_str),
            Some("negative_finding")
        );
        assert_eq!(
            assess_report(&spec, &report),
            CalibrationOutcome::ParityBlind
        );
        for row in report.get("rows").unwrap().as_array().unwrap() {
            let prime_mean = row.get("prime_mean").unwrap().as_f64().unwrap();
            assert!((prime_mean + 1.0).abs() < 0.01);
            let rough = row.get("rough_controls").unwrap().get("0.25").unwrap();
            assert!((rough.get("mean").unwrap().as_f64().unwrap() + 1.0).abs() < 1e-9);
            let global = row.get("global_nu_plus_mean").unwrap().as_f64().unwrap();
            assert!(global - prime_mean > 0.1);
        }
    }

    #[test]
    fn degenerate_roughness_and_clustered_scales_stay_negative() {
        let original = fixture("reflection_mobius.v02.json");
        let mut value = Json::parse(&original).unwrap();
        value.set(
            "even_n",
            Json::Array(vec![
                Json::Int(100_000),
                Json::Int(200_000),
                Json::Int(500_000),
                Json::Int(1_000_000),
            ]),
        );
        value.set("roughness_exp", Json::Array(vec![Json::Float(0.01)]));
        value.set("statistic", Json::String("small_factor".into()));
        value.set("small_prime_cutoff", Json::Int(3));
        let spec = candidate_from_json(&value, "a".repeat(64)).unwrap();
        let report = run_probe(
            &spec,
            MAX_SUPPORTED_N,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        assert_eq!(
            report.get("rough_control_verdict").and_then(Json::as_str),
            Some("negative_finding")
        );

        let mut clustered = Json::parse(&original).unwrap();
        clustered.set(
            "even_n",
            Json::Array(vec![
                Json::Int(500_000),
                Json::Int(500_002),
                Json::Int(500_004),
                Json::Int(500_006),
            ]),
        );
        clustered.set("statistic", Json::String("small_factor".into()));
        clustered.set("small_prime_cutoff", Json::Int(50));
        let spec = candidate_from_json(&clustered, "a".repeat(64)).unwrap();
        let report = run_probe(
            &spec,
            MAX_SUPPORTED_N,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        assert_eq!(
            report.get("rough_control_verdict").and_then(Json::as_str),
            Some("negative_finding")
        );
    }

    #[test]
    fn catalog_entries_keep_isolation_and_digest_separation() {
        for name in [
            "reflection_mobius",
            "bilinear_type2",
            "short_interval_entropy",
        ] {
            let spec = fixture_spec(&format!("{name}.v02.json"));
            let report = run_probe(
                &spec,
                MAX_SUPPORTED_N,
                DataSplit::Explore,
                &Deadline::none(),
            )
            .unwrap();
            let catalog = batch_catalog_payload(
                &[(&report, None)],
                Some(&"a".repeat(40)),
                Some("leanprover/lean4:v4.36.0"),
                None,
                Some("Finset signature"),
            )
            .unwrap();
            let entries = catalog.get("entries").unwrap().as_array().unwrap();
            assert_eq!(entries.len(), 2);
            let entry = &entries[0];
            assert_eq!(entry.get("kind").and_then(Json::as_str), Some("research"));
            assert_eq!(entry.get("probe_type").and_then(Json::as_str), Some(name));
            assert_eq!(
                entry.get("config_sha256").and_then(Json::as_str),
                report.get("config_sha256").and_then(Json::as_str)
            );
            assert!(entry.get("reuse_mode").is_none());
            assert!(entry.get("source_sha256").is_none());
            assert!(entry.get("import").is_none());
            assert!(
                entry
                    .get("report_sha256")
                    .and_then(Json::as_str)
                    .unwrap()
                    .len()
                    == 64
            );
            let reference = &entries[1];
            assert_eq!(reference.get("kind").and_then(Json::as_str), Some("kit"));
            assert!(reference.get("import").is_none());
        }
    }

    #[test]
    fn catalog_rejects_duplicate_ids_and_bad_pins() {
        let spec = fixture_spec("reflection_mobius.v02.json");
        let report = run_probe(
            &spec,
            MAX_SUPPORTED_N,
            DataSplit::Explore,
            &Deadline::none(),
        )
        .unwrap();
        let err = batch_catalog_payload(
            &[(&report, None), (&report, None)],
            Some(&"a".repeat(40)),
            Some("leanprover/lean4:v4.36.0"),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, LabError::Invalid(_)));
        assert!(batch_catalog_payload(
            &[(&report, None)],
            Some(&"A".repeat(40)),
            Some("leanprover/lean4:v4.36.0"),
            None,
            None
        )
        .is_err());
    }

    #[test]
    fn path_safety_rejects_local_paths_in_candidate_text() {
        let original = fixture("reflection_mobius.v02.json");
        for statement in [
            "See (/etc/passwd)",
            "path=/etc/passwd",
            "See \\\\host\\share\\x",
            "See /etc/passwd",
        ] {
            let mut value = Json::parse(&original).unwrap();
            value.set("statement", Json::String(statement.into()));
            assert!(candidate_from_json(&value, "a".repeat(64)).is_err());
        }
    }

    #[test]
    fn entropy_windows_do_not_double_count() {
        let tables = Tables::build(10_000, &Deadline::none()).unwrap();
        let spec = fixture_spec("short_interval_entropy.v02.json");
        let row = probe_entropy(
            &tables,
            10_000,
            &spec.roughness_exp,
            &[3, 10],
            &spec,
            &Deadline::none(),
        )
        .unwrap();
        let windows = row
            .detail
            .get("effective_windows")
            .unwrap()
            .as_array()
            .unwrap();
        let intervals: Vec<(i64, i64)> = windows
            .iter()
            .map(|item| {
                let pair = item.as_array().unwrap();
                (pair[0].as_i64().unwrap(), pair[1].as_i64().unwrap())
            })
            .collect();
        assert!(intervals.windows(2).all(|pair| pair[0].1 <= pair[1].0));
        assert!(intervals.iter().map(|(a, b)| b - a).sum::<i64>() <= 10_000);
        let row_small = probe_entropy(
            &tables,
            1_000,
            &spec.roughness_exp,
            &[3, 10],
            &spec,
            &Deadline::none(),
        )
        .unwrap();
        let first = row_small
            .detail
            .get("effective_windows")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_array()
            .unwrap()[0]
            .as_i64()
            .unwrap();
        assert_eq!(first, 3);
    }
}
