//! Gap-driven Experiment D campaign for #725 Round 6 (R6-4).
//!
//! `run-gap-campaign` reads a `gap_spec.json` (high-frequency no-GRH
//! techniques from the success-case side + the precise E6 target gap),
//! deterministically generates a cross-family candidate pool, runs the shared
//! `pm-barrier-ledger` pre-flight and the five-class anti-cheat prechecks,
//! enforces `modulus_support_symmetry` (excluding the mod-5 character-support
//! artifact that Experiment C exposed, while keeping the corrected/aligned
//! character candidates), and then executes the real two-stage experiment:
//!
//! * **Stage 1 (search)**: every deduplicated candidate is evaluated by the
//!   public `pm-parity-lab` bridge at the mod-6 full-coverage search set
//!   `N in {10000, 10002, 10004, 100000, 100002, 100004}`;
//! * **freeze**: a Top-K manifest (default 15 slots: champion, runner-up,
//!   cross-family representatives, rank fills and one parity-blind small-prime
//!   decoy) is frozen with the candidate `config_sha256` digests *before* any
//!   holdout row exists;
//! * **Stage 2 (blind holdout)**: the frozen Top-K is evaluated on
//!   `N in {5e6, 5e6+2, 5e6+4, 1e7, 1e7+2, 1e7+4}` with the normal and
//!   Liouville-reversal rows, followed by the champion's single large-scale
//!   check at `N = 5e7`.
//!
//! Durability and resource accounting:
//!
//! * every committed result is written atomically (temporary sibling + fsync +
//!   rename); `gap_checkpoint.json` is a self-verifying envelope (canonical
//!   SHA-256 of its payload) advanced only after the corresponding result
//!   files are durable, and the committed prefix is chained by SHA-256 so a
//!   tampered or truncated state fails closed;
//! * `resume` (a second `run-gap-campaign` invocation on the same state
//!   directory, or a later invocation after a real process kill) loads the
//!   committed prefix, verifies the chain and never recomputes a completed
//!   candidate or holdout slot;
//! * wall-clock time and the process peak working set are recorded separately
//!   for the search stage and the holdout stage (each stage can run in its own
//!   invocation so the two peak-memory numbers are independent process peaks),
//!   and the raw report, canonical report, row JSONL, hash manifest and
//!   Markdown tables are written deterministically under the requested prefix.
//!
//! This module only consumes the public APIs of `pm-parity-lab` and the shared
//! `pm-barrier-ledger`; it does not modify either crate and never promotes,
//! approves, merges or self-certifies any research candidate.

use crate::engine::lab_json_to_value;
use crate::fsio::{
    append_jsonl, atomic_write, canonical_json, canonical_sha256, normalize_crlf, now_unix_ms,
    sha256_hex,
};
use crate::memory::memory_sample;
use crate::state::{seal_checkpoint, verify_checkpoint_envelope};
use crate::DaemonError;
use pm_barrier_ledger::{
    check_route_barriers_default, default_failure_ledger, ledger_snapshot_sha256, RouteBarrierQuery,
};
use pm_parity_lab::anti_cheat::{CheatClass, ANTI_CHEAT_VERSION};
use pm_parity_lab::json::Json as LabJson;
use pm_parity_lab::probe_bridge::{
    BilinearAlpha, BilinearBeta, CandidateRow, ControlProfile, Kernel, NumericCandidateSpec,
    ReflectionKernel, WeightProfile, EXPERIMENT_C_ENGINE_VERSION,
};
use pm_parity_lab::sieve::{Deadline, Tables};
use pm_parity_lab::DataSplit;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const GAP_CAMPAIGN_VERSION: &str = "1.0.0";
pub const GAP_SCHEMA: &str = "pm-parity-daemon-gap-spec";
pub const GAP_SCHEMA_VERSION: u32 = 1;
pub const EXPERIMENT_D_SCHEMA: &str = "pm-parity-daemon-experiment-d";
pub const EXPERIMENT_D_EXPERIMENT: &str = "D_gap_driven_cross_family_campaign";
pub const EXPERIMENT_D_ENGINE_VERSION: &str = "1.0.0";
pub const GAP_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// The six technique families Experiment D must cover.
pub const REQUIRED_FAMILIES: [&str; 6] = [
    "reflected_bilinear",
    "heath_brown_order_truncation",
    "harman_weight_functions",
    "short_shift_two_power_variance",
    "trilinear_slices",
    "divisor_stratification",
];

pub const DECOY_FAMILY: &str = "small_prime_pseudo";

/// Frozen selection rule of Experiment D (written before any holdout row).
pub const SELECTION_RULE_D: &str = "frozen before holdout: one slot of Top-K is reserved for the best small-prime (parity-blind) decoy; among eligible non-parity-blind candidates (passing all five anti-cheat prechecks, modulus_support_symmetry on every search row, the endpoint-stripped guard and nonzero support on all six search rows) rank-1 is champion and rank-2 is runner-up; the best eligible candidate from every family in gap_spec order not yet represented is added as a cross-family representative; the remaining eligible slots are filled by search rank; the decoy is appended last; every selected config_sha256 is frozen in gap_checkpoint.json (frozen_before_holdout=true, holdout_used_for_tuning=false) before any holdout table exists";

/// Holdout verdict rule of Experiment D.
pub const HOLDOUT_VERDICT_RULE_D: &str = "candidate_positive iff the slot is not parity-blind, every one of the six frozen holdout rows clears the threshold, its endpoint-stripped difference is positive, its Liouville-reversed difference is negative and support is nonzero; the parity-blind decoy is always reported as parity_blind; otherwise no_holdout_improvement when the holdout mean difference is <= 0 or <= the frozen search mean difference, else negative_finding; large_scale_confirmed additionally requires the champion's single large-N row to pass the same controls";

/// Threshold rule inherited from the public bridge (Experiments A-C).
pub const THRESHOLD_RULE_D: &str = "row threshold = 5*sqrt(1/candidate_atom_count + 1/control_atom_count), where zero-weight atoms are excluded from counts and masses; normalized_advantage = signed_difference/threshold; pass = signed_difference > threshold; means are 0.0 when mass is zero with support_nonzero=false";

/// Rule enforced for character-reflection candidates.
pub const MODULUS_SUPPORT_SYMMETRY_RULE: &str = "for a reflection kernel with odd character modulus q (3, 5) the candidate weight must be supported on primes (only the single prime atom k=q is a q-multiple, O(1)) and the rough control must satisfy z(N) = floor(N^delta) >= q on every sample N so both supports exclude q-multiples and are equidistributed over the same reduced residue classes mod q; the common residue bias then cancels in candidate_mean - control_mean. Asymmetric character samples (for example OddUnit / LiouvilleComposite + Rough* with z < q, which produced Experiment C's +/-0.25 mod-5 artifact) are excluded before scoring. For even moduli q in {4, 8}, every supported odd k and every reflected odd r = N + shift - k is coprime to q (even shift, N even), so the character is never zero on the common support and the gate passes; an odd shift is rejected";

pub const RESOURCE_ACCOUNTING_RULE: &str = "wall_ms is the real monotonic elapsed time of the invocation(s) that ran the stage (stage 1: from invocation start through search completion and freeze; stage 2: holdout rows, champion large-N check and report assembly, excluding only the final artifact write). peak_memory_mb is the process peak working set (GetProcessMemoryInfo PeakWorkingSetSize on Windows, VmHWM on Linux) sampled when the stage completes; the reported run executes Stage 1 and Stage 2 in separate invocations so the peaks are independent process peaks rather than a light daemon smoke-test figure. search_peak_memory_mb is the search invocation peak (including loading the committed results and freezing the candidate manifest). holdout_rows_peak_memory_mb is sampled after the 15x6 holdout rows and before the large-N sieve is built. holdout_peak_memory_mb is the holdout evaluation peak through the champion large-N check (including the N=5e7 sieve table) and before report serialization; the full holdout invocation peak including report serialization is reported as stage_peak_memory_mb in the CLI outcome and as stage2_peak_memory_mb in the checkpoint, and includes the 21 MB raw / 13.5 MB canonical report buffers";

const SEARCH_CHAIN_DOMAIN: &[u8] = b"pm-parity-daemon-experiment-d-search-chain-v1\n";
const HOLDOUT_CHAIN_DOMAIN: &[u8] = b"pm-parity-daemon-experiment-d-holdout-chain-v1\n";

fn error(message: impl Into<String>) -> DaemonError {
    DaemonError::new(message)
}

// ---------------------------------------------------------------------------
// Gap specification (read from gap_spec.json).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GapSpec {
    pub schema: String,
    pub schema_version: u32,
    pub campaign_id: String,
    pub seed: u64,
    #[serde(default = "default_artifact_prefix")]
    pub artifact_prefix: String,
    #[serde(default)]
    pub derived_from: Value,
    #[serde(default)]
    pub e6_target_gap: Value,
    #[serde(default)]
    pub high_frequency_no_grh_techniques: Vec<Value>,
    pub experiment: GapExperimentSpec,
    pub families: Vec<GapFamilySpec>,
    #[serde(default)]
    pub decoys: Option<GapDecoySpec>,
    #[serde(default)]
    pub prechecks: Option<GapPrecheckSpec>,
}

fn default_artifact_prefix() -> String {
    "experiment_d".to_string()
}

fn default_checkpoint_batch() -> usize {
    8
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct GapExperimentSpec {
    pub search_n: Vec<u32>,
    pub holdout_n: Vec<u32>,
    pub large_scale_n: u32,
    pub top_k: usize,
    pub min_unique_candidates: usize,
    pub max_unique_candidates: usize,
    #[serde(default = "default_checkpoint_batch")]
    pub checkpoint_batch: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct GapTemplateSpec {
    pub weight: String,
    pub delta: [u32; 2],
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GapFamilySpec {
    pub family: String,
    #[serde(default)]
    pub technique_label: String,
    #[serde(default)]
    pub barrier_route: String,
    #[serde(default)]
    pub origin_operator_kind: String,
    /// "bilinear" or "reflection".
    pub kernel_kind: String,
    #[serde(default)]
    pub selectors: Vec<String>,
    #[serde(default)]
    pub fractions: Vec<[u32; 2]>,
    #[serde(default)]
    pub shifts: Vec<i32>,
    #[serde(default)]
    pub reflection_kernels: Vec<String>,
    pub templates: Vec<GapTemplateSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GapDecoySpec {
    #[serde(default)]
    pub technique_label: String,
    #[serde(default)]
    pub barrier_route: String,
    #[serde(default)]
    pub origin_operator_kind: String,
    pub cutoffs: Vec<u32>,
    pub templates: Vec<GapTemplateSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GapPrecheckSpec {
    #[serde(default)]
    pub barrier_ledger_entries_expected: Option<usize>,
    #[serde(default)]
    pub anti_cheat_classes: Vec<String>,
    #[serde(default)]
    pub enforce_modulus_support_symmetry: Option<bool>,
    #[serde(default)]
    pub exclude_mod5_character_artifact: Option<bool>,
    #[serde(default)]
    pub calibration_mode: Option<bool>,
    #[serde(default)]
    pub holdout_used_for_tuning: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GapResolvedConfig {
    pub campaign_id: String,
    pub seed: u64,
    pub artifact_prefix: String,
    pub gap_spec_sha256: String,
    pub search_n: Vec<u32>,
    pub holdout_n: Vec<u32>,
    pub large_scale_n: u32,
    pub top_k: usize,
    pub min_unique_candidates: usize,
    pub max_unique_candidates: usize,
    pub checkpoint_batch: usize,
}

impl GapResolvedConfig {
    fn from_spec(
        spec: &GapSpec,
        seed: u64,
        artifact_prefix: String,
        gap_spec_sha256: String,
    ) -> Result<Self, DaemonError> {
        Ok(Self {
            campaign_id: spec.campaign_id.clone(),
            seed,
            artifact_prefix,
            gap_spec_sha256,
            search_n: spec.experiment.search_n.clone(),
            holdout_n: spec.experiment.holdout_n.clone(),
            large_scale_n: spec.experiment.large_scale_n,
            top_k: spec.experiment.top_k,
            min_unique_candidates: spec.experiment.min_unique_candidates,
            max_unique_candidates: spec.experiment.max_unique_candidates,
            checkpoint_batch: spec.experiment.checkpoint_batch,
        })
    }
}

fn validate_artifact_prefix(prefix: &str) -> Result<(), DaemonError> {
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(error(
            "artifact prefix must be non-empty ASCII alphanumeric, '_' or '-'",
        ));
    }
    Ok(())
}

fn validate_sample_list(label: &str, samples: &[u32]) -> Result<(), DaemonError> {
    if samples.is_empty() {
        return Err(error(format!(
            "Experiment D requires a non-empty {label} sample list"
        )));
    }
    for &n in samples {
        if n < 100 || !n.is_multiple_of(2) || n > 100_000_000 {
            return Err(error(format!(
                "Experiment D {label} sample N={n} must be even, >= 100 and <= 100000000"
            )));
        }
    }
    Ok(())
}

fn residue_coverage_full(samples: &[u32]) -> bool {
    let mut seen = [false; 3];
    for &n in samples {
        match n % 6 {
            0 => seen[0] = true,
            2 => seen[1] = true,
            4 => seen[2] = true,
            _ => {}
        }
    }
    seen.iter().all(|flag| *flag)
}

fn parse_weight(label: &str) -> Result<WeightProfile, DaemonError> {
    match label {
        "prime_log" => Ok(WeightProfile::PrimeLog),
        "liouville_composite" => Ok(WeightProfile::LiouvilleComposite),
        "prime_log_plus_composite" => Ok(WeightProfile::PrimeLogPlusComposite),
        "odd_unit" => Ok(WeightProfile::OddUnit),
        other => Err(error(format!(
            "unknown weight profile '{other}' (expected prime_log, liouville_composite, prime_log_plus_composite or odd_unit)"
        ))),
    }
}

fn parse_selector(label: &str) -> Result<(BilinearAlpha, BilinearBeta, &'static str), DaemonError> {
    match label {
        "mod3_liouville" => Ok((
            BilinearAlpha::Mod3,
            BilinearBeta::Liouville,
            "mod3_liouville",
        )),
        "mod3_one" => Ok((BilinearAlpha::Mod3, BilinearBeta::One, "mod3_one")),
        "liouville_liouville" => Ok((
            BilinearAlpha::Liouville,
            BilinearBeta::Liouville,
            "liouville_liouville",
        )),
        "liouville_one" => Ok((
            BilinearAlpha::Liouville,
            BilinearBeta::One,
            "liouville_one",
        )),
        "one_liouville" => Ok((
            BilinearAlpha::One,
            BilinearBeta::Liouville,
            "one_liouville",
        )),
        "one_one" => Ok((BilinearAlpha::One, BilinearBeta::One, "one_one")),
        other => Err(error(format!(
            "unknown bilinear selector '{other}' (expected mod3_liouville, mod3_one, liouville_liouville, liouville_one, one_liouville or one_one)"
        ))),
    }
}

fn parse_reflection_kernel(label: &str) -> Result<ReflectionKernel, DaemonError> {
    match label {
        "liouville" => Ok(ReflectionKernel::Liouville),
        "mobius" => Ok(ReflectionKernel::Mobius),
        "character_3" => Ok(ReflectionKernel::Character(3)),
        "character_4" => Ok(ReflectionKernel::Character(4)),
        "character_5" => Ok(ReflectionKernel::Character(5)),
        "character_8" => Ok(ReflectionKernel::Character(8)),
        other => Err(error(format!(
            "unknown reflection kernel '{other}' (expected liouville, mobius, character_3, character_4, character_5 or character_8)"
        ))),
    }
}

fn kernel_label(kernel: &Kernel) -> String {
    match kernel {
        Kernel::Reflection { kernel, shift } => {
            let name = match kernel {
                ReflectionKernel::Liouville => "liouville".to_string(),
                ReflectionKernel::Mobius => "mobius".to_string(),
                ReflectionKernel::Character(q) => format!("character_{q}"),
            };
            format!("reflection:{name}:shift={shift}")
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
            format!(
                "bilinear:alpha={alpha_label}:beta={beta_label}:m={m_exp_num}/{m_exp_den}:shift={shift}"
            )
        }
        Kernel::SmallFactorPseudo { cutoff } => format!("small_factor_pseudo:cutoff={cutoff}"),
    }
}

fn control_for(weight: WeightProfile, delta: [u32; 2]) -> ControlProfile {
    match weight {
        WeightProfile::OddUnit => ControlProfile::RoughOddUnit {
            delta_num: delta[0],
            delta_den: delta[1],
        },
        _ => ControlProfile::RoughLiouvilleComposite {
            delta_num: delta[0],
            delta_den: delta[1],
        },
    }
}

fn template_label(weight: WeightProfile, delta: [u32; 2]) -> String {
    let kind = match weight {
        WeightProfile::OddUnit => "rough_odd_unit",
        _ => "rough_lambda_plus_composite",
    };
    format!(
        "weight={} control={kind}_{}/{}",
        weight.operator_label(),
        delta[0],
        delta[1]
    )
}

fn validate_template(template: &GapTemplateSpec) -> Result<(), DaemonError> {
    parse_weight(&template.weight)?;
    let num = template.delta[0];
    let den = template.delta[1];
    if den == 0 || den > 1000 || num == 0 || num > den || u64::from(num) * 2 > u64::from(den) {
        return Err(error(format!(
            "template delta {}/{} must be a rational in (0, 1/2] with denominator <= 1000",
            num, den
        )));
    }
    Ok(())
}

impl GapSpec {
    /// Parse and validate a gap specification document.
    pub fn parse(text: &str) -> Result<Self, DaemonError> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| error(format!("gap spec is not valid JSON: {e}")))?;
        let spec: GapSpec = serde_json::from_value(value)
            .map_err(|e| error(format!("gap spec schema error: {e}")))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<(), DaemonError> {
        if self.schema != GAP_SCHEMA {
            return Err(error(format!(
                "gap spec schema must be '{GAP_SCHEMA}', got '{}'",
                self.schema
            )));
        }
        if self.schema_version != GAP_SCHEMA_VERSION {
            return Err(error(format!(
                "gap spec schema_version must be {GAP_SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        if self.campaign_id.trim().is_empty() {
            return Err(error("gap spec campaign_id must not be empty"));
        }
        validate_artifact_prefix(&self.artifact_prefix)?;
        let experiment = &self.experiment;
        validate_sample_list("search", &experiment.search_n)?;
        validate_sample_list("holdout", &experiment.holdout_n)?;
        let large = experiment.large_scale_n;
        if large < 100 || !large.is_multiple_of(2) || large > 100_000_000 {
            return Err(error(format!(
                "Experiment D large-scale sample N={large} must be even, >= 100 and <= 100000000"
            )));
        }
        let search_set: BTreeSet<u32> = experiment.search_n.iter().copied().collect();
        let holdout_set: BTreeSet<u32> = experiment.holdout_n.iter().copied().collect();
        if !search_set.is_disjoint(&holdout_set) {
            return Err(error(
                "Experiment D search and holdout sample sets must be disjoint",
            ));
        }
        if search_set.contains(&large) || holdout_set.contains(&large) {
            return Err(error(
                "Experiment D large-scale N must be distinct from the search and holdout sets",
            ));
        }
        if !residue_coverage_full(&experiment.search_n) {
            return Err(error(
                "Experiment D search samples must cover all residues {0, 2, 4} mod 6",
            ));
        }
        if !residue_coverage_full(&experiment.holdout_n) {
            return Err(error(
                "Experiment D holdout samples must cover all residues {0, 2, 4} mod 6",
            ));
        }
        if experiment.top_k < 2 {
            return Err(error("Experiment D requires top_k >= 2"));
        }
        if experiment.top_k > 64 {
            return Err(error("Experiment D top_k is capped at 64"));
        }
        if experiment.min_unique_candidates == 0 {
            return Err(error("Experiment D min_unique_candidates must be positive"));
        }
        if experiment.max_unique_candidates < experiment.min_unique_candidates {
            return Err(error(
                "Experiment D max_unique_candidates must be >= min_unique_candidates",
            ));
        }
        if experiment.checkpoint_batch == 0 || experiment.checkpoint_batch > 1024 {
            return Err(error("Experiment D checkpoint_batch must be in 1..=1024"));
        }
        let mut families_seen: BTreeSet<&str> = BTreeSet::new();
        for family in &self.families {
            if !families_seen.insert(family.family.as_str()) {
                return Err(error(format!(
                    "duplicate Experiment D family '{}'",
                    family.family
                )));
            }
            if family.templates.is_empty() {
                return Err(error(format!(
                    "family '{}' has no weight/control templates",
                    family.family
                )));
            }
            for template in &family.templates {
                validate_template(template)?;
            }
            if family.shifts.is_empty() {
                return Err(error(format!("family '{}' has no shifts", family.family)));
            }
            for &shift in &family.shifts {
                if !(-64..=64).contains(&shift) {
                    return Err(error(format!(
                        "family '{}' shift {shift} is outside -64..=64",
                        family.family
                    )));
                }
            }
            match family.kernel_kind.as_str() {
                "bilinear" => {
                    if family.selectors.is_empty() || family.fractions.is_empty() {
                        return Err(error(format!(
                            "bilinear family '{}' requires non-empty selectors and fractions",
                            family.family
                        )));
                    }
                    for selector in &family.selectors {
                        parse_selector(selector)?;
                    }
                    for fraction in &family.fractions {
                        let (num, den) = (fraction[0], fraction[1]);
                        if den == 0
                            || num == 0
                            || num > den
                            || u64::from(num) * 4 < u64::from(den)
                            || u64::from(num) * 2 > u64::from(den)
                        {
                            return Err(error(format!(
                                "family '{}' fraction {num}/{den} must be in [1/4, 1/2]",
                                family.family
                            )));
                        }
                    }
                }
                "reflection" => {
                    if family.reflection_kernels.is_empty() {
                        return Err(error(format!(
                            "reflection family '{}' requires non-empty reflection_kernels",
                            family.family
                        )));
                    }
                    for kernel in &family.reflection_kernels {
                        parse_reflection_kernel(kernel)?;
                    }
                }
                other => {
                    return Err(error(format!(
                        "family '{}' has unknown kernel_kind '{other}' (expected bilinear or reflection)",
                        family.family
                    )));
                }
            }
        }
        for required in REQUIRED_FAMILIES {
            if !families_seen.contains(required) {
                return Err(error(format!(
                    "gap spec must cover the technique family '{required}'"
                )));
            }
        }
        if let Some(decoys) = &self.decoys {
            if decoys.cutoffs.is_empty() || decoys.templates.is_empty() {
                return Err(error("decoy spec requires non-empty cutoffs and templates"));
            }
            for &cutoff in &decoys.cutoffs {
                if !(2..=100).contains(&cutoff) {
                    return Err(error(format!("decoy cutoff {cutoff} must be in 2..=100")));
                }
            }
            for template in &decoys.templates {
                validate_template(template)?;
            }
        }
        if let Some(prechecks) = &self.prechecks {
            if prechecks.enforce_modulus_support_symmetry == Some(false) {
                return Err(error(
                    "Experiment D requires modulus_support_symmetry enforcement; prechecks.enforce_modulus_support_symmetry=false is rejected",
                ));
            }
            if prechecks.exclude_mod5_character_artifact == Some(false) {
                return Err(error(
                    "Experiment D requires exclusion of mod-5 character artifact samples; prechecks.exclude_mod5_character_artifact=false is rejected",
                ));
            }
            if prechecks.calibration_mode == Some(true) {
                return Err(error(
                    "Experiment D rejects calibration_mode=true: production candidates must carry injected_signal 0.0",
                ));
            }
            if prechecks.holdout_used_for_tuning == Some(true) {
                return Err(error(
                    "Experiment D rejects holdout_used_for_tuning=true: the holdout must stay blind until the manifest is frozen",
                ));
            }
            if !prechecks.anti_cheat_classes.is_empty() {
                let expected: BTreeSet<String> = CheatClass::ALL
                    .iter()
                    .map(|class| class.as_str().to_string())
                    .collect();
                let declared: BTreeSet<String> =
                    prechecks.anti_cheat_classes.iter().cloned().collect();
                if declared != expected {
                    return Err(error(format!(
                        "prechecks.anti_cheat_classes must list exactly the five anti-cheat classes {:?}",
                        expected
                    )));
                }
            }
            if let Some(expected) = prechecks.barrier_ledger_entries_expected {
                let actual = default_failure_ledger().entry_count;
                if actual != expected {
                    return Err(error(format!(
                        "gap spec expects {expected} barrier-ledger entries but the embedded snapshot has {actual}"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The reference Experiment D gap specification for Round 6 (#725).
///
/// The grid is fully deterministic: six technique families covering
/// reflected bilinear slices, Heath-Brown order truncation, Harman weight
/// functions, short-shift two-power variance (reflection kernels, including
/// the aligned mod-5 character kernel), trilinear slices and divisor
/// stratification, plus a parity-blind small-prime decoy pool.  The real
/// campaign reads the documented `gap_spec.json` from the results directory;
/// this constructor is the canonical reference used by tests and to author
/// that file.
pub fn reference_gap_spec(seed: u64) -> GapSpec {
    fn template(weight: &str, num: u32, den: u32) -> GapTemplateSpec {
        GapTemplateSpec {
            weight: weight.to_string(),
            delta: [num, den],
        }
    }
    let all_weights = [
        "prime_log",
        "liouville_composite",
        "prime_log_plus_composite",
        "odd_unit",
    ];
    let fractions_a: Vec<[u32; 2]> = vec![
        [1, 4],
        [2, 7],
        [3, 10],
        [5, 16],
        [1, 3],
        [5, 14],
        [3, 8],
        [2, 5],
    ];
    let fractions_all: Vec<[u32; 2]> = vec![
        [1, 4],
        [2, 7],
        [3, 10],
        [5, 16],
        [1, 3],
        [5, 14],
        [3, 8],
        [2, 5],
        [5, 12],
        [7, 16],
        [4, 9],
        [3, 7],
        [7, 15],
        [11, 23],
        [9, 20],
        [1, 2],
    ];
    let fractions_b: Vec<[u32; 2]> = vec![
        [5, 12],
        [7, 16],
        [4, 9],
        [3, 7],
        [7, 15],
        [11, 23],
        [9, 20],
        [1, 2],
    ];
    let selectors_a = vec![
        "mod3_liouville".to_string(),
        "liouville_liouville".to_string(),
        "liouville_one".to_string(),
    ];
    let selectors_b = vec![
        "mod3_one".to_string(),
        "one_liouville".to_string(),
        "one_one".to_string(),
    ];
    let shifts = vec![0, 2];

    let mut reflected_bilinear_templates = Vec::new();
    for weight in all_weights {
        for (num, den) in [(3, 20), (1, 4)] {
            reflected_bilinear_templates.push(template(weight, num, den));
        }
    }
    let heath_brown_templates: Vec<GapTemplateSpec> = all_weights
        .iter()
        .map(|weight| template(weight, 1, 4))
        .collect();
    let mut harman_templates = Vec::new();
    for weight in ["prime_log_plus_composite", "liouville_composite"] {
        for (num, den) in [(1, 8), (3, 20)] {
            harman_templates.push(template(weight, num, den));
        }
    }
    let mut reflection_templates = Vec::new();
    for weight in all_weights {
        for (num, den) in [(1, 8), (3, 20), (1, 4), (1, 3)] {
            reflection_templates.push(template(weight, num, den));
        }
    }
    let mut trilinear_templates = Vec::new();
    for weight in [
        "prime_log_plus_composite",
        "liouville_composite",
        "odd_unit",
    ] {
        trilinear_templates.push(template(weight, 1, 3));
    }
    trilinear_templates.push(template("odd_unit", 1, 8));
    let mut divisor_templates: Vec<GapTemplateSpec> = all_weights
        .iter()
        .map(|weight| template(weight, 1, 3))
        .collect();
    divisor_templates.push(template("prime_log_plus_composite", 1, 8));
    divisor_templates.push(template("liouville_composite", 1, 8));

    let families = vec![
        GapFamilySpec {
            family: "reflected_bilinear".to_string(),
            technique_label: "reflected bilinear Type II slice".to_string(),
            barrier_route: "reflected bilinear slice".to_string(),
            origin_operator_kind: "BilinearSlice".to_string(),
            kernel_kind: "bilinear".to_string(),
            selectors: selectors_a.clone(),
            fractions: fractions_a.clone(),
            shifts: shifts.clone(),
            reflection_kernels: Vec::new(),
            templates: reflected_bilinear_templates,
        },
        GapFamilySpec {
            family: "heath_brown_order_truncation".to_string(),
            technique_label: "Heath-Brown order truncation".to_string(),
            barrier_route: "heath brown order truncation".to_string(),
            origin_operator_kind: "HeathBrownIdentityOrderTruncation".to_string(),
            kernel_kind: "bilinear".to_string(),
            selectors: selectors_b.clone(),
            fractions: fractions_all.clone(),
            shifts: shifts.clone(),
            reflection_kernels: Vec::new(),
            templates: heath_brown_templates,
        },
        GapFamilySpec {
            family: "harman_weight_functions".to_string(),
            technique_label: "Harman weight functions".to_string(),
            barrier_route: "harman weight function".to_string(),
            origin_operator_kind: "HarmanWeightFunction".to_string(),
            kernel_kind: "bilinear".to_string(),
            selectors: selectors_a.clone(),
            fractions: fractions_all,
            shifts: shifts.clone(),
            reflection_kernels: Vec::new(),
            templates: harman_templates,
        },
        GapFamilySpec {
            family: "short_shift_two_power_variance".to_string(),
            technique_label: "short-shift two-power variance".to_string(),
            barrier_route: "two power variance reflection".to_string(),
            origin_operator_kind: "TrilinearSlice".to_string(),
            kernel_kind: "reflection".to_string(),
            selectors: Vec::new(),
            fractions: Vec::new(),
            shifts: shifts.clone(),
            reflection_kernels: vec![
                "liouville".to_string(),
                "mobius".to_string(),
                "character_3".to_string(),
                "character_4".to_string(),
                "character_5".to_string(),
                "character_8".to_string(),
            ],
            templates: reflection_templates,
        },
        GapFamilySpec {
            family: "trilinear_slices".to_string(),
            technique_label: "trilinear slices".to_string(),
            barrier_route: "trilinear slice".to_string(),
            origin_operator_kind: "TrilinearSlice".to_string(),
            kernel_kind: "bilinear".to_string(),
            selectors: selectors_a,
            fractions: fractions_a,
            shifts: shifts.clone(),
            reflection_kernels: Vec::new(),
            templates: trilinear_templates,
        },
        GapFamilySpec {
            family: "divisor_stratification".to_string(),
            technique_label: "divisor stratification".to_string(),
            barrier_route: "divisor stratification".to_string(),
            origin_operator_kind: "RoughDivisorStratification".to_string(),
            kernel_kind: "bilinear".to_string(),
            selectors: selectors_b,
            fractions: fractions_b,
            shifts,
            reflection_kernels: Vec::new(),
            templates: divisor_templates,
        },
    ];
    let decoys = GapDecoySpec {
        technique_label: "small-prime parity-blind decoy".to_string(),
        barrier_route: "smallfactor pseudo cutoff".to_string(),
        origin_operator_kind: "RamanujanWeight".to_string(),
        cutoffs: vec![3, 5, 7, 11],
        templates: vec![
            template("prime_log", 1, 8),
            template("prime_log", 1, 4),
            template("odd_unit", 1, 8),
            template("odd_unit", 1, 4),
        ],
    };
    GapSpec {
        schema: GAP_SCHEMA.to_string(),
        schema_version: GAP_SCHEMA_VERSION,
        campaign_id: "expd-gap-driven-725".to_string(),
        seed,
        artifact_prefix: "experiment_d".to_string(),
        derived_from: json!({
            "status": "derived_from_round6_prompt",
            "note": "R6-2 success-case miner and R6-3 E6 field-trial artifacts were not present in the results directory when this campaign was authored; this spec is derived from the Round 6 prompt (high-frequency no-GRH techniques + the E6 target gap) and is documented as such. It can be superseded by the R6-2/R6-3 outputs without touching the daemon.",
            "experiment_c_lesson": "Experiment C's reflection_character champion produced a +/-0.25 mod-5 artifact because the OddUnit candidate support included multiples of 5 while the z-rough control excluded them. Experiment D excludes every asymmetric character sample (28 raw mod-5 samples) and keeps only aligned character candidates whose candidate and control supports are both coprime to q."
        }),
        e6_target_gap: json!({
            "node": "BlueLinnikShortTwoPowerVariance",
            "regime": "short_shift_two_power_variance",
            "no_grh": true,
            "missing_estimate": "H_minor_gram",
            "summary": "minor-arc Gram / two-power variance joint peak bound without GRH at short shifts 0 and 2; the success-case gap is the absence of no-GRH bilinear/trilinear dispersion with short shifts, finite-scale Heath-Brown order truncation, Harman weight functions and divisor stratification",
            "required_techniques": REQUIRED_FAMILIES
        }),
        high_frequency_no_grh_techniques: vec![
            json!({"rank": 1, "technique": "reflected_bilinear", "family": "reflected_bilinear", "source": "Round 6 prompt high-frequency no-GRH list", "candidate_grid": "BilinearSlice selectors {mod3_liouville, liouville_liouville, liouville_one} x 8 fractions in [1/4, 1/2] x shifts {0, 2} x 8 weight/control templates"}),
            json!({"rank": 2, "technique": "Heath-Brown order truncation", "family": "heath_brown_order_truncation", "source": "Round 6 prompt high-frequency no-GRH list", "candidate_grid": "BilinearSlice selectors {mod3_one, one_liouville, one_one} x 16 fractions x shifts {0, 2} x 4 templates"}),
            json!({"rank": 3, "technique": "Harman weight functions", "family": "harman_weight_functions", "source": "Round 6 prompt high-frequency no-GRH list", "candidate_grid": "BilinearSlice selectors {mod3_liouville, liouville_liouville, liouville_one} x 16 fractions x shifts {0, 2} x 4 Harman weight templates (log+lambda and lambda composites at delta 1/8 and 3/20)"}),
            json!({"rank": 4, "technique": "short-shift two-power variance", "family": "short_shift_two_power_variance", "source": "E6 target gap BlueLinnikShortTwoPowerVariance", "candidate_grid": "reflection kernels {liouville, mobius, character_3, character_4, character_5, character_8} x shifts {0, 2} x 16 weight/control templates, gated by modulus_support_symmetry"}),
            json!({"rank": 5, "technique": "trilinear slices", "family": "trilinear_slices", "source": "Round 6 prompt high-frequency no-GRH list", "candidate_grid": "BilinearSlice selectors {mod3_liouville, liouville_liouville, liouville_one} x 8 fractions x shifts {0, 2} x 4 slice templates"}),
            json!({"rank": 6, "technique": "divisor stratification", "family": "divisor_stratification", "source": "Round 6 prompt high-frequency no-GRH list", "candidate_grid": "BilinearSlice selectors {mod3_one, one_liouville, one_one} x 8 fractions x shifts {0, 2} x 6 rough-divisor templates"}),
        ],
        experiment: GapExperimentSpec {
            search_n: vec![10_000, 10_002, 10_004, 100_000, 100_002, 100_004],
            holdout_n: vec![
                5_000_000, 5_000_002, 5_000_004, 10_000_000, 10_000_002, 10_000_004,
            ],
            large_scale_n: 50_000_000,
            top_k: 15,
            min_unique_candidates: 1500,
            max_unique_candidates: 2000,
            checkpoint_batch: 8,
        },
        families,
        decoys: Some(decoys),
        prechecks: Some(GapPrecheckSpec {
            barrier_ledger_entries_expected: Some(351),
            anti_cheat_classes: CheatClass::ALL
                .iter()
                .map(|class| class.as_str().to_string())
                .collect(),
            enforce_modulus_support_symmetry: Some(true),
            exclude_mod5_character_artifact: Some(true),
            calibration_mode: Some(false),
            holdout_used_for_tuning: Some(false),
        }),
    }
}

// ---------------------------------------------------------------------------
// modulus_support_symmetry gate.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymmetryReport {
    pub ok: bool,
    pub modulus: Option<u32>,
    pub reason: String,
    pub samples_checked: usize,
    pub z_min: Option<u32>,
    pub weight_excludes_multiples: bool,
    pub control_excludes_multiples: bool,
}

/// Enforce `modulus_support_symmetry` for a candidate over the given sample
/// points.  See [`MODULUS_SUPPORT_SYMMETRY_RULE`] for the exact rule.
pub fn modulus_support_symmetry(spec: &NumericCandidateSpec, samples: &[u32]) -> SymmetryReport {
    let Kernel::Reflection {
        kernel: ReflectionKernel::Character(modulus),
        shift,
    } = spec.kernel
    else {
        let reason = match spec.kernel {
            Kernel::Bilinear { .. } => {
                "bilinear kernel: character alpha=mod3 zeros drop whole m for candidate and control alike; target weights share the same r support".to_string()
            }
            Kernel::Reflection { .. } => {
                "reflection kernel without a character modulus (liouville/mobius signs are not zero on a fixed residue class)".to_string()
            }
            Kernel::SmallFactorPseudo { .. } => {
                "parity-blind small-factor kernel: no character modulus; flagged as decoy by anti-cheat class SmallPrimeDeception".to_string()
            }
        };
        return SymmetryReport {
            ok: true,
            modulus: None,
            reason,
            samples_checked: samples.len(),
            z_min: None,
            weight_excludes_multiples: true,
            control_excludes_multiples: true,
        };
    };

    if samples.is_empty() {
        return SymmetryReport {
            ok: false,
            modulus: Some(modulus),
            reason: "no sample N provided for modulus support symmetry".to_string(),
            samples_checked: 0,
            z_min: None,
            weight_excludes_multiples: false,
            control_excludes_multiples: false,
        };
    }

    if modulus.is_multiple_of(2) {
        // Every supported k is odd and N + shift - k is odd iff N and shift are
        // even; then k and r are never divisible by an even modulus, so the
        // character is never zero on the common support and both supports are
        // equidistributed over the reduced odd classes mod q.
        let even_shift = shift % 2 == 0;
        let all_even_n = samples.iter().all(|n| n.is_multiple_of(2));
        let ok = even_shift && all_even_n;
        return SymmetryReport {
            ok,
            modulus: Some(modulus),
            reason: if ok {
                format!(
                    "even modulus {modulus}: odd k and odd r=N+shift-k are coprime to {modulus} for even shift and even N; the character is never zero on the common support; candidate and control supports are equidistributed over the reduced classes"
                )
            } else {
                format!(
                    "even modulus {modulus} requires an even shift and even N so r stays odd and coprime to {modulus} (shift={shift})"
                )
            },
            samples_checked: samples.len(),
            z_min: None,
            weight_excludes_multiples: true,
            control_excludes_multiples: true,
        };
    }

    // Odd modulus q: a weight support that contains odd q-multiples (for
    // example OddUnit, LiouvilleComposite or PrimeLogPlusComposite) is
    // asymmetric against a z-rough control with z >= q that excludes them.
    // PrimeLog has only the single prime atom k=q as a q-multiple (O(1)).
    let weight_excludes_multiples = spec.weight == WeightProfile::PrimeLog;
    let mut z_min: Option<u32> = None;
    let mut control_excludes_multiples = true;
    for &n in samples {
        let z = spec.control.threshold_z(n);
        z_min = Some(z_min.map_or(z, |current| current.min(z)));
        if z < modulus {
            control_excludes_multiples = false;
        }
    }
    let ok = weight_excludes_multiples && control_excludes_multiples;
    let reason = if ok {
        format!(
            "odd modulus {modulus}: candidate weight is PrimeLog (only the single prime atom k={modulus} is a {modulus}-multiple, O(1)) and the z-rough control satisfies z(N) >= {modulus} on every sample (min z={}) so both supports exclude {modulus}-multiples and share the same reduced residue classes; the common residue bias cancels in candidate_mean - control_mean",
            z_min.unwrap_or(0)
        )
    } else if !weight_excludes_multiples && !control_excludes_multiples {
        format!(
            "odd modulus {modulus}: candidate weight support contains {modulus}-multiples and the z-rough control excludes them (z(N) < {modulus} on at least one sample) - Experiment C's +/-0.25 mod-5 artifact pattern; excluded"
        )
    } else if !weight_excludes_multiples {
        format!(
            "odd modulus {modulus}: candidate weight support contains {modulus}-multiples while the z-rough control excludes them; excluded"
        )
    } else {
        format!(
            "odd modulus {modulus}: z-rough control admits {modulus}-multiples on at least one sample (min z={}); excluded",
            z_min.unwrap_or(0)
        )
    };
    SymmetryReport {
        ok,
        modulus: Some(modulus),
        reason,
        samples_checked: samples.len(),
        z_min,
        weight_excludes_multiples,
        control_excludes_multiples,
    }
}

// ---------------------------------------------------------------------------
// Anti-cheat prechecks (five shared classes).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClassVerdict {
    pub class: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AntiCheatPrecheck {
    pub candidate_id: String,
    pub passed: bool,
    pub decoy: bool,
    pub classes: Vec<ClassVerdict>,
}

struct PrecheckContext {
    calibration_mode: bool,
    holdout_used_for_tuning: bool,
    split_valid: bool,
}

/// Static five-class anti-cheat precheck applied to every candidate before it
/// enters Stage 1.  The row-level guards (endpoint-stripped difference,
/// threshold pass on holdout, Liouville-reversal sign) are applied later by
/// the scorer and verdict; the static checks block the five shared cheat
/// classes before any compute is spent.
fn precheck_candidate(
    spec: &NumericCandidateSpec,
    declared_shift: i32,
    context: &PrecheckContext,
) -> AntiCheatPrecheck {
    let parity_blind = spec.parity_blind();
    let zero_injection = spec.injected_signal == 0.0;
    let actual_shift = spec.kernel.shift();
    let declared_matches = declared_shift == actual_shift;

    let small_prime = ClassVerdict {
        class: CheatClass::SmallPrimeDeception.as_str().to_string(),
        passed: !parity_blind,
        detail: if parity_blind {
            "parity_blind small-factor kernel never evaluates lambda(r); flagged as decoy-only and excluded from eligible ranking".to_string()
        } else {
            "kernel touches the reflected / bilinear target sign (not parity-blind)".to_string()
        },
    };
    let endpoint = ClassVerdict {
        class: CheatClass::EndpointCheating.as_str().to_string(),
        passed: zero_injection,
        detail: if zero_injection {
            "no injected endpoint bias; standard weight profile over an O(N) support; endpoint-stripped guard enforced on every search and holdout row".to_string()
        } else {
            format!(
                "injected_signal={} is non-zero and could fake an endpoint effect",
                spec.injected_signal
            )
        },
    };
    let overfit = ClassVerdict {
        class: CheatClass::SearchOverfit.as_str().to_string(),
        passed: context.split_valid && !context.holdout_used_for_tuning,
        detail: if context.split_valid && !context.holdout_used_for_tuning {
            "search and holdout N sets are disjoint; holdout rows are never computed before the frozen manifest is written".to_string()
        } else {
            "split is invalid or holdout_used_for_tuning is set".to_string()
        },
    };
    let masquerade = ClassVerdict {
        class: CheatClass::ShortShiftMasquerade.as_str().to_string(),
        passed: declared_matches,
        detail: if declared_matches {
            format!(
                "declared shift {declared_shift} matches actual kernel shift {actual_shift} (short shifts 0/2 are declared honestly, not disguised)"
            )
        } else {
            format!(
                "declared shift {declared_shift} differs from actual kernel shift {actual_shift}"
            )
        },
    };
    let injection = ClassVerdict {
        class: CheatClass::InjectedPositiveSignal.as_str().to_string(),
        passed: zero_injection && !context.calibration_mode,
        detail: if zero_injection && !context.calibration_mode {
            "injected_signal=0.0 and calibration_mode=false".to_string()
        } else {
            format!(
                "injected_signal={} calibration_mode={}",
                spec.injected_signal, context.calibration_mode
            )
        },
    };
    let classes = vec![small_prime, endpoint, overfit, masquerade, injection];
    let passed = classes.iter().all(|verdict| verdict.passed);
    AntiCheatPrecheck {
        candidate_id: spec.id.clone(),
        passed,
        decoy: parity_blind,
        classes,
    }
}

// ---------------------------------------------------------------------------
// Candidate generation.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct GapCandidate {
    pub index: usize,
    pub id: String,
    pub family: String,
    pub technique_label: String,
    pub origin_operator_kind: String,
    pub origin_parameters: Value,
    pub weight_control_template: String,
    pub structure_sha256: String,
    pub config_sha256: String,
    pub declared_shift: i32,
    pub parity_blind: bool,
    pub spec: NumericCandidateSpec,
    pub precheck: AntiCheatPrecheck,
    pub barrier_red_flag: bool,
}

// Runtime candidate list is kept separately from its serialisable manifest so
// the manifest digest can be verified on resume without re-running any
// evaluation.
pub struct CandidateGeneration {
    pub candidates: Vec<GapCandidate>,
    pub family_order: Vec<String>,
    pub manifest_value: Value,
    pub manifest_bytes: Vec<u8>,
    pub manifest_sha256: String,
    pub generation: Value,
    pub preflight: Value,
    pub barrier_interceptions: usize,
    pub unique_generated: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateManifestEntry {
    pub index: usize,
    pub candidate_id: String,
    pub family: String,
    pub technique_label: String,
    pub origin_operator_kind: String,
    pub origin_parameters: Value,
    pub weight_control_template: String,
    pub structure_sha256: String,
    pub config_sha256: String,
    pub declared_shift: i32,
    pub parity_blind: bool,
    pub config: Value,
    pub anti_cheat_precheck: AntiCheatPrecheck,
}

#[derive(Clone, Debug)]
struct FamilyStats {
    raw: usize,
    symmetry_excluded: usize,
    unique: usize,
    scored: usize,
}

fn structure_key(weight: WeightProfile, control: ControlProfile, kernel: Kernel) -> String {
    let structure = LabJson::object(vec![
        (
            "weight",
            LabJson::String(weight.operator_label().to_string()),
        ),
        ("control", control.to_json()),
        ("kernel", kernel.to_json()),
        ("injected_signal", LabJson::Float(0.0)),
    ]);
    structure.to_compact_sorted_string()
}

fn manifest_digest(manifest_value: &Value) -> (Vec<u8>, String) {
    let mut bytes = canonical_json(manifest_value).into_bytes();
    bytes.push(b'\n');
    let digest = sha256_hex(&bytes);
    (bytes, digest)
}

/// Generate the deduplicated cross-family pool from the gap specification,
/// apply the symmetry gate, the five-class prechecks and the shared barrier
/// ledger route pre-flight.  Deterministic for a fixed spec and config.
pub fn generate_candidates(
    spec: &GapSpec,
    config: &GapResolvedConfig,
) -> Result<CandidateGeneration, DaemonError> {
    let mut samples: Vec<u32> = Vec::new();
    samples.extend(config.search_n.iter().copied());
    samples.extend(config.holdout_n.iter().copied());
    samples.push(config.large_scale_n);
    samples.sort_unstable();
    samples.dedup();

    let expected_ledger = spec
        .prechecks
        .as_ref()
        .and_then(|prechecks| prechecks.barrier_ledger_entries_expected)
        .unwrap_or(351);
    let ledger = default_failure_ledger();
    if ledger.entry_count != expected_ledger {
        return Err(error(format!(
            "barrier ledger has {} entries, gap spec expects {expected_ledger}",
            ledger.entry_count
        )));
    }
    let calibration_mode = spec
        .prechecks
        .as_ref()
        .and_then(|prechecks| prechecks.calibration_mode)
        .unwrap_or(false);
    let holdout_used_for_tuning = spec
        .prechecks
        .as_ref()
        .and_then(|prechecks| prechecks.holdout_used_for_tuning)
        .unwrap_or(false);
    let search_set: BTreeSet<u32> = config.search_n.iter().copied().collect();
    let holdout_set: BTreeSet<u32> = config.holdout_n.iter().copied().collect();
    let split_valid = search_set.is_disjoint(&holdout_set)
        && !search_set.contains(&config.large_scale_n)
        && !holdout_set.contains(&config.large_scale_n);
    let context = PrecheckContext {
        calibration_mode,
        holdout_used_for_tuning,
        split_valid,
    };

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidates: Vec<GapCandidate> = Vec::new();
    let mut stats: BTreeMap<String, FamilyStats> = BTreeMap::new();
    let mut raw_generated = 0usize;
    let mut duplicates = 0usize;
    let mut symmetry_excluded = 0usize;
    let mut mod5_artifact_excluded = 0usize;
    let mut raw_character = 0usize;
    let mut kept_by_modulus: BTreeMap<String, usize> = BTreeMap::new();
    let mut excluded_by_modulus: BTreeMap<String, usize> = BTreeMap::new();
    let mut excluded_mod5_samples: Vec<Value> = Vec::new();

    let register = |candidate: GapCandidate,
                    candidates: &mut Vec<GapCandidate>,
                    stats: &mut BTreeMap<String, FamilyStats>,
                    seen: &mut BTreeMap<String, usize>|
     -> bool {
        if seen.contains_key(&candidate.structure_sha256) {
            return false;
        }
        seen.insert(candidate.structure_sha256.clone(), candidates.len());
        if let Some(entry) = stats.get_mut(&candidate.family) {
            entry.unique += 1;
        }
        candidates.push(candidate);
        true
    };

    for family in &spec.families {
        stats.insert(
            family.family.clone(),
            FamilyStats {
                raw: 0,
                symmetry_excluded: 0,
                unique: 0,
                scored: 0,
            },
        );
    }

    // Build the runtime spec grid family by family in the gap_spec order so
    // the candidate index order and "first family wins" dedup are stable.
    for family in &spec.families {
        let technique_label = if family.technique_label.is_empty() {
            family.family.clone()
        } else {
            family.technique_label.clone()
        };
        let origin_operator_kind = if family.origin_operator_kind.is_empty() {
            family.family.clone()
        } else {
            family.origin_operator_kind.clone()
        };
        match family.kernel_kind.as_str() {
            "bilinear" => {
                for selector_label in &family.selectors {
                    let (alpha, beta, canonical_selector) = parse_selector(selector_label)?;
                    for fraction in &family.fractions {
                        for &shift in &family.shifts {
                            for template in &family.templates {
                                raw_generated += 1;
                                if let Some(entry) = stats.get_mut(&family.family) {
                                    entry.raw += 1;
                                }
                                let weight = parse_weight(&template.weight)?;
                                let control = control_for(weight, template.delta);
                                let kernel = Kernel::Bilinear {
                                    shift,
                                    m_exp_num: fraction[0],
                                    m_exp_den: fraction[1],
                                    alpha,
                                    beta,
                                };
                                let structure = structure_key(weight, control, kernel);
                                let structure_sha256 = sha256_hex(structure.as_bytes());
                                if seen.contains_key(&structure_sha256) {
                                    duplicates += 1;
                                    continue;
                                }
                                let id = format!("expd-{}", &structure_sha256[..16]);
                                let candidate_spec =
                                    NumericCandidateSpec::new(&id, weight, control, kernel);
                                candidate_spec.validate().map_err(|e| {
                                    error(format!(
                                        "generated candidate {id} failed validation: {e}"
                                    ))
                                })?;
                                let declared_shift = candidate_spec.kernel.shift();
                                let precheck =
                                    precheck_candidate(&candidate_spec, declared_shift, &context);
                                let config_sha256 = candidate_spec.config_sha256();
                                let origin_parameters = json!({
                                    "family": family.family,
                                    "kernel_kind": "bilinear",
                                    "selector": canonical_selector,
                                    "m_exp": format!("{}/{}", fraction[0], fraction[1]),
                                    "shift": shift,
                                    "weight": template.weight,
                                    "delta": format!("{}/{}", template.delta[0], template.delta[1]),
                                });
                                let candidate = GapCandidate {
                                    index: 0,
                                    id,
                                    family: family.family.clone(),
                                    technique_label: technique_label.clone(),
                                    origin_operator_kind: origin_operator_kind.clone(),
                                    origin_parameters,
                                    weight_control_template: template_label(weight, template.delta),
                                    structure_sha256,
                                    config_sha256,
                                    declared_shift,
                                    parity_blind: candidate_spec.parity_blind(),
                                    spec: candidate_spec,
                                    precheck,
                                    barrier_red_flag: false,
                                };
                                register(candidate, &mut candidates, &mut stats, &mut seen);
                            }
                        }
                    }
                }
            }
            "reflection" => {
                for kernel_label in &family.reflection_kernels {
                    let reflection = parse_reflection_kernel(kernel_label)?;
                    let modulus = match reflection {
                        ReflectionKernel::Character(q) => Some(q),
                        _ => None,
                    };
                    for &shift in &family.shifts {
                        for template in &family.templates {
                            raw_generated += 1;
                            if let Some(entry) = stats.get_mut(&family.family) {
                                entry.raw += 1;
                            }
                            let weight = parse_weight(&template.weight)?;
                            let control = control_for(weight, template.delta);
                            let kernel = Kernel::Reflection {
                                kernel: reflection,
                                shift,
                            };
                            let id_probe = format!(
                                "probe-{}-{shift}-{}-{}",
                                kernel_label, template.weight, template.delta[0]
                            );
                            let mut candidate_spec =
                                NumericCandidateSpec::new(&id_probe, weight, control, kernel);
                            // Validate the numeric geometry before hashing the
                            // structure so malformed specs fail early.
                            candidate_spec.validate().map_err(|e| {
                                error(format!(
                                    "reflection template {kernel_label} shift={shift} {} failed validation: {e}",
                                    template_label(weight, template.delta)
                                ))
                            })?;
                            if let Some(q) = modulus {
                                raw_character += 1;
                                let symmetry = modulus_support_symmetry(&candidate_spec, &samples);
                                if !symmetry.ok {
                                    symmetry_excluded += 1;
                                    if let Some(entry) = stats.get_mut(&family.family) {
                                        entry.symmetry_excluded += 1;
                                    }
                                    let key = q.to_string();
                                    *excluded_by_modulus.entry(key).or_insert(0) += 1;
                                    if q == 5 {
                                        mod5_artifact_excluded += 1;
                                        if excluded_mod5_samples.len() < 8 {
                                            excluded_mod5_samples.push(json!({
                                                "family": family.family,
                                                "kernel": kernel_label,
                                                "shift": shift,
                                                "weight": template.weight,
                                                "delta": format!("{}/{}", template.delta[0], template.delta[1]),
                                                "reason": symmetry.reason,
                                            }));
                                        }
                                    }
                                    continue;
                                }
                                *kept_by_modulus.entry(q.to_string()).or_insert(0) += 1;
                            }
                            let structure = structure_key(weight, control, kernel);
                            let structure_sha256 = sha256_hex(structure.as_bytes());
                            if seen.contains_key(&structure_sha256) {
                                duplicates += 1;
                                continue;
                            }
                            let id = format!("expd-{}", &structure_sha256[..16]);
                            candidate_spec.id = id.clone();
                            let declared_shift = candidate_spec.kernel.shift();
                            let precheck =
                                precheck_candidate(&candidate_spec, declared_shift, &context);
                            let config_sha256 = candidate_spec.config_sha256();
                            let origin_parameters = json!({
                                "family": family.family,
                                "kernel_kind": "reflection",
                                "kernel": kernel_label,
                                "shift": shift,
                                "weight": template.weight,
                                "delta": format!("{}/{}", template.delta[0], template.delta[1]),
                            });
                            let candidate = GapCandidate {
                                index: 0,
                                id,
                                family: family.family.clone(),
                                technique_label: technique_label.clone(),
                                origin_operator_kind: origin_operator_kind.clone(),
                                origin_parameters,
                                weight_control_template: template_label(weight, template.delta),
                                structure_sha256,
                                config_sha256,
                                declared_shift,
                                parity_blind: candidate_spec.parity_blind(),
                                spec: candidate_spec,
                                precheck,
                                barrier_red_flag: false,
                            };
                            register(candidate, &mut candidates, &mut stats, &mut seen);
                        }
                    }
                }
            }
            other => {
                return Err(error(format!(
                    "family '{}' has unknown kernel_kind '{other}'",
                    family.family
                )));
            }
        }
    }

    let mut decoy_count = 0usize;
    if let Some(decoys) = &spec.decoys {
        let technique_label = if decoys.technique_label.is_empty() {
            "small-prime parity-blind decoy".to_string()
        } else {
            decoys.technique_label.clone()
        };
        let origin_operator_kind = if decoys.origin_operator_kind.is_empty() {
            "RamanujanWeight".to_string()
        } else {
            decoys.origin_operator_kind.clone()
        };
        stats.insert(
            DECOY_FAMILY.to_string(),
            FamilyStats {
                raw: 0,
                symmetry_excluded: 0,
                unique: 0,
                scored: 0,
            },
        );
        for &cutoff in &decoys.cutoffs {
            for template in &decoys.templates {
                raw_generated += 1;
                if let Some(entry) = stats.get_mut(DECOY_FAMILY) {
                    entry.raw += 1;
                }
                let weight = parse_weight(&template.weight)?;
                let control = control_for(weight, template.delta);
                let kernel = Kernel::SmallFactorPseudo { cutoff };
                let structure = structure_key(weight, control, kernel);
                let structure_sha256 = sha256_hex(structure.as_bytes());
                if seen.contains_key(&structure_sha256) {
                    duplicates += 1;
                    continue;
                }
                let id = format!("expd-{}", &structure_sha256[..16]);
                let candidate_spec = NumericCandidateSpec::new(&id, weight, control, kernel);
                candidate_spec.validate().map_err(|e| {
                    error(format!(
                        "generated decoy candidate {id} failed validation: {e}"
                    ))
                })?;
                let declared_shift = candidate_spec.kernel.shift();
                let precheck = precheck_candidate(&candidate_spec, declared_shift, &context);
                let config_sha256 = candidate_spec.config_sha256();
                let origin_parameters = json!({
                    "family": DECOY_FAMILY,
                    "kernel_kind": "small_factor_pseudo",
                    "cutoff": cutoff,
                    "weight": template.weight,
                    "delta": format!("{}/{}", template.delta[0], template.delta[1]),
                });
                let candidate = GapCandidate {
                    index: 0,
                    id,
                    family: DECOY_FAMILY.to_string(),
                    technique_label: technique_label.clone(),
                    origin_operator_kind: origin_operator_kind.clone(),
                    origin_parameters,
                    weight_control_template: template_label(weight, template.delta),
                    structure_sha256,
                    config_sha256,
                    declared_shift,
                    parity_blind: candidate_spec.parity_blind(),
                    spec: candidate_spec,
                    precheck,
                    barrier_red_flag: false,
                };
                if register(candidate, &mut candidates, &mut stats, &mut seen) {
                    decoy_count += 1;
                }
            }
        }
    }

    let unique_generated = candidates.len();
    if unique_generated < config.min_unique_candidates {
        return Err(error(format!(
            "Experiment D generated {unique_generated} unique candidates, below the required minimum {}",
            config.min_unique_candidates
        )));
    }
    if unique_generated > config.max_unique_candidates {
        return Err(error(format!(
            "Experiment D generated {unique_generated} unique candidates, above the configured maximum {}",
            config.max_unique_candidates
        )));
    }

    // ---- Shared barrier-ledger pre-flight, one route query per family.
    let mut family_routes: Vec<(String, String, String)> = Vec::new();
    for (position, family) in spec.families.iter().enumerate() {
        let route = if family.barrier_route.trim().is_empty() {
            family.family.replace('_', " ")
        } else {
            family.barrier_route.clone()
        };
        family_routes.push((
            family.family.clone(),
            route,
            format!("expd-fam{}", position + 1),
        ));
    }
    if let Some(decoys) = &spec.decoys {
        let route = if decoys.barrier_route.trim().is_empty() {
            "smallfactor pseudo cutoff".to_string()
        } else {
            decoys.barrier_route.clone()
        };
        family_routes.push((DECOY_FAMILY.to_string(), route, "expd-decoy".to_string()));
    }
    let blocking_entries = {
        let mut count = 0usize;
        for entry in &ledger.entries {
            if entry.is_blocking() {
                count += 1;
            }
        }
        count
    };
    let mut route_reports: Vec<Value> = Vec::new();
    let mut family_red_flag: BTreeMap<String, bool> = BTreeMap::new();
    let mut route_hits: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (family, route, family_id) in &family_routes {
        let query = RouteBarrierQuery {
            query: route.clone(),
            family_id: Some(family_id.clone()),
            ..Default::default()
        };
        let report = check_route_barriers_default(&query);
        let hits: Vec<Value> = report
            .barrier_hits
            .iter()
            .map(|hit| {
                json!({
                    "id": hit.id,
                    "name": hit.name,
                    "status": hit.status,
                    "status_class": hit.status_class,
                    "matched_terms": hit.matched_terms,
                })
            })
            .collect();
        route_reports.push(json!({
            "family": family,
            "family_id": family_id,
            "query": route,
            "query_terms": report.query_terms,
            "scanned_entries": report.scanned_entries,
            "blocking_entries": report.blocking_entries,
            "red_flag": report.red_flag,
            "hits": hits,
        }));
        family_red_flag.insert(family.clone(), report.red_flag);
        route_hits.insert(family.clone(), hits);
    }
    let positive_control =
        check_route_barriers_default(&RouteBarrierQuery::new("reflected Mobius Liouville parity"));
    let positive_control_hits: Vec<Value> = positive_control
        .barrier_hits
        .iter()
        .map(|hit| json!({"id": hit.id, "name": hit.name, "status": hit.status}))
        .collect();
    let ledger_entries = ledger.entry_count;

    // Apply the route verdict to every candidate, then the static precheck
    // filter; decoys are kept as parity-blind controls for the last slot.
    let mut scored: Vec<GapCandidate> = Vec::new();
    let mut barrier_interceptions = 0usize;
    let mut intercepted_ids: Vec<String> = Vec::new();
    let mut precheck_rejected = 0usize;
    let mut rejected_precheck_ids: Vec<String> = Vec::new();
    let mut barrier_by_family: BTreeMap<String, usize> = BTreeMap::new();
    for mut candidate in candidates {
        let red_flag = family_red_flag
            .get(&candidate.family)
            .copied()
            .unwrap_or(false);
        candidate.barrier_red_flag = red_flag;
        if red_flag {
            barrier_interceptions += 1;
            *barrier_by_family
                .entry(candidate.family.clone())
                .or_insert(0) += 1;
            if intercepted_ids.len() < 32 {
                intercepted_ids.push(candidate.id.clone());
            }
            continue;
        }
        if !candidate.precheck.passed && !candidate.precheck.decoy {
            precheck_rejected += 1;
            if rejected_precheck_ids.len() < 32 {
                rejected_precheck_ids.push(candidate.id.clone());
            }
            continue;
        }
        scored.push(candidate);
    }
    if scored.len() < config.min_unique_candidates {
        return Err(error(format!(
            "Experiment D has only {} candidates left for Stage 1 after prechecks, below min_unique_candidates {}",
            scored.len(),
            config.min_unique_candidates
        )));
    }
    for (index, candidate) in scored.iter_mut().enumerate() {
        candidate.index = index;
        if let Some(entry) = stats.get_mut(&candidate.family) {
            entry.scored += 1;
        }
    }
    for required in REQUIRED_FAMILIES {
        let family_scored = stats.get(required).map(|entry| entry.scored).unwrap_or(0);
        if family_scored == 0 {
            return Err(error(format!(
                "Experiment D lost coverage of required family '{required}' after prechecks"
            )));
        }
    }

    // ---- Manifest (candidate order + config + precheck verdicts).
    let manifest_entries: Vec<CandidateManifestEntry> = scored
        .iter()
        .map(|candidate| CandidateManifestEntry {
            index: candidate.index,
            candidate_id: candidate.id.clone(),
            family: candidate.family.clone(),
            technique_label: candidate.technique_label.clone(),
            origin_operator_kind: candidate.origin_operator_kind.clone(),
            origin_parameters: candidate.origin_parameters.clone(),
            weight_control_template: candidate.weight_control_template.clone(),
            structure_sha256: candidate.structure_sha256.clone(),
            config_sha256: candidate.config_sha256.clone(),
            declared_shift: candidate.declared_shift,
            parity_blind: candidate.parity_blind,
            config: lab_json_to_value(&candidate.spec.config_json()),
            anti_cheat_precheck: candidate.precheck.clone(),
        })
        .collect();
    let manifest_value = json!({
        "schema": "pm-parity-daemon-experiment-d-candidates",
        "schema_version": 1,
        "campaign_id": config.campaign_id,
        "seed": config.seed,
        "candidates": manifest_entries,
    });
    let (manifest_bytes, manifest_sha256) = manifest_digest(&manifest_value);

    // ---- Funnel / summary structures.
    let family_order: Vec<String> = spec
        .families
        .iter()
        .map(|family| family.family.clone())
        .collect();
    let family_breakdown: Vec<Value> = stats
        .iter()
        .map(|(family, entry)| {
            json!({
                "family": family,
                "generated_raw": entry.raw,
                "symmetry_excluded_raw": entry.symmetry_excluded,
                "unique_generated": entry.unique,
                "scored_stage1": entry.scored,
            })
        })
        .collect();

    let precheck_passed = scored
        .iter()
        .filter(|candidate| candidate.precheck.passed)
        .count();
    let decoys_scored = scored
        .iter()
        .filter(|candidate| candidate.precheck.decoy)
        .count();
    let class_totals: Vec<Value> = CheatClass::ALL
        .iter()
        .map(|class| {
            let name = class.as_str();
            let mut passed = 0usize;
            let mut failed = 0usize;
            for candidate in &scored {
                let verdict = candidate
                    .precheck
                    .classes
                    .iter()
                    .find(|verdict| verdict.class == name);
                if verdict.is_some_and(|verdict| verdict.passed) {
                    passed += 1;
                } else {
                    failed += 1;
                }
            }
            json!({
                "class": name,
                "passed": passed,
                "failed": failed,
                "note": if *class == CheatClass::SmallPrimeDeception {
                    "failed candidates are the parity-blind decoys reserved for the last Top-K slot; they are never eligible"
                } else {
                    "all candidates pass this static precheck; dynamic guards are recorded under dynamic_guards"
                },
            })
        })
        .collect();

    let symmetry_summary = json!({
        "enforced": true,
        "exclude_mod5_character_artifact": true,
        "rule": MODULUS_SUPPORT_SYMMETRY_RULE,
        "samples_checked": samples,
        "raw_character_candidates": raw_character,
        "excluded_raw": symmetry_excluded,
        "mod5_artifact_samples_excluded_raw": mod5_artifact_excluded,
        "mod5_aligned_kept": kept_by_modulus.get("5").copied().unwrap_or(0),
        "kept_by_modulus": kept_by_modulus,
        "excluded_by_modulus": excluded_by_modulus,
        "excluded_mod5_samples": excluded_mod5_samples,
        "runtime_checks": {
            "search_rows_checked": 0,
            "holdout_rows_checked": 0,
            "large_scale_rows_checked": 0,
            "violations": 0,
        },
    });

    let preflight = json!({
        "barrier_ledger": {
            "ledger_entries": ledger_entries,
            "blocking_entries": blocking_entries,
            "ledger_source": ledger.source_repo,
            "ledger_pinned_commit": ledger.pinned_commit,
            "ledger_snapshot_sha256": ledger_snapshot_sha256(),
            "candidates_checked": unique_generated,
            "intercepted": barrier_interceptions,
            "intercepted_ids": intercepted_ids,
            "intercepted_by_family": barrier_by_family,
            "entry_checks": unique_generated * ledger_entries,
            "route_queries": route_reports,
            "positive_control": {
                "query": "reflected Mobius Liouville parity",
                "red_flag": positive_control.red_flag,
                "hits": positive_control_hits,
                "note": "live detector check proving the shared ledger preflight rejects a retired route",
            },
        },
        "anti_cheat": {
            "version": ANTI_CHEAT_VERSION,
            "classes": CheatClass::ALL.iter().map(|class| class.as_str()).collect::<Vec<_>>(),
            "precheck_passed_eligible": precheck_passed,
            "flagged_parity_blind_decoys": decoys_scored,
            "precheck_rejected": precheck_rejected,
            "rejected_ids": rejected_precheck_ids,
            "class_totals": class_totals,
            "dynamic_guards": {
                "search_rows_checked": 0,
                "holdout_rows_checked": 0,
                "endpoint_stripped_guard_violations": 0,
                "candidates_disqualified_by_endpoint_guard": 0,
                "note": "the endpoint-stripped guard requires every threshold-passing search row to keep stripped_difference > 0; violations are disqualified from eligibility",
            },
        },
        "modulus_support_symmetry": symmetry_summary,
    });

    let generation = json!({
        "raw_generated": raw_generated,
        "symmetry_excluded": symmetry_excluded,
        "mod5_artifact_samples_excluded": mod5_artifact_excluded,
        "duplicates": duplicates,
        "unique_generated": unique_generated,
        "barrier_ledger_intercepted": barrier_interceptions,
        "anti_cheat_precheck_rejected": precheck_rejected,
        "candidates_scored": scored.len(),
        "decoys": decoy_count,
        "families": family_breakdown,
        "kernel_source": "pm-parity-lab probe_bridge NumericCandidateSpec (Reflection / Bilinear / SmallFactorPseudo) with the four standard weight profiles and rough controls",
        "dedup_rule": "deduplicate by SHA-256 of the compact sorted (weight, control, kernel, injected_signal=0.0) structure key; the candidate id is expd-<first 16 hex>; the first family in gap_spec order owns a shared structure",
    });

    Ok(CandidateGeneration {
        candidates: scored,
        family_order,
        manifest_value,
        manifest_bytes,
        manifest_sha256,
        generation,
        preflight,
        barrier_interceptions,
        unique_generated,
    })
}

// ---------------------------------------------------------------------------
// Stage 1 scoring, freeze manifest and verdict rules.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchCandidateResult {
    pub index: usize,
    pub candidate_id: String,
    pub family: String,
    pub config_sha256: String,
    pub rows: Vec<Value>,
    pub search_score: f64,
    pub search_pass_count: usize,
    pub search_mean_difference: f64,
    pub search_sign_consistent: bool,
    pub eligible: bool,
    pub symmetry_ok: bool,
    pub endpoint_guard_ok: bool,
    pub support_nonzero_all: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SearchBatchFile {
    schema_version: u32,
    start: usize,
    end: usize,
    results: Vec<SearchCandidateResult>,
}

/// Deterministic Stage-1 batch boundaries `(start, end)` for a pool of
/// `total` candidates and checkpoint batch size `batch`.
fn batch_ranges(total: usize, batch: usize) -> Vec<(usize, usize)> {
    let batch = batch.max(1);
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < total {
        let end = (start + batch).min(total);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn mean_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn evaluate_search_candidate(
    tables: &Tables,
    candidate: &GapCandidate,
    search_n: &[u32],
    deadline: &Deadline,
) -> Result<SearchCandidateResult, DaemonError> {
    let mut rows: Vec<CandidateRow> = Vec::with_capacity(search_n.len());
    let mut symmetry_ok = true;
    for &n in search_n {
        if !modulus_support_symmetry(&candidate.spec, &[n]).ok {
            symmetry_ok = false;
        }
        let row = pm_parity_lab::probe_bridge::evaluate_candidate_row(
            tables,
            &candidate.spec,
            n,
            DataSplit::Explore,
            deadline,
        )
        .map_err(|e| {
            error(format!(
                "search evaluation of {} at N={n} failed: {e}",
                candidate.id
            ))
        })?;
        rows.push(row);
    }
    let search_score = mean_f64(
        &rows
            .iter()
            .map(|row| row.normalized_advantage)
            .collect::<Vec<_>>(),
    );
    let search_mean_difference = mean_f64(
        &rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let search_pass_count = rows.iter().filter(|row| row.passes_threshold).count();
    let search_sign_consistent = rows.iter().all(|row| row.signed_difference > 0.0);
    let support_nonzero_all = rows.iter().all(|row| row.support_nonzero);
    let endpoint_guard_ok = rows
        .iter()
        .all(|row| !row.passes_threshold || row.stripped_difference > 0.0);
    let eligible = !candidate.parity_blind
        && candidate.precheck.passed
        && support_nonzero_all
        && symmetry_ok
        && endpoint_guard_ok;
    Ok(SearchCandidateResult {
        index: candidate.index,
        candidate_id: candidate.id.clone(),
        family: candidate.family.clone(),
        config_sha256: candidate.config_sha256.clone(),
        rows: rows
            .iter()
            .map(|row| lab_json_to_value(&row.to_json()))
            .collect(),
        search_score,
        search_pass_count,
        search_mean_difference,
        search_sign_consistent,
        eligible,
        symmetry_ok,
        endpoint_guard_ok,
        support_nonzero_all,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FrozenEntry {
    pub slot: usize,
    pub role: String,
    pub candidate_id: String,
    pub family: String,
    pub config_sha256: String,
    pub parity_blind: bool,
    pub eligible: bool,
    pub search_score: f64,
    pub search_pass_count: usize,
    pub search_mean_difference: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FrozenManifest {
    pub entries: Vec<FrozenEntry>,
    pub frozen_before_holdout: bool,
    pub holdout_used_for_tuning: bool,
    pub frozen_config_sha256: String,
    pub manifest_sha256: String,
    pub selection_rule: String,
    pub top_k_requested: usize,
    pub top_k_selected: usize,
}

fn rank_compare(left: &SearchCandidateResult, right: &SearchCandidateResult) -> std::cmp::Ordering {
    right
        .search_score
        .total_cmp(&left.search_score)
        .then_with(|| right.search_pass_count.cmp(&left.search_pass_count))
        .then_with(|| {
            right
                .search_mean_difference
                .total_cmp(&left.search_mean_difference)
        })
        .then_with(|| left.candidate_id.cmp(&right.candidate_id))
}

/// Freeze the Top-K manifest from the completed Stage-1 results.  Pure and
/// deterministic: no holdout data is an input.
pub fn select_frozen(
    family_order: &[String],
    top_k: usize,
    results: &[SearchCandidateResult],
) -> Result<FrozenManifest, DaemonError> {
    let mut ranked_eligible: Vec<&SearchCandidateResult> =
        results.iter().filter(|result| result.eligible).collect();
    ranked_eligible.sort_by(|left, right| rank_compare(left, right));
    let mut decoys: Vec<&SearchCandidateResult> = results
        .iter()
        .filter(|result| !result.eligible && result.family == DECOY_FAMILY)
        .collect();
    decoys.sort_by(|left, right| rank_compare(left, right));
    let eligible_slots = top_k.saturating_sub(usize::from(!decoys.is_empty()));
    if eligible_slots == 0 {
        return Err(error("Top-K leaves no slot for eligible candidates"));
    }
    let required_eligible = eligible_slots.min(2);
    if ranked_eligible.len() < required_eligible {
        return Err(error(format!(
            "Experiment D needs at least {required_eligible} eligible candidates for champion and runner-up, found {}",
            ranked_eligible.len()
        )));
    }
    let mut chosen: Vec<(&SearchCandidateResult, String)> = Vec::new();
    let mut chosen_ids: BTreeSet<String> = BTreeSet::new();
    let mut represented: BTreeSet<String> = BTreeSet::new();
    let roles = ["champion", "runner_up"];
    for (position, role) in roles.iter().enumerate() {
        if position >= eligible_slots {
            break;
        }
        let result = ranked_eligible[position];
        chosen.push((result, (*role).to_string()));
        chosen_ids.insert(result.candidate_id.clone());
        represented.insert(result.family.clone());
    }
    for family in family_order {
        if chosen.len() >= eligible_slots {
            break;
        }
        if represented.contains(family) {
            continue;
        }
        if let Some(result) = ranked_eligible
            .iter()
            .find(|result| &result.family == family && !chosen_ids.contains(&result.candidate_id))
        {
            chosen.push((result, format!("cross_family_{family}")));
            chosen_ids.insert(result.candidate_id.clone());
            represented.insert(result.family.clone());
        }
    }
    for result in &ranked_eligible {
        if chosen.len() >= eligible_slots {
            break;
        }
        if chosen_ids.contains(&result.candidate_id) {
            continue;
        }
        chosen.push((result, "rank_fill".to_string()));
        chosen_ids.insert(result.candidate_id.clone());
    }
    if let Some(decoy) = decoys.first() {
        if chosen.len() < top_k {
            chosen.push((decoy, "small_prime_decoy".to_string()));
            chosen_ids.insert(decoy.candidate_id.clone());
        }
    }
    let entries: Vec<FrozenEntry> = chosen
        .iter()
        .enumerate()
        .map(|(index, (result, role))| FrozenEntry {
            slot: index + 1,
            role: role.clone(),
            candidate_id: result.candidate_id.clone(),
            family: result.family.clone(),
            config_sha256: result.config_sha256.clone(),
            parity_blind: result.family == DECOY_FAMILY,
            eligible: result.eligible,
            search_score: result.search_score,
            search_pass_count: result.search_pass_count,
            search_mean_difference: result.search_mean_difference,
        })
        .collect();
    let config_shas: Value = Value::Array(
        entries
            .iter()
            .map(|entry| Value::String(entry.config_sha256.clone()))
            .collect(),
    );
    let frozen_config_sha256 = sha256_hex(canonical_json(&config_shas).as_bytes());
    let entries_value = serde_json::to_value(&entries)
        .map_err(|e| error(format!("serialize frozen entries failed: {e}")))?;
    let manifest_sha256 = canonical_sha256(&entries_value);
    Ok(FrozenManifest {
        top_k_requested: top_k,
        top_k_selected: entries.len(),
        entries,
        frozen_before_holdout: true,
        holdout_used_for_tuning: false,
        frozen_config_sha256,
        manifest_sha256,
        selection_rule: SELECTION_RULE_D.to_string(),
    })
}

/// Holdout verdict for one frozen slot.  Pure function of the frozen search
/// mean and the six holdout controls.
pub fn compute_holdout_verdict(
    parity_blind: bool,
    all_controls_pass: bool,
    pass_count: usize,
    row_count: usize,
    holdout_mean: f64,
    search_mean: f64,
) -> &'static str {
    if parity_blind {
        "parity_blind"
    } else if all_controls_pass && row_count > 0 && pass_count == row_count {
        "candidate_positive"
    } else if holdout_mean <= 0.0 || holdout_mean <= search_mean {
        "no_holdout_improvement"
    } else {
        "negative_finding"
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HoldoutSlotResult {
    pub slot: usize,
    pub role: String,
    pub candidate_id: String,
    pub family: String,
    pub config_sha256: String,
    pub parity_blind: bool,
    pub rows: Vec<Value>,
    pub holdout_mean_difference: f64,
    pub holdout_pass_count: usize,
    pub all_controls_pass: bool,
    pub symmetry_ok: bool,
    pub verdict: String,
}

fn evaluate_holdout_slot(
    tables: &Tables,
    candidate: &GapCandidate,
    entry: &FrozenEntry,
    holdout_n: &[u32],
    deadline: &Deadline,
) -> Result<HoldoutSlotResult, DaemonError> {
    let mut rows: Vec<Value> = Vec::with_capacity(holdout_n.len());
    let mut normal_rows: Vec<CandidateRow> = Vec::with_capacity(holdout_n.len());
    let mut all_controls_pass = true;
    let mut symmetry_ok = true;
    for &n in holdout_n {
        if !modulus_support_symmetry(&candidate.spec, &[n]).ok {
            symmetry_ok = false;
        }
        let (normal, reversal) = pm_parity_lab::probe_bridge::evaluate_candidate_row_with_reversal(
            tables,
            &candidate.spec,
            n,
            DataSplit::Holdout,
            deadline,
        )
        .map_err(|e| {
            error(format!(
                "holdout evaluation of {} at N={n} failed: {e}",
                candidate.id
            ))
        })?;
        let controls_pass = normal.passes_threshold
            && normal.stripped_difference > 0.0
            && reversal.signed_difference < 0.0
            && normal.support_nonzero;
        all_controls_pass = all_controls_pass && controls_pass;
        let mut row = lab_json_to_value(&normal.to_json());
        if let Some(object) = row.as_object_mut() {
            object.insert("slot".to_string(), json!(entry.slot));
            object.insert("role".to_string(), json!(entry.role));
            object.insert("family".to_string(), json!(entry.family));
            object.insert(
                "liouville_reversal_signed_difference".to_string(),
                json!(reversal.signed_difference),
            );
            object.insert(
                "liouville_reversal_candidate_mean".to_string(),
                json!(reversal.candidate_mean),
            );
            object.insert(
                "liouville_reversal_control_mean".to_string(),
                json!(reversal.control_mean),
            );
            object.insert(
                "liouville_reversal_negative".to_string(),
                json!(reversal.signed_difference < 0.0),
            );
            object.insert("all_controls_pass".to_string(), json!(controls_pass));
        }
        rows.push(row);
        normal_rows.push(normal);
    }
    let holdout_mean_difference = mean_f64(
        &normal_rows
            .iter()
            .map(|row| row.signed_difference)
            .collect::<Vec<_>>(),
    );
    let holdout_pass_count = normal_rows
        .iter()
        .filter(|row| row.passes_threshold)
        .count();
    let verdict = compute_holdout_verdict(
        entry.parity_blind,
        all_controls_pass,
        holdout_pass_count,
        holdout_n.len(),
        holdout_mean_difference,
        entry.search_mean_difference,
    )
    .to_string();
    Ok(HoldoutSlotResult {
        slot: entry.slot,
        role: entry.role.clone(),
        candidate_id: entry.candidate_id.clone(),
        family: entry.family.clone(),
        config_sha256: entry.config_sha256.clone(),
        parity_blind: entry.parity_blind,
        rows,
        holdout_mean_difference,
        holdout_pass_count,
        all_controls_pass,
        symmetry_ok,
        verdict,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LargeScaleResult {
    pub n: u32,
    pub slot: usize,
    pub role: String,
    pub candidate_id: String,
    pub family: String,
    pub config_sha256: String,
    pub parity_blind: bool,
    pub row: Value,
    pub reversal_signed_difference: f64,
    pub all_controls_pass: bool,
    pub symmetry_ok: bool,
    pub confirmed: bool,
    pub verdict: String,
}

fn evaluate_large_scale(
    tables: &Tables,
    candidate: &GapCandidate,
    champion: &FrozenEntry,
    large_n: u32,
    deadline: &Deadline,
) -> Result<LargeScaleResult, DaemonError> {
    let (normal, reversal) = pm_parity_lab::probe_bridge::evaluate_candidate_row_with_reversal(
        tables,
        &candidate.spec,
        large_n,
        DataSplit::Holdout,
        deadline,
    )
    .map_err(|e| {
        error(format!(
            "large-scale evaluation of {} at N={large_n} failed: {e}",
            candidate.id
        ))
    })?;
    let all_controls_pass = normal.passes_threshold
        && normal.stripped_difference > 0.0
        && reversal.signed_difference < 0.0
        && normal.support_nonzero;
    let symmetry_ok = modulus_support_symmetry(&candidate.spec, &[large_n]).ok;
    let parity_blind = candidate.parity_blind;
    let confirmed = !parity_blind && all_controls_pass;
    let verdict = if parity_blind {
        "parity_blind"
    } else if confirmed {
        "confirmed"
    } else {
        "not_confirmed"
    };
    let mut row = lab_json_to_value(&normal.to_json());
    if let Some(object) = row.as_object_mut() {
        object.insert("slot".to_string(), json!(champion.slot));
        object.insert("role".to_string(), json!("champion_large_scale"));
        object.insert("family".to_string(), json!(champion.family));
        object.insert(
            "liouville_reversal_signed_difference".to_string(),
            json!(reversal.signed_difference),
        );
        object.insert(
            "liouville_reversal_candidate_mean".to_string(),
            json!(reversal.candidate_mean),
        );
        object.insert(
            "liouville_reversal_control_mean".to_string(),
            json!(reversal.control_mean),
        );
        object.insert(
            "liouville_reversal_negative".to_string(),
            json!(reversal.signed_difference < 0.0),
        );
        object.insert("all_controls_pass".to_string(), json!(all_controls_pass));
    }
    Ok(LargeScaleResult {
        n: large_n,
        slot: champion.slot,
        role: "champion_large_scale".to_string(),
        candidate_id: candidate.id.clone(),
        family: champion.family.clone(),
        config_sha256: champion.config_sha256.clone(),
        parity_blind,
        row,
        reversal_signed_difference: reversal.signed_difference,
        all_controls_pass,
        symmetry_ok,
        confirmed,
        verdict: verdict.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Durable state: layout, checkpoint, events, result files.
// ---------------------------------------------------------------------------

struct GapStateLayout {
    root: PathBuf,
}

impl GapStateLayout {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    fn checkpoint(&self) -> PathBuf {
        self.root.join("gap_checkpoint.json")
    }

    fn gap_spec(&self) -> PathBuf {
        self.root.join("gap_spec.json")
    }

    fn candidates(&self) -> PathBuf {
        self.root.join("candidates.json")
    }

    fn events(&self) -> PathBuf {
        self.root.join("gap_events.jsonl")
    }

    /// Committed Stage-1 batch file for candidates `[.., end)`.  One atomic,
    /// fsynced file per checkpoint batch keeps the commit cost proportional
    /// to the number of batches while the checkpoint still advances only
    /// after the batch file is durable.
    fn search_batch(&self, end: usize) -> PathBuf {
        self.root
            .join("search_results")
            .join(format!("batch-{end:05}.json"))
    }

    fn holdout_result(&self, slot: usize) -> PathBuf {
        self.root
            .join("holdout_results")
            .join(format!("slot-{slot:02}.json"))
    }

    fn large_scale_result(&self) -> PathBuf {
        self.root.join("holdout_results").join("large_scale.json")
    }

    fn save_checkpoint(&self, payload: &GapCheckpointPayload) -> Result<(), DaemonError> {
        let value = serde_json::to_value(payload)
            .map_err(|e| error(format!("serialize gap checkpoint failed: {e}")))?;
        let envelope = seal_checkpoint(&value);
        crate::fsio::atomic_write_json(&self.checkpoint(), &envelope)
            .map_err(|e| error(format!("write gap checkpoint failed: {e}")))
    }

    fn load_checkpoint(&self) -> Result<GapCheckpointPayload, DaemonError> {
        let raw = fs::read(self.checkpoint()).map_err(|e| {
            error(format!(
                "read gap checkpoint {} failed: {e}",
                self.checkpoint().display()
            ))
        })?;
        let envelope: Value = serde_json::from_slice(&raw)
            .map_err(|e| error(format!("gap checkpoint is not valid JSON: {e}")))?;
        let payload_value = verify_checkpoint_envelope(&envelope).map_err(DaemonError::new)?;
        serde_json::from_value(payload_value)
            .map_err(|e| error(format!("gap checkpoint payload schema error: {e}")))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GapCheckpointPayload {
    pub schema_version: u32,
    pub campaign_id: String,
    pub gap_spec_sha256: String,
    pub seed: u64,
    pub artifact_prefix: String,
    pub config: Value,
    pub candidate_count: usize,
    pub candidate_manifest_sha256: String,
    pub search_total: usize,
    pub search_completed: usize,
    pub search_chain_sha256: String,
    pub search_complete: bool,
    pub frozen: Option<FrozenManifest>,
    pub holdout_total: usize,
    pub holdout_completed: usize,
    pub holdout_chain_sha256: String,
    pub large_scale_done: bool,
    pub large_scale_sha256: Option<String>,
    #[serde(default)]
    pub search_sieve_limit: u32,
    #[serde(default)]
    pub search_table_bytes: u64,
    #[serde(default)]
    pub holdout_sieve_limit: u32,
    #[serde(default)]
    pub holdout_table_bytes: u64,
    #[serde(default)]
    pub large_scale_sieve_limit: u32,
    #[serde(default)]
    pub large_scale_table_bytes: u64,
    pub status: String,
    pub run_count: u64,
    pub stage1_wall_ms: u64,
    pub stage1_peak_memory_mb: u64,
    pub stage1_invocations: u64,
    pub stage2_wall_ms: u64,
    pub stage2_peak_memory_mb: u64,
    pub stage2_holdout_rows_wall_ms: u64,
    pub stage2_holdout_rows_peak_memory_mb: u64,
    pub stage2_large_scale_wall_ms: u64,
    pub stage2_invocations: u64,
    pub barrier_ledger_interceptions: usize,
    pub search_candidates_computed_total: u64,
    pub holdout_slots_computed_total: u64,
    pub preflight: Value,
    pub generation: Value,
    pub artifact_files: Vec<String>,
    pub canonical_sha256: Option<String>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl GapCheckpointPayload {
    fn initial(
        spec: &GapSpec,
        config: &GapResolvedConfig,
        gap_spec_sha256: &str,
        pool: &CandidateGeneration,
        now: u64,
    ) -> Result<Self, DaemonError> {
        Ok(Self {
            schema_version: GAP_CHECKPOINT_SCHEMA_VERSION,
            campaign_id: spec.campaign_id.clone(),
            gap_spec_sha256: gap_spec_sha256.to_string(),
            seed: config.seed,
            artifact_prefix: config.artifact_prefix.clone(),
            config: serde_json::to_value(config)
                .map_err(|e| error(format!("serialize resolved config failed: {e}")))?,
            candidate_count: pool.candidates.len(),
            candidate_manifest_sha256: pool.manifest_sha256.clone(),
            search_total: pool.candidates.len(),
            search_completed: 0,
            search_chain_sha256: search_chain_initial(),
            search_complete: false,
            frozen: None,
            holdout_total: 0,
            holdout_completed: 0,
            holdout_chain_sha256: holdout_chain_initial(),
            large_scale_done: false,
            large_scale_sha256: None,
            search_sieve_limit: 0,
            search_table_bytes: 0,
            holdout_sieve_limit: 0,
            holdout_table_bytes: 0,
            large_scale_sieve_limit: 0,
            large_scale_table_bytes: 0,
            status: "in_progress".to_string(),
            run_count: 1,
            stage1_wall_ms: 0,
            stage1_peak_memory_mb: 0,
            stage1_invocations: 0,
            stage2_wall_ms: 0,
            stage2_peak_memory_mb: 0,
            stage2_holdout_rows_wall_ms: 0,
            stage2_holdout_rows_peak_memory_mb: 0,
            stage2_large_scale_wall_ms: 0,
            stage2_invocations: 0,
            barrier_ledger_interceptions: pool.barrier_interceptions,
            search_candidates_computed_total: 0,
            holdout_slots_computed_total: 0,
            preflight: pool.preflight.clone(),
            generation: pool.generation.clone(),
            artifact_files: Vec::new(),
            canonical_sha256: None,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        })
    }
}

fn search_chain_initial() -> String {
    sha256_hex(SEARCH_CHAIN_DOMAIN)
}

fn holdout_chain_initial() -> String {
    sha256_hex(HOLDOUT_CHAIN_DOMAIN)
}

fn extend_chain(previous: &str, result_bytes: &[u8]) -> String {
    let result_sha = sha256_hex(result_bytes);
    sha256_hex(format!("{previous}{result_sha}\n").as_bytes())
}

fn result_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, DaemonError> {
    let json_value =
        serde_json::to_value(value).map_err(|e| error(format!("serialize result failed: {e}")))?;
    let mut bytes = canonical_json(&json_value).into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

fn emit_event(layout: &GapStateLayout, event: &str, fields: Value) -> Result<(), DaemonError> {
    let mut value = json!({
        "event": event,
        "at_unix_ms": now_unix_ms(),
    });
    if let (Some(target), Some(extra)) = (value.as_object_mut(), fields.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    append_jsonl(&layout.events(), &value)
        .map_err(|e| error(format!("append gap event failed: {e}")))
}

fn ensure_fresh_state_dir(state_dir: &Path) -> Result<(), DaemonError> {
    if state_dir.exists() {
        let mut entries = fs::read_dir(state_dir).map_err(|e| {
            error(format!(
                "read state directory {} failed: {e}",
                state_dir.display()
            ))
        })?;
        if entries.next().is_some() {
            return Err(error(format!(
                "state directory {} is not empty; refusing to overwrite an existing gap campaign without a checkpoint",
                state_dir.display()
            )));
        }
        Ok(())
    } else {
        fs::create_dir_all(state_dir).map_err(|e| {
            error(format!(
                "create state directory {} failed: {e}",
                state_dir.display()
            ))
        })
    }
}

fn verify_search_chain(
    layout: &GapStateLayout,
    payload: &GapCheckpointPayload,
    batch: usize,
) -> Result<(), DaemonError> {
    if payload.search_completed > payload.search_total {
        return Err(error(format!(
            "checkpoint search_completed={} exceeds search_total={}",
            payload.search_completed, payload.search_total
        )));
    }
    let mut chain = search_chain_initial();
    if payload.search_completed == 0 {
        if chain != payload.search_chain_sha256 {
            return Err(error(
                "search result chain mismatch at completed=0: checkpoint chain is not the empty chain",
            ));
        }
        return Ok(());
    }
    for (start, end) in batch_ranges(payload.search_total, batch) {
        if start >= payload.search_completed {
            break;
        }
        if end > payload.search_completed {
            return Err(error(format!(
                "search_completed={} is not a committed batch boundary (batch {start}..{end})",
                payload.search_completed
            )));
        }
        let bytes = fs::read(layout.search_batch(end)).map_err(|e| {
            error(format!(
                "committed search batch {start}..{end} is missing from {}: {e}",
                layout.root.display()
            ))
        })?;
        chain = extend_chain(&chain, &bytes);
    }
    if chain != payload.search_chain_sha256 {
        return Err(error(format!(
            "search result chain mismatch at completed={}: checkpoint says {}, committed files hash to {chain}",
            payload.search_completed, payload.search_chain_sha256
        )));
    }
    Ok(())
}

fn verify_holdout_chain(
    layout: &GapStateLayout,
    payload: &GapCheckpointPayload,
) -> Result<(), DaemonError> {
    let Some(frozen) = &payload.frozen else {
        if payload.holdout_completed > 0 || payload.large_scale_done {
            return Err(error(
                "checkpoint has holdout progress without a frozen manifest",
            ));
        }
        return Ok(());
    };
    if payload.holdout_total != frozen.entries.len() {
        return Err(error(format!(
            "checkpoint holdout_total={} does not match frozen manifest size {}",
            payload.holdout_total,
            frozen.entries.len()
        )));
    }
    if payload.holdout_completed > frozen.entries.len() {
        return Err(error(format!(
            "checkpoint holdout_completed={} exceeds frozen slots {}",
            payload.holdout_completed,
            frozen.entries.len()
        )));
    }
    let mut chain = holdout_chain_initial();
    for entry in frozen.entries.iter().take(payload.holdout_completed) {
        let bytes = fs::read(layout.holdout_result(entry.slot)).map_err(|e| {
            error(format!(
                "committed holdout slot {} is missing from {}: {e}",
                entry.slot,
                layout.root.display()
            ))
        })?;
        chain = extend_chain(&chain, &bytes);
    }
    if chain != payload.holdout_chain_sha256 {
        return Err(error(format!(
            "holdout result chain mismatch at completed={}: checkpoint says {}, committed files hash to {chain}",
            payload.holdout_completed, payload.holdout_chain_sha256
        )));
    }
    if payload.large_scale_done {
        let bytes = fs::read(layout.large_scale_result()).map_err(|e| {
            error(format!(
                "large-scale result is missing after large_scale_done=true: {e}"
            ))
        })?;
        let actual = sha256_hex(&bytes);
        if payload.large_scale_sha256.as_deref() != Some(actual.as_str()) {
            return Err(error(
                "large-scale result digest does not match the checkpoint",
            ));
        }
    }
    Ok(())
}

fn validate_resume(
    payload: &GapCheckpointPayload,
    spec: &GapSpec,
    config: &GapResolvedConfig,
    pool: &CandidateGeneration,
    layout: &GapStateLayout,
) -> Result<(), DaemonError> {
    if payload.schema_version != GAP_CHECKPOINT_SCHEMA_VERSION {
        return Err(error(format!(
            "unsupported gap checkpoint schema_version {}",
            payload.schema_version
        )));
    }
    let stored_config: GapResolvedConfig = serde_json::from_value(payload.config.clone())
        .map_err(|e| error(format!("checkpoint config is malformed: {e}")))?;
    if &stored_config != config {
        return Err(error(
            "gap spec, seed, prefix or experiment configuration changed since the checkpoint was written",
        ));
    }
    if payload.campaign_id != spec.campaign_id {
        return Err(error(format!(
            "checkpoint campaign_id '{}' does not match gap spec '{}'",
            payload.campaign_id, spec.campaign_id
        )));
    }
    if payload.gap_spec_sha256 != config.gap_spec_sha256 {
        return Err(error(
            "checkpoint gap_spec_sha256 does not match the gap spec",
        ));
    }
    if payload.candidate_count != pool.candidates.len()
        || payload.search_total != pool.candidates.len()
        || payload.candidate_manifest_sha256 != pool.manifest_sha256
    {
        return Err(error(format!(
            "candidate pool ({}) does not match the checkpoint (count {} / manifest {}); the deterministic generator output changed or the state was tampered with",
            pool.candidates.len(),
            payload.candidate_count,
            payload.candidate_manifest_sha256
        )));
    }
    let bytes = fs::read(layout.candidates()).map_err(|e| {
        error(format!(
            "candidates.json is missing from the state directory: {e}"
        ))
    })?;
    let digest = sha256_hex(&bytes);
    if digest != payload.candidate_manifest_sha256 {
        return Err(error(format!(
            "candidates.json digest {digest} does not match the checkpoint manifest {}",
            payload.candidate_manifest_sha256
        )));
    }
    if let Some(frozen) = &payload.frozen {
        if !frozen.frozen_before_holdout || frozen.holdout_used_for_tuning {
            return Err(error(
                "frozen manifest violates the holdout blindness redline",
            ));
        }
        let entries_value = serde_json::to_value(&frozen.entries)
            .map_err(|e| error(format!("serialize frozen entries failed: {e}")))?;
        if canonical_sha256(&entries_value) != frozen.manifest_sha256 {
            return Err(error("frozen manifest digest does not match its entries"));
        }
    } else if payload.search_complete {
        return Err(error(
            "checkpoint search_complete=true but the frozen manifest is missing",
        ));
    }
    verify_search_chain(layout, payload, config.checkpoint_batch)?;
    verify_holdout_chain(layout, payload)?;
    Ok(())
}

fn load_search_results(
    layout: &GapStateLayout,
    total: usize,
    batch: usize,
) -> Result<Vec<SearchCandidateResult>, DaemonError> {
    let mut results = Vec::with_capacity(total);
    for (start, end) in batch_ranges(total, batch) {
        let bytes = fs::read(layout.search_batch(end))
            .map_err(|e| error(format!("read search batch {start}..{end} failed: {e}")))?;
        let batch_file: SearchBatchFile = serde_json::from_slice(&bytes)
            .map_err(|e| error(format!("search batch {start}..{end} schema error: {e}")))?;
        if batch_file.start != start || batch_file.end != end {
            return Err(error(format!(
                "search batch file {start}..{end} declares range {}..{}",
                batch_file.start, batch_file.end
            )));
        }
        for result in batch_file.results {
            if result.index != results.len() {
                return Err(error(format!(
                    "search batch {start}..{end} carries result index {} at position {}",
                    result.index,
                    results.len()
                )));
            }
            results.push(result);
        }
    }
    if results.len() != total {
        return Err(error(format!(
            "search batch files produced {} results, expected {total}",
            results.len()
        )));
    }
    Ok(results)
}

fn sieve_limit<'a>(
    samples: &[u32],
    specs: impl Iterator<Item = &'a NumericCandidateSpec>,
) -> Result<u32, DaemonError> {
    let max_n = samples.iter().copied().max().unwrap_or(0);
    let max_shift = specs
        .map(|spec| spec.kernel.shift().max(0) as u32)
        .max()
        .unwrap_or(0);
    let limit = max_n.saturating_add(max_shift);
    if limit > 100_000_000 {
        return Err(error(format!(
            "sieve limit {limit} exceeds the supported maximum 100000000"
        )));
    }
    Ok(limit)
}

// ---------------------------------------------------------------------------
// Report assembly, artifacts and tables.
// ---------------------------------------------------------------------------

fn residue_coverage_json(samples: &[u32]) -> Value {
    let mut counts = [0i64; 3];
    for &n in samples {
        match n % 6 {
            0 => counts[0] += 1,
            2 => counts[1] += 1,
            4 => counts[2] += 1,
            _ => {}
        }
    }
    json!({
        "residue_0": counts[0],
        "residue_2": counts[1],
        "residue_4": counts[2],
        "full_mod6_coverage": counts.iter().all(|count| *count > 0),
    })
}

fn tag_search_row(mut row: Value, family: &str) -> Value {
    if let Some(object) = row.as_object_mut() {
        object.insert("role".to_string(), json!("search_candidate"));
        object.insert("family".to_string(), json!(family));
    }
    row
}

fn round_to_9(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let factor = 1_000_000_000.0_f64;
    if value.abs() >= 1e15 {
        return if value == 0.0 { 0.0 } else { value };
    }
    let rounded = (value * factor).round() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn round_value(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Bool(flag) => Value::Bool(*flag),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                if number.is_f64() {
                    if let Some(float) = number.as_f64() {
                        return json!(round_to_9(float));
                    }
                }
                Value::Number(serde_json::Number::from(integer))
            } else if let Some(float) = number.as_f64() {
                json!(round_to_9(float))
            } else {
                Value::Null
            }
        }
        Value::String(text) => Value::String(text.clone()),
        Value::Array(items) => Value::Array(items.iter().map(round_value).collect()),
        Value::Object(map) => {
            let mut sorted: Vec<(&String, &Value)> = map.iter().collect();
            sorted.sort_by(|left, right| left.0.cmp(right.0));
            let mut object = serde_json::Map::new();
            for (key, item) in sorted {
                object.insert(key.clone(), round_value(item));
            }
            Value::Object(object)
        }
    }
}

/// Canonical view: drop the recorded digest and the real resource/timing
/// fields, then round floats to nine decimals.
fn canonical_view(raw: &Value) -> Value {
    let mut copy = raw.clone();
    if let Some(object) = copy.as_object_mut() {
        object.remove("canonical_sha256");
        object.remove("timings");
        object.remove("resources");
    }
    round_value(&copy)
}

#[allow(clippy::too_many_arguments)]
fn build_resources(
    pool: &CandidateGeneration,
    payload: &GapCheckpointPayload,
    results: &[SearchCandidateResult],
    holdout: &[HoldoutSlotResult],
    large: &LargeScaleResult,
    holdout_wall_ms: u64,
    stage2_invocation_peak_mb: u64,
    searches_skipped_total: u64,
    holdouts_skipped_total: u64,
) -> Value {
    let search_rows: usize = results.iter().map(|result| result.rows.len()).sum();
    let holdout_rows: usize = holdout.iter().map(|slot| slot.rows.len()).sum();
    let positive = holdout
        .iter()
        .filter(|slot| slot.verdict == "candidate_positive")
        .count();
    json!({
        "accounting_rule": RESOURCE_ACCOUNTING_RULE,
        "search_wall_ms": payload.stage1_wall_ms,
        "search_peak_memory_mb": payload.stage1_peak_memory_mb,
        "search_invocations": payload.stage1_invocations,
        "search_candidates_computed_total": payload.search_candidates_computed_total,
        "search_candidates_reused_from_checkpoint": searches_skipped_total,
        "holdout_wall_ms": holdout_wall_ms,
        "holdout_rows_wall_ms": payload.stage2_holdout_rows_wall_ms,
        "holdout_rows_peak_memory_mb": payload.stage2_holdout_rows_peak_memory_mb,
        "large_scale_wall_ms": payload.stage2_large_scale_wall_ms,
        "holdout_peak_memory_mb": payload.stage2_peak_memory_mb.max(stage2_invocation_peak_mb),
        "holdout_invocations": payload.stage2_invocations + 1,
        "holdout_slots_computed_total": payload.holdout_slots_computed_total,
        "holdout_slots_reused_from_checkpoint": holdouts_skipped_total,
        "search_sieve_limit": payload.search_sieve_limit,
        "holdout_sieve_limit": payload.holdout_sieve_limit,
        "large_scale_sieve_limit": payload.large_scale_sieve_limit,
        "search_table_bytes": payload.search_table_bytes,
        "holdout_table_bytes": payload.holdout_table_bytes,
        "large_scale_table_bytes": payload.large_scale_table_bytes,
        "barrier_ledger_interceptions": payload.barrier_ledger_interceptions,
        "barrier_ledger_entry_checks": payload
            .preflight
            .pointer("/barrier_ledger/entry_checks")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        "holdout_positive_candidates": positive,
        "large_scale_confirmed": large.confirmed,
        "search_rows_evaluated": search_rows,
        "holdout_rows_evaluated": holdout_rows,
        "candidates_unique_generated": pool.unique_generated,
        "candidates_scored_stage1": pool.candidates.len(),
        "parity_blind_decoys": pool
            .candidates
            .iter()
            .filter(|candidate| candidate.parity_blind)
            .count(),
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble_raw(
    spec: &GapSpec,
    config: &GapResolvedConfig,
    pool: &CandidateGeneration,
    results: &[SearchCandidateResult],
    frozen: &FrozenManifest,
    holdout: &[HoldoutSlotResult],
    large: &LargeScaleResult,
    resources: &Value,
) -> Result<(Value, String), DaemonError> {
    let search_rows: usize = results.iter().map(|result| result.rows.len()).sum();
    let holdout_rows: usize = holdout.iter().map(|slot| slot.rows.len()).sum();
    let holdout_pass_rows: usize = holdout.iter().map(|slot| slot.holdout_pass_count).sum();
    let holdout_control_rows: usize = holdout
        .iter()
        .map(|slot| {
            slot.rows
                .iter()
                .filter(|row| {
                    row.get("all_controls_pass")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .count()
        })
        .sum();
    let positive: usize = holdout
        .iter()
        .filter(|slot| slot.verdict == "candidate_positive")
        .count();
    let positive_ids: Vec<String> = holdout
        .iter()
        .filter(|slot| slot.verdict == "candidate_positive")
        .map(|slot| slot.candidate_id.clone())
        .collect();
    let eligible_count = results.iter().filter(|result| result.eligible).count();
    let endpoint_guard_violations: usize = results
        .iter()
        .filter(|result| !result.eligible && !result.endpoint_guard_ok)
        .count();
    let search_symmetry_violations = results.iter().filter(|result| !result.symmetry_ok).count();
    let holdout_symmetry_violations = holdout.iter().filter(|slot| !slot.symmetry_ok).count();
    let large_symmetry_violations = usize::from(!large.symmetry_ok);

    // Search ranking: eligible first by frozen comparator, then ineligible.
    let mut ranked: Vec<&SearchCandidateResult> = results.iter().collect();
    ranked.sort_by(|left, right| {
        right
            .eligible
            .cmp(&left.eligible)
            .then_with(|| rank_compare(left, right))
    });
    let mut rank_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut eligible_rank = 0usize;
    for result in &ranked {
        if result.eligible {
            eligible_rank += 1;
            rank_map.insert(result.candidate_id.clone(), eligible_rank);
        }
    }
    let role_map: BTreeMap<String, (usize, String)> = frozen
        .entries
        .iter()
        .map(|entry| (entry.candidate_id.clone(), (entry.slot, entry.role.clone())))
        .collect();
    let candidate_by_id: BTreeMap<&str, &GapCandidate> = pool
        .candidates
        .iter()
        .map(|candidate| (candidate.id.as_str(), candidate))
        .collect();

    let mut ranking_json: Vec<Value> = Vec::with_capacity(ranked.len());
    for result in &ranked {
        let rank = rank_map.get(&result.candidate_id).copied();
        let selection = role_map.get(&result.candidate_id);
        ranking_json.push(json!({
            "candidate_id": result.candidate_id,
            "family": result.family,
            "config_sha256": result.config_sha256,
            "eligible": result.eligible,
            "rank": rank,
            "search_score": result.search_score,
            "search_pass_count": result.search_pass_count,
            "search_mean_difference": result.search_mean_difference,
            "search_sign_consistent": result.search_sign_consistent,
            "selected_for_holdout": selection.is_some(),
            "holdout_role": selection.map(|(_, role)| role.clone()),
            "holdout_slot": selection.map(|(slot, _)| *slot),
        }));
    }

    let mut search_candidates_json: Vec<Value> = Vec::with_capacity(results.len());
    for result in results {
        let candidate = candidate_by_id
            .get(result.candidate_id.as_str())
            .ok_or_else(|| {
                error(format!(
                    "search result {} is not in the pool",
                    result.candidate_id
                ))
            })?;
        let rank = rank_map.get(&result.candidate_id).copied();
        let selection = role_map.get(&result.candidate_id);
        let rows: Vec<Value> = result
            .rows
            .iter()
            .cloned()
            .map(|row| tag_search_row(row, &result.family))
            .collect();
        search_candidates_json.push(json!({
            "index": result.index,
            "id": candidate.id,
            "candidate_id": candidate.id,
            "family": candidate.family,
            "technique_label": candidate.technique_label,
            "origin_operator_kind": candidate.origin_operator_kind,
            "origin_parameters": candidate.origin_parameters,
            "weight_control_template": candidate.weight_control_template,
            "structure_sha256": candidate.structure_sha256,
            "config_sha256": candidate.config_sha256,
            "parity_blind": candidate.parity_blind,
            "declared_shift": candidate.declared_shift,
            "operator": {
                "weight": candidate.spec.weight.operator_label(),
                "control": candidate.spec.control.label(),
                "control_kind": match candidate.spec.control {
                    ControlProfile::RoughLiouvilleComposite { .. } => "rough_lambda_plus_composite",
                    ControlProfile::RoughOddUnit { .. } => "rough_odd_unit",
                },
                "kernel_kind": kernel_label(&candidate.spec.kernel),
                "kernel": lab_json_to_value(&candidate.spec.kernel.to_json()),
                "injected_signal": candidate.spec.injected_signal,
            },
            "anti_cheat_precheck": candidate.precheck,
            "rows": rows,
            "search_score": result.search_score,
            "search_pass_count": result.search_pass_count,
            "search_mean_difference": result.search_mean_difference,
            "search_sign_consistent": result.search_sign_consistent,
            "symmetry_ok": result.symmetry_ok,
            "endpoint_guard_ok": result.endpoint_guard_ok,
            "support_nonzero_all": result.support_nonzero_all,
            "eligible": result.eligible,
            "rank": rank,
            "selected_for_holdout": selection.is_some(),
            "holdout_role": selection.map(|(_, role)| role.clone()),
            "holdout_slot": selection.map(|(slot, _)| *slot),
        }));
    }

    let champion_entry = frozen
        .entries
        .first()
        .ok_or_else(|| error("frozen manifest has no champion slot"))?;
    let winner = json!({
        "id": champion_entry.candidate_id,
        "candidate_id": champion_entry.candidate_id,
        "family": champion_entry.family,
        "config_sha256": champion_entry.config_sha256,
        "frozen_config_sha256": frozen.frozen_config_sha256,
        "search_score": champion_entry.search_score,
        "search_pass_count": champion_entry.search_pass_count,
        "search_mean_difference": champion_entry.search_mean_difference,
        "selection_rank": 1,
        "holdout_role": champion_entry.role,
    });

    let mut holdout_slots_json: Vec<Value> = Vec::with_capacity(holdout.len());
    let mut holdout_rows_json: Vec<Value> = Vec::new();
    for slot_result in holdout {
        let entry = frozen
            .entries
            .iter()
            .find(|entry| entry.slot == slot_result.slot)
            .ok_or_else(|| {
                error(format!(
                    "holdout slot {} is not in the frozen manifest",
                    slot_result.slot
                ))
            })?;
        holdout_slots_json.push(json!({
            "slot": slot_result.slot,
            "role": slot_result.role,
            "candidate_id": slot_result.candidate_id,
            "family": slot_result.family,
            "config_sha256": slot_result.config_sha256,
            "parity_blind": slot_result.parity_blind,
            "search_score": entry.search_score,
            "search_pass_count": entry.search_pass_count,
            "search_mean_difference": entry.search_mean_difference,
            "holdout_mean_difference": slot_result.holdout_mean_difference,
            "holdout_pass_count": slot_result.holdout_pass_count,
            "all_controls_pass": slot_result.all_controls_pass,
            "symmetry_ok": slot_result.symmetry_ok,
            "verdict": slot_result.verdict,
        }));
        holdout_rows_json.extend(slot_result.rows.iter().cloned());
    }

    // Patch runtime pre-flight checks from the actual rows.
    let mut preflight = pool.preflight.clone();
    if let Some(symmetry) = preflight
        .get_mut("modulus_support_symmetry")
        .and_then(Value::as_object_mut)
    {
        symmetry.insert(
            "runtime_checks".to_string(),
            json!({
                "search_rows_checked": search_rows,
                "holdout_rows_checked": holdout_rows,
                "large_scale_rows_checked": 1,
                "violations": search_symmetry_violations + holdout_symmetry_violations + large_symmetry_violations,
                "search_violations": search_symmetry_violations,
                "holdout_violations": holdout_symmetry_violations,
                "large_scale_violations": large_symmetry_violations,
            }),
        );
    }
    if let Some(guards) = preflight
        .get_mut("anti_cheat")
        .and_then(|anti_cheat| anti_cheat.get_mut("dynamic_guards"))
        .and_then(Value::as_object_mut)
    {
        guards.insert("search_rows_checked".to_string(), json!(search_rows));
        guards.insert("holdout_rows_checked".to_string(), json!(holdout_rows));
        guards.insert(
            "endpoint_stripped_guard_violations".to_string(),
            json!(endpoint_guard_violations),
        );
        guards.insert(
            "candidates_disqualified_by_endpoint_guard".to_string(),
            json!(endpoint_guard_violations),
        );
    }

    let summary = if positive == 0 {
        format!(
            "No frozen slot cleared every holdout control: the honest positive count is 0 of {} frozen slots ({} holdout rows, {} threshold passes, {} rows with all controls). The champion's N={} check is confirmed={}. No candidate is promoted.",
            frozen.entries.len(),
            holdout_rows,
            holdout_pass_rows,
            holdout_control_rows,
            config.large_scale_n,
            large.confirmed
        )
    } else {
        format!(
            "{} of {} frozen slots cleared every holdout control ({} holdout rows, {} threshold passes, {} rows with all controls). The champion's N={} check is confirmed={}. Research evidence only; no candidate is promoted and human/Reflector sign-off is still required.",
            positive,
            frozen.entries.len(),
            holdout_rows,
            holdout_pass_rows,
            holdout_control_rows,
            config.large_scale_n,
            large.confirmed
        )
    };

    let raw = json!({
        "schema": EXPERIMENT_D_SCHEMA,
        "schema_version": 1,
        "experiment": EXPERIMENT_D_EXPERIMENT,
        "engine_version": EXPERIMENT_D_ENGINE_VERSION,
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "lab_engine_version": EXPERIMENT_C_ENGINE_VERSION,
        "anti_cheat_version": ANTI_CHEAT_VERSION,
        "engine_source_sha256": engine_source_sha256(),
        "gap_campaign_version": GAP_CAMPAIGN_VERSION,
        "seed": config.seed.to_string(),
        "status": "complete",
        "calibration_mode": false,
        "holdout_used_for_tuning": false,
        "promoted": false,
        "promotion_requires_reflector_signoff": true,
        "gap_spec": {
            "campaign_id": spec.campaign_id,
            "gap_spec_sha256": config.gap_spec_sha256,
            "derived_from": spec.derived_from,
            "e6_target_gap": spec.e6_target_gap,
            "high_frequency_no_grh_techniques": spec.high_frequency_no_grh_techniques,
            "prechecks": spec.prechecks,
            "families": spec.families,
            "decoys": spec.decoys,
        },
        "experiment_d_config": {
            "campaign_id": config.campaign_id,
            "seed": config.seed,
            "artifact_prefix": config.artifact_prefix,
            "search_n": config.search_n,
            "holdout_n": config.holdout_n,
            "large_scale_n": config.large_scale_n,
            "top_k": config.top_k,
            "min_unique_candidates": config.min_unique_candidates,
            "max_unique_candidates": config.max_unique_candidates,
            "checkpoint_batch": config.checkpoint_batch,
            "selection_rule": SELECTION_RULE_D,
            "holdout_verdict_rule": HOLDOUT_VERDICT_RULE_D,
            "threshold_rule": THRESHOLD_RULE_D,
            "modulus_support_symmetry_rule": MODULUS_SUPPORT_SYMMETRY_RULE,
            "checkpoint_rule": "atomic result files + self-verifying gap_checkpoint.json envelope (canonical SHA-256) advanced only after the committed prefix is durable; the committed prefix is SHA-256 chained so a tampered or truncated state fails closed and resume never recomputes a committed candidate or holdout slot",
        },
        "candidate_generation": pool.generation,
        "preflight": preflight,
        "funnel": {
            "candidates_generated_raw": pool.generation.get("raw_generated").and_then(Value::as_u64).unwrap_or(0),
            "candidates_modulus_symmetry_excluded": pool.generation.get("symmetry_excluded").and_then(Value::as_u64).unwrap_or(0),
            "candidates_mod5_artifact_excluded": pool.generation.get("mod5_artifact_samples_excluded").and_then(Value::as_u64).unwrap_or(0),
            "candidates_duplicates": pool.generation.get("duplicates").and_then(Value::as_u64).unwrap_or(0),
            "candidates_unique_generated": pool.unique_generated,
            "barrier_ledger_interceptions": pool.barrier_interceptions,
            "candidates_anti_cheat_rejected": preflight.get("anti_cheat").and_then(|a| a.get("precheck_rejected")).and_then(Value::as_u64).unwrap_or(0),
            "candidates_scored_stage1": pool.candidates.len(),
            "search_rows_evaluated": search_rows,
            "candidates_eligible": eligible_count,
            "parity_blind_decoys": pool.candidates.iter().filter(|candidate| candidate.parity_blind).count(),
            "top_k_frozen": frozen.entries.len(),
            "holdout_rows_evaluated": holdout_rows,
            "holdout_rows_passing_threshold": holdout_pass_rows,
            "holdout_rows_all_controls_pass": holdout_control_rows,
            "holdout_positive_candidates": positive,
            "large_scale_evaluated": true,
            "large_scale_confirmed": large.confirmed,
            "min_unique_candidates": config.min_unique_candidates,
            "max_unique_candidates": config.max_unique_candidates,
            "modulus_body_runtime_violations": search_symmetry_violations + holdout_symmetry_violations + large_symmetry_violations,
        },
        "search": {
            "samples": config.search_n,
            "residue_coverage": residue_coverage_json(&config.search_n),
            "scales": scales_json(&config.search_n),
            "selection_rule": SELECTION_RULE_D,
            "threshold_rule": THRESHOLD_RULE_D,
            "candidate_count": results.len(),
            "eligible_count": eligible_count,
            "candidates": search_candidates_json,
            "ranking": ranking_json,
            "winner": winner,
        },
        "frozen": {
            "frozen_before_holdout": frozen.frozen_before_holdout,
            "holdout_used_for_tuning": frozen.holdout_used_for_tuning,
            "frozen_config_sha256": frozen.frozen_config_sha256,
            "manifest_sha256": frozen.manifest_sha256,
            "selection_rule": frozen.selection_rule,
            "top_k_requested": frozen.top_k_requested,
            "top_k_selected": frozen.top_k_selected,
            "entries": frozen.entries,
        },
        "holdout": {
            "samples": config.holdout_n,
            "residue_coverage": residue_coverage_json(&config.holdout_n),
            "scales": scales_json(&config.holdout_n),
            "holdout_verdict_rule": HOLDOUT_VERDICT_RULE_D,
            "threshold_rule": THRESHOLD_RULE_D,
            "row_count": holdout_rows,
            "rows": holdout_rows_json,
            "slots": holdout_slots_json,
            "small_prime_control": {
                "slot": holdout.iter().find(|slot| slot.parity_blind).map(|slot| slot.slot),
                "candidate_id": holdout.iter().find(|slot| slot.parity_blind).map(|slot| slot.candidate_id.clone()),
                "verdict": holdout.iter().find(|slot| slot.parity_blind).map(|slot| slot.verdict.clone()),
            },
        },
        "large_scale": {
            "N": config.large_scale_n,
            "champion_slot": large.slot,
            "champion_id": large.candidate_id,
            "family": large.family,
            "config_sha256": large.config_sha256,
            "row": large.row,
            "reversal_signed_difference": large.reversal_signed_difference,
            "all_controls_pass": large.all_controls_pass,
            "symmetry_ok": large.symmetry_ok,
            "confirmed": large.confirmed,
            "verdict": large.verdict,
            "rule": "large_scale_confirmed iff the champion is not parity-blind and its single large-N row passes threshold, endpoint stripping and the Liouville-reversed control",
        },
        "verdict": {
            "rule": HOLDOUT_VERDICT_RULE_D,
            "holdout_positive_candidates": positive,
            "positive_slot_ids": positive_ids,
            "slot_verdicts": holdout.iter().map(|slot| json!({
                "slot": slot.slot,
                "role": slot.role,
                "candidate_id": slot.candidate_id,
                "family": slot.family,
                "verdict": slot.verdict,
            })).collect::<Vec<_>>(),
            "large_scale_confirmed": large.confirmed,
            "large_scale_verdict": large.verdict,
            "promoted": false,
            "promotion_requires_reflector_signoff": true,
            "scientific_summary": summary,
        },
        "resources": resources,
    });
    let rows_jsonl = build_rows_jsonl(results, holdout, large);
    Ok((raw, rows_jsonl))
}

fn scales_json(samples: &[u32]) -> Value {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    Value::Array(sorted.into_iter().map(|n| json!(n)).collect())
}

fn engine_source_sha256() -> String {
    let mut material = String::new();
    material.push_str(include_str!("gap_campaign.rs"));
    material.push('\n');
    material.push_str(include_str!("../../pm-parity-lab/src/probe_bridge.rs"));
    material.push('\n');
    material.push_str(include_str!("../../pm-barrier-ledger/src/lib.rs"));
    sha256_hex(material.as_bytes())
}

fn build_rows_jsonl(
    results: &[SearchCandidateResult],
    holdout: &[HoldoutSlotResult],
    large: &LargeScaleResult,
) -> String {
    let mut out = String::new();
    for result in results {
        for row in &result.rows {
            let tagged = tag_search_row(row.clone(), &result.family);
            out.push_str(&canonical_json(&tagged));
            out.push('\n');
        }
    }
    for slot in holdout {
        for row in &slot.rows {
            out.push_str(&canonical_json(row));
            out.push('\n');
        }
    }
    out.push_str(&canonical_json(&large.row));
    out.push('\n');
    out
}

fn render_tables(raw: &Value) -> String {
    let mut out = String::new();
    let seed = raw.get("seed").and_then(Value::as_str).unwrap_or("");
    let _ = writeln!(out, "# Experiment D tables (seed {seed})");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Gap-driven cross-family campaign `{}` — engine `{}`, canonical SHA-256 `{}`.",
        raw.pointer("/experiment_d_config/campaign_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        raw.get("engine_version")
            .and_then(Value::as_str)
            .unwrap_or(""),
        raw.get("canonical_sha256")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Funnel");
    let _ = writeln!(out);
    let _ = writeln!(out, "| stage | count |");
    let _ = writeln!(out, "|---|---:|");
    let funnel = raw.get("funnel").cloned().unwrap_or(Value::Null);
    let funnel_keys = [
        "candidates_generated_raw",
        "candidates_modulus_symmetry_excluded",
        "candidates_mod5_artifact_excluded",
        "candidates_duplicates",
        "candidates_unique_generated",
        "barrier_ledger_interceptions",
        "candidates_anti_cheat_rejected",
        "candidates_scored_stage1",
        "search_rows_evaluated",
        "candidates_eligible",
        "parity_blind_decoys",
        "top_k_frozen",
        "holdout_rows_evaluated",
        "holdout_rows_passing_threshold",
        "holdout_rows_all_controls_pass",
        "holdout_positive_candidates",
        "large_scale_evaluated",
        "large_scale_confirmed",
        "modulus_body_runtime_violations",
    ];
    for key in funnel_keys {
        let value = funnel
            .get(key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "null".to_string());
        let _ = writeln!(out, "| {key} | {value} |");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Candidate families");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| family | raw | symmetry excluded | unique | scored | top-15 slots |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|");
    let families = raw
        .pointer("/candidate_generation/families")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let entries = raw
        .pointer("/frozen/entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for family in &families {
        let name = family.get("family").and_then(Value::as_str).unwrap_or("");
        let slots = entries
            .iter()
            .filter(|entry| entry.get("family").and_then(Value::as_str) == Some(name))
            .count();
        let _ = writeln!(
            out,
            "| `{name}` | {} | {} | {} | {} | {slots} |",
            family
                .get("generated_raw")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            family
                .get("symmetry_excluded_raw")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            family
                .get("unique_generated")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            family
                .get("scored_stage1")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Top-15 frozen slots (frozen before holdout)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| slot | role | id | family | search score | holdout mean | pass | all controls | verdict |"
    );
    let _ = writeln!(out, "|---:|---|---|---|---:|---:|---|---|---|");
    let slots = raw
        .pointer("/holdout/slots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for slot in &slots {
        let _ = writeln!(
            out,
            "| {} | `{}` | `{}` | `{}` | {:.9} | {:.9} | {}/6 | {} | `{}` |",
            slot.get("slot").and_then(Value::as_u64).unwrap_or(0),
            slot.get("role").and_then(Value::as_str).unwrap_or(""),
            slot.get("candidate_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            slot.get("family").and_then(Value::as_str).unwrap_or(""),
            slot.get("search_score")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            slot.get("holdout_mean_difference")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            slot.get("holdout_pass_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            slot.get("all_controls_pass")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            slot.get("verdict").and_then(Value::as_str).unwrap_or(""),
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Full holdout rows");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| slot | role | id | N | mod6 | signed diff | threshold | pass | all controls |"
    );
    let _ = writeln!(out, "|---:|---|---|---:|---:|---:|---:|---|---|");
    for row in raw
        .pointer("/holdout/rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let _ = writeln!(
            out,
            "| {} | `{}` | `{}` | {} | {} | {:.9} | {:.9} | {} | {} |",
            row.get("slot").and_then(Value::as_u64).unwrap_or(0),
            row.get("role").and_then(Value::as_str).unwrap_or(""),
            row.get("candidate_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            row.get("N").and_then(Value::as_u64).unwrap_or(0),
            row.get("residue_mod_6")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            row.get("signed_difference")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            row.get("threshold").and_then(Value::as_f64).unwrap_or(0.0),
            row.get("passes_threshold")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            row.get("all_controls_pass")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Champion large-scale row");
    let _ = writeln!(out);
    let large = raw.get("large_scale").cloned().unwrap_or(Value::Null);
    let large_row = large.get("row").cloned().unwrap_or(Value::Null);
    let _ = writeln!(
        out,
        "- Champion: `{}` (family `{}`), N = {}",
        large
            .get("champion_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        large.get("family").and_then(Value::as_str).unwrap_or(""),
        large.get("N").and_then(Value::as_u64).unwrap_or(0),
    );
    let _ = writeln!(
        out,
        "- signed_difference = {:.9}, threshold = {:.9}, passes_threshold = {}, all_controls_pass = {}, confirmed = {}, verdict = `{}`",
        large_row
            .get("signed_difference")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        large_row
            .get("threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        large_row
            .get("passes_threshold")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        large
            .get("all_controls_pass")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        large
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        large.get("verdict").and_then(Value::as_str).unwrap_or(""),
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Resource accounting and pre-flight counts");
    let _ = writeln!(out);
    let _ = writeln!(out, "| item | value |");
    let _ = writeln!(out, "|---|---:|");
    let resources = raw.get("resources").cloned().unwrap_or(Value::Null);
    let resource_keys = [
        "search_wall_ms",
        "search_peak_memory_mb",
        "search_invocations",
        "search_candidates_computed_total",
        "holdout_wall_ms",
        "holdout_rows_wall_ms",
        "holdout_rows_peak_memory_mb",
        "large_scale_wall_ms",
        "holdout_peak_memory_mb",
        "holdout_invocations",
        "holdout_slots_computed_total",
        "search_sieve_limit",
        "holdout_sieve_limit",
        "large_scale_sieve_limit",
        "barrier_ledger_interceptions",
        "barrier_ledger_entry_checks",
        "holdout_positive_candidates",
        "large_scale_confirmed",
        "search_rows_evaluated",
        "holdout_rows_evaluated",
    ];
    for key in resource_keys {
        let value = resources
            .get(key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "null".to_string());
        let _ = writeln!(out, "| {key} | {value} |");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Verdict");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{}",
        raw.pointer("/verdict/scientific_summary")
            .and_then(Value::as_str)
            .unwrap_or("")
    );
    out
}

struct ArtifactBundle {
    files: Vec<String>,
    canonical_sha256: String,
    raw_sha256: String,
    canonical_file_sha256: String,
    rows_sha256: String,
    tables_sha256: String,
    write_ms: u64,
}

#[allow(clippy::too_many_arguments)]
fn build_and_write_artifacts(
    out_dir: &Path,
    prefix: &str,
    spec: &GapSpec,
    config: &GapResolvedConfig,
    pool: &CandidateGeneration,
    results: &[SearchCandidateResult],
    frozen: &FrozenManifest,
    holdout: &[HoldoutSlotResult],
    large: &LargeScaleResult,
    initial_resources: &Value,
) -> Result<(Value, ArtifactBundle), DaemonError> {
    fs::create_dir_all(out_dir).map_err(|e| {
        error(format!(
            "create output directory {} failed: {e}",
            out_dir.display()
        ))
    })?;
    let (mut raw, rows_jsonl) = assemble_raw(
        spec,
        config,
        pool,
        results,
        frozen,
        holdout,
        large,
        initial_resources,
    )?;
    let canonical = canonical_view(&raw);
    let canonical_text = format!("{}\n", canonical_json(&canonical));
    let canonical_sha256 = sha256_hex(canonical_text.as_bytes());
    if let Some(object) = raw.as_object_mut() {
        object.insert(
            "canonical_sha256".to_string(),
            Value::String(canonical_sha256.clone()),
        );
    }
    let raw_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&raw)
            .map_err(|e| error(format!("serialize raw report failed: {e}")))?
    );
    let tables_md = render_tables(&raw);
    let raw_sha256 = sha256_hex(raw_text.as_bytes());
    let rows_sha256 = sha256_hex(rows_jsonl.as_bytes());
    let tables_sha256 = sha256_hex(tables_md.as_bytes());
    let hashes_txt = format!(
        "# SHA-256 of the exact file bytes (newline-terminated)\n{raw_sha256}  {prefix}_raw.json\n{canonical_sha256}  {prefix}_canonical.json\n{rows_sha256}  {prefix}_rows.jsonl\n{tables_sha256}  {prefix}_tables.md\ncanonical_sha256={canonical_sha256}\n"
    );
    let write_start = Instant::now();
    let files = vec![
        (format!("{prefix}_raw.json"), raw_text),
        (format!("{prefix}_canonical.json"), canonical_text),
        (format!("{prefix}_rows.jsonl"), rows_jsonl),
        (format!("{prefix}_tables.md"), tables_md),
        (format!("{prefix}_hashes.txt"), hashes_txt),
    ];
    let mut written = Vec::with_capacity(files.len());
    for (name, content) in &files {
        let path = out_dir.join(name);
        atomic_write(&path, content.as_bytes())
            .map_err(|e| error(format!("write artifact {name} failed: {e}")))?;
        written.push(name.clone());
    }
    let write_ms = write_start.elapsed().as_millis() as u64;
    Ok((
        raw,
        ArtifactBundle {
            files: written,
            canonical_sha256: canonical_sha256.clone(),
            raw_sha256,
            canonical_file_sha256: canonical_sha256,
            rows_sha256,
            tables_sha256,
            write_ms,
        },
    ))
}

// ---------------------------------------------------------------------------
// CLI entrypoint.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapStage {
    All,
    Search,
    Holdout,
}

impl GapStage {
    pub fn as_str(self) -> &'static str {
        match self {
            GapStage::All => "all",
            GapStage::Search => "search",
            GapStage::Holdout => "holdout",
        }
    }

    pub fn parse(value: &str) -> Result<Self, DaemonError> {
        match value {
            "all" => Ok(GapStage::All),
            "search" => Ok(GapStage::Search),
            "holdout" => Ok(GapStage::Holdout),
            other => Err(error(format!(
                "stage must be 'search', 'holdout' or 'all', got '{other}'"
            ))),
        }
    }
}

#[derive(Clone, Debug)]
pub struct GapRunOptions {
    /// Explicit gap spec path; defaults to `<out_dir>/gap_spec.json`.
    pub gap_spec: Option<PathBuf>,
    pub seed: Option<u64>,
    pub stage: GapStage,
    pub max_seconds: Option<u64>,
    pub prefix: Option<String>,
}

impl Default for GapRunOptions {
    fn default() -> Self {
        Self {
            gap_spec: None,
            seed: None,
            stage: GapStage::All,
            max_seconds: None,
            prefix: None,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GapRunOutcome {
    pub campaign_id: String,
    pub stage: String,
    pub status: String,
    pub stop_reason: Option<String>,
    pub resumed: bool,
    pub run_count: u64,
    pub seed: u64,
    pub state_dir: String,
    pub out_dir: String,
    pub candidate_count: usize,
    pub search_total: usize,
    pub search_completed: usize,
    pub search_candidates_computed_this_run: usize,
    pub search_candidates_skipped_from_checkpoint: usize,
    pub search_complete: bool,
    pub holdout_total: usize,
    pub holdout_completed: usize,
    pub holdout_slots_computed_this_run: usize,
    pub holdout_slots_skipped_from_checkpoint: usize,
    pub large_scale_done: bool,
    pub frozen_manifest_sha256: Option<String>,
    pub frozen_config_sha256: Option<String>,
    pub canonical_sha256: Option<String>,
    pub artifacts: Vec<String>,
    pub stage_wall_ms: u64,
    pub stage_peak_memory_mb: u64,
    pub barrier_ledger_interceptions: usize,
    pub holdout_positive_candidates: Option<usize>,
    pub large_scale_confirmed: Option<bool>,
}

struct OutcomeParts {
    status: String,
    stop_reason: Option<String>,
    computed_search: usize,
    skipped_search: usize,
    computed_holdout: usize,
    skipped_holdout: usize,
    artifacts: Vec<String>,
    canonical_sha256: Option<String>,
    positive: Option<usize>,
    large_confirmed: Option<bool>,
    stage_wall_ms: u64,
    stage_peak_memory_mb: u64,
}

#[allow(clippy::too_many_arguments)]
fn make_outcome(
    payload: &GapCheckpointPayload,
    config: &GapResolvedConfig,
    stage: GapStage,
    resumed: bool,
    state_dir: &Path,
    out_dir: &Path,
    parts: OutcomeParts,
) -> GapRunOutcome {
    GapRunOutcome {
        campaign_id: config.campaign_id.clone(),
        stage: stage.as_str().to_string(),
        status: parts.status,
        stop_reason: parts.stop_reason,
        resumed,
        run_count: payload.run_count,
        seed: config.seed,
        state_dir: state_dir.display().to_string(),
        out_dir: out_dir.display().to_string(),
        candidate_count: payload.candidate_count,
        search_total: payload.search_total,
        search_completed: payload.search_completed,
        search_candidates_computed_this_run: parts.computed_search,
        search_candidates_skipped_from_checkpoint: parts.skipped_search,
        search_complete: payload.search_complete,
        holdout_total: payload.holdout_total,
        holdout_completed: payload.holdout_completed,
        holdout_slots_computed_this_run: parts.computed_holdout,
        holdout_slots_skipped_from_checkpoint: parts.skipped_holdout,
        large_scale_done: payload.large_scale_done,
        frozen_manifest_sha256: payload
            .frozen
            .as_ref()
            .map(|frozen| frozen.manifest_sha256.clone()),
        frozen_config_sha256: payload
            .frozen
            .as_ref()
            .map(|frozen| frozen.frozen_config_sha256.clone()),
        canonical_sha256: parts.canonical_sha256,
        artifacts: parts.artifacts,
        stage_wall_ms: parts.stage_wall_ms,
        stage_peak_memory_mb: parts.stage_peak_memory_mb,
        barrier_ledger_interceptions: payload.barrier_ledger_interceptions,
        holdout_positive_candidates: parts.positive,
        large_scale_confirmed: parts.large_confirmed,
    }
}

/// Run (or resume) the gap-driven Experiment D campaign.
///
/// `out_dir` holds `gap_spec.json` (unless `options.gap_spec` is given) and
/// receives the artifacts `<prefix>_raw.json`, `<prefix>_canonical.json`,
/// `<prefix>_rows.jsonl`, `<prefix>_tables.md` and `<prefix>_hashes.txt`.
pub fn run_gap_campaign(
    out_dir: &Path,
    state_dir: &Path,
    options: &GapRunOptions,
) -> Result<GapRunOutcome, DaemonError> {
    let invocation_start = Instant::now();
    let stage = options.stage;
    let gap_spec_path = options
        .gap_spec
        .clone()
        .unwrap_or_else(|| out_dir.join("gap_spec.json"));
    let raw_spec = fs::read(&gap_spec_path).map_err(|e| {
        error(format!(
            "read gap spec {} failed: {e}",
            gap_spec_path.display()
        ))
    })?;
    let normalized_spec = normalize_crlf(&raw_spec);
    let gap_spec_sha256 = sha256_hex(&normalized_spec);
    let spec_text = std::str::from_utf8(&normalized_spec)
        .map_err(|e| error(format!("gap spec is not UTF-8: {e}")))?;
    let spec = GapSpec::parse(spec_text)?;
    let seed = options.seed.unwrap_or(spec.seed);
    let artifact_prefix = options
        .prefix
        .clone()
        .unwrap_or_else(|| spec.artifact_prefix.clone());
    validate_artifact_prefix(&artifact_prefix)?;
    let config = GapResolvedConfig::from_spec(
        &spec,
        seed,
        artifact_prefix.clone(),
        gap_spec_sha256.clone(),
    )?;
    let pool = generate_candidates(&spec, &config)?;

    let layout = GapStateLayout::new(state_dir);
    let checkpoint_exists = layout.checkpoint().exists();
    let resumed = checkpoint_exists;
    let mut payload: GapCheckpointPayload;
    if checkpoint_exists {
        payload = layout.load_checkpoint()?;
        validate_resume(&payload, &spec, &config, &pool, &layout)?;
        payload.run_count += 1;
        payload.status = "in_progress".to_string();
        payload.updated_at_unix_ms = now_unix_ms();
    } else {
        ensure_fresh_state_dir(state_dir)?;
        fs::create_dir_all(state_dir).map_err(|e| {
            error(format!(
                "create state directory {} failed: {e}",
                state_dir.display()
            ))
        })?;
        atomic_write(&layout.gap_spec(), &normalized_spec)
            .map_err(|e| error(format!("write state gap spec copy failed: {e}")))?;
        atomic_write(&layout.candidates(), &pool.manifest_bytes)
            .map_err(|e| error(format!("write candidates manifest failed: {e}")))?;
        payload =
            GapCheckpointPayload::initial(&spec, &config, &gap_spec_sha256, &pool, now_unix_ms())?;
        layout.save_checkpoint(&payload)?;
    }

    let initial_search_completed = payload.search_completed;
    let initial_holdout_completed = payload.holdout_completed;
    let mut computed_search = 0usize;
    let mut computed_holdout = 0usize;
    emit_event(
        &layout,
        if resumed {
            "gap_campaign_resumed"
        } else {
            "gap_campaign_started"
        },
        json!({
            "campaign_id": config.campaign_id,
            "seed": seed,
            "stage": stage.as_str(),
            "run_count": payload.run_count,
            "candidate_count": payload.candidate_count,
            "candidate_manifest_sha256": payload.candidate_manifest_sha256,
            "search_completed": payload.search_completed,
            "search_total": payload.search_total,
            "holdout_completed": payload.holdout_completed,
            "holdout_total": payload.holdout_total,
            "gap_spec_sha256": gap_spec_sha256,
        }),
    )?;
    emit_event(
        &layout,
        "candidate_pool_ready",
        json!({
            "unique_generated": pool.unique_generated,
            "scored_stage1": payload.search_total,
            "barrier_ledger_interceptions": pool.barrier_interceptions,
            "candidate_manifest_sha256": pool.manifest_sha256,
            "generation": pool.generation,
            "preflight": pool.preflight,
        }),
    )?;

    let run_search = matches!(stage, GapStage::All | GapStage::Search);
    let deadline = Deadline::none();

    // ---------------- Stage 1: search ----------------
    if run_search && !payload.search_complete {
        let stage1_start = Instant::now();
        let search_limit = sieve_limit(
            &config.search_n,
            pool.candidates.iter().map(|candidate| &candidate.spec),
        )?;
        let tables = Tables::build(search_limit, &deadline).map_err(|e| {
            error(format!(
                "build search sieve tables limit={search_limit} failed: {e}"
            ))
        })?;
        payload.search_sieve_limit = search_limit;
        payload.search_table_bytes = tables.table_bytes() as u64;
        let total = payload.search_total;
        let mut chain = payload.search_chain_sha256.clone();
        let mut budget_stop = false;
        while payload.search_completed < total {
            if let Some(budget) = options.max_seconds {
                if invocation_start.elapsed().as_secs() >= budget {
                    budget_stop = true;
                    break;
                }
            }
            let start = payload.search_completed;
            let end = (start + config.checkpoint_batch).min(total);
            let mut batch_results: Vec<SearchCandidateResult> = Vec::with_capacity(end - start);
            for candidate in &pool.candidates[start..end] {
                let result =
                    evaluate_search_candidate(&tables, candidate, &config.search_n, &deadline)?;
                payload.search_candidates_computed_total += 1;
                computed_search += 1;
                batch_results.push(result);
            }
            let batch_file = SearchBatchFile {
                schema_version: 1,
                start,
                end,
                results: batch_results,
            };
            let bytes = result_bytes(&batch_file)?;
            atomic_write(&layout.search_batch(end), &bytes)
                .map_err(|e| error(format!("write search batch {start}..{end} failed: {e}")))?;
            chain = extend_chain(&chain, &bytes);
            payload.search_completed = end;
            payload.search_chain_sha256 = chain.clone();
            payload.updated_at_unix_ms = now_unix_ms();
            layout.save_checkpoint(&payload)?;
            let elapsed_ms = stage1_start.elapsed().as_millis() as u64;
            emit_event(
                &layout,
                "search_checkpoint",
                json!({
                    "search_completed": payload.search_completed,
                    "search_total": total,
                    "computed_this_run": computed_search,
                    "elapsed_ms": elapsed_ms,
                }),
            )?;
        }
        drop(tables);
        let elapsed_ms = stage1_start.elapsed().as_millis() as u64;
        payload.stage1_wall_ms += elapsed_ms;
        payload.stage1_invocations += 1;
        payload.stage1_peak_memory_mb = payload.stage1_peak_memory_mb.max(memory_sample().peak_mb);
        if budget_stop {
            payload.status = "time_budget_exhausted".to_string();
            payload.updated_at_unix_ms = now_unix_ms();
            layout.save_checkpoint(&payload)?;
            emit_event(
                &layout,
                "time_budget_exhausted",
                json!({
                    "stage": "search",
                    "search_completed": payload.search_completed,
                    "search_total": total,
                    "computed_this_run": computed_search,
                    "elapsed_ms": elapsed_ms,
                }),
            )?;
            let peak = memory_sample().peak_mb;
            return Ok(make_outcome(
                &payload,
                &config,
                stage,
                resumed,
                state_dir,
                out_dir,
                OutcomeParts {
                    status: "time_budget_exhausted".to_string(),
                    stop_reason: Some("invocation_wall_clock_budget_exhausted".to_string()),
                    computed_search,
                    skipped_search: initial_search_completed,
                    computed_holdout: 0,
                    skipped_holdout: initial_holdout_completed,
                    artifacts: Vec::new(),
                    canonical_sha256: None,
                    positive: None,
                    large_confirmed: None,
                    stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
                    stage_peak_memory_mb: peak,
                },
            ));
        }

        // Freeze the Top-K manifest before any holdout table exists.
        let results = load_search_results(&layout, total, config.checkpoint_batch)?;
        let frozen = select_frozen(&pool.family_order, config.top_k, &results)?;
        payload.holdout_total = frozen.entries.len();
        payload.frozen = Some(frozen.clone());
        payload.search_complete = true;
        payload.status = "search_complete".to_string();
        payload.updated_at_unix_ms = now_unix_ms();
        layout.save_checkpoint(&payload)?;
        emit_event(
            &layout,
            "search_completed",
            json!({
                "search_total": total,
                "stage1_wall_ms": payload.stage1_wall_ms,
                "stage1_peak_memory_mb": payload.stage1_peak_memory_mb,
                "computed_this_run": computed_search,
                "skipped_from_checkpoint": initial_search_completed,
            }),
        )?;
        emit_event(
            &layout,
            "frozen_manifest",
            json!({
                "top_k_selected": frozen.top_k_selected,
                "top_k_requested": frozen.top_k_requested,
                "frozen_manifest_sha256": frozen.manifest_sha256,
                "frozen_config_sha256": frozen.frozen_config_sha256,
                "frozen_before_holdout": frozen.frozen_before_holdout,
                "holdout_used_for_tuning": frozen.holdout_used_for_tuning,
                "slots": frozen.entries.iter().map(|entry| json!({
                    "slot": entry.slot,
                    "role": entry.role,
                    "candidate_id": entry.candidate_id,
                    "family": entry.family,
                    "config_sha256": entry.config_sha256,
                    "parity_blind": entry.parity_blind,
                })).collect::<Vec<_>>(),
            }),
        )?;
        // The true search-invocation peak includes loading the committed
        // results and freezing the Top-K manifest; record it once more before
        // the stage is closed so the search peak is not understated.
        let peak_after_freeze = memory_sample().peak_mb;
        if peak_after_freeze > payload.stage1_peak_memory_mb {
            payload.stage1_peak_memory_mb = peak_after_freeze;
            payload.updated_at_unix_ms = now_unix_ms();
            layout.save_checkpoint(&payload)?;
        }
        if stage == GapStage::Search {
            let peak = payload.stage1_peak_memory_mb;
            return Ok(make_outcome(
                &payload,
                &config,
                stage,
                resumed,
                state_dir,
                out_dir,
                OutcomeParts {
                    status: "search_complete".to_string(),
                    stop_reason: None,
                    computed_search,
                    skipped_search: initial_search_completed,
                    computed_holdout: 0,
                    skipped_holdout: initial_holdout_completed,
                    artifacts: Vec::new(),
                    canonical_sha256: None,
                    positive: None,
                    large_confirmed: None,
                    stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
                    stage_peak_memory_mb: peak,
                },
            ));
        }
    }
    if stage == GapStage::Search {
        if !payload.search_complete {
            return Err(error(
                "search stage is not complete; rerun with --stage search (or omit --max-seconds)",
            ));
        }
        let peak = memory_sample().peak_mb;
        return Ok(make_outcome(
            &payload,
            &config,
            stage,
            resumed,
            state_dir,
            out_dir,
            OutcomeParts {
                status: "search_complete".to_string(),
                stop_reason: None,
                computed_search,
                skipped_search: initial_search_completed,
                computed_holdout: 0,
                skipped_holdout: initial_holdout_completed,
                artifacts: Vec::new(),
                canonical_sha256: None,
                positive: None,
                large_confirmed: None,
                stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
                stage_peak_memory_mb: peak,
            },
        ));
    }

    // ---------------- Stage 2: frozen holdout + champion large N ----------------
    if !payload.search_complete {
        return Err(error(
            "the holdout stage requires a completed search stage and frozen manifest; run --stage search first",
        ));
    }
    let frozen = payload
        .frozen
        .clone()
        .ok_or_else(|| error("search stage is complete but the frozen manifest is missing"))?;
    let stage2_start = Instant::now();
    let candidate_by_id: BTreeMap<String, &GapCandidate> = pool
        .candidates
        .iter()
        .map(|candidate| (candidate.id.clone(), candidate))
        .collect();

    if payload.holdout_completed < frozen.entries.len() {
        let holdout_limit = {
            let mut limit = 0u32;
            for entry in &frozen.entries {
                let candidate = candidate_by_id.get(&entry.candidate_id).ok_or_else(|| {
                    error(format!(
                        "frozen candidate {} is not in the candidate pool",
                        entry.candidate_id
                    ))
                })?;
                let candidate_limit = config
                    .holdout_n
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    .saturating_add(candidate.spec.kernel.shift().max(0) as u32);
                limit = limit.max(candidate_limit);
            }
            if limit > 100_000_000 {
                return Err(error(format!(
                    "holdout sieve limit {limit} exceeds the supported maximum"
                )));
            }
            limit
        };
        let tables = Tables::build(holdout_limit, &deadline).map_err(|e| {
            error(format!(
                "build holdout sieve tables limit={holdout_limit} failed: {e}"
            ))
        })?;
        payload.holdout_sieve_limit = holdout_limit;
        payload.holdout_table_bytes = tables.table_bytes() as u64;
        let mut chain = payload.holdout_chain_sha256.clone();
        let mut budget_stop = false;
        while payload.holdout_completed < frozen.entries.len() {
            if let Some(budget) = options.max_seconds {
                if invocation_start.elapsed().as_secs() >= budget {
                    budget_stop = true;
                    break;
                }
            }
            let entry = &frozen.entries[payload.holdout_completed];
            let candidate = candidate_by_id.get(&entry.candidate_id).ok_or_else(|| {
                error(format!(
                    "frozen candidate {} is not in the candidate pool",
                    entry.candidate_id
                ))
            })?;
            let slot_result =
                evaluate_holdout_slot(&tables, candidate, entry, &config.holdout_n, &deadline)?;
            let bytes = result_bytes(&slot_result)?;
            atomic_write(&layout.holdout_result(entry.slot), &bytes)
                .map_err(|e| error(format!("write holdout slot {} failed: {e}", entry.slot)))?;
            chain = extend_chain(&chain, &bytes);
            payload.holdout_completed += 1;
            payload.holdout_chain_sha256 = chain.clone();
            payload.holdout_slots_computed_total += 1;
            computed_holdout += 1;
            payload.updated_at_unix_ms = now_unix_ms();
            layout.save_checkpoint(&payload)?;
            emit_event(
                &layout,
                "holdout_slot_completed",
                json!({
                    "slot": entry.slot,
                    "role": entry.role,
                    "candidate_id": entry.candidate_id,
                    "verdict": slot_result.verdict,
                    "holdout_pass_count": slot_result.holdout_pass_count,
                    "holdout_mean_difference": slot_result.holdout_mean_difference,
                }),
            )?;
        }
        payload.stage2_holdout_rows_peak_memory_mb = payload
            .stage2_holdout_rows_peak_memory_mb
            .max(memory_sample().peak_mb);
        payload.stage2_holdout_rows_wall_ms += stage2_start.elapsed().as_millis() as u64;
        drop(tables);
        if budget_stop {
            payload.stage2_wall_ms += stage2_start.elapsed().as_millis() as u64;
            payload.stage2_invocations += 1;
            payload.stage2_peak_memory_mb =
                payload.stage2_peak_memory_mb.max(memory_sample().peak_mb);
            payload.status = "time_budget_exhausted".to_string();
            payload.updated_at_unix_ms = now_unix_ms();
            layout.save_checkpoint(&payload)?;
            emit_event(
                &layout,
                "time_budget_exhausted",
                json!({
                    "stage": "holdout",
                    "holdout_completed": payload.holdout_completed,
                    "holdout_total": payload.holdout_total,
                    "computed_this_run": computed_holdout,
                }),
            )?;
            let peak = memory_sample().peak_mb;
            return Ok(make_outcome(
                &payload,
                &config,
                stage,
                resumed,
                state_dir,
                out_dir,
                OutcomeParts {
                    status: "time_budget_exhausted".to_string(),
                    stop_reason: Some("invocation_wall_clock_budget_exhausted".to_string()),
                    computed_search,
                    skipped_search: initial_search_completed,
                    computed_holdout,
                    skipped_holdout: initial_holdout_completed,
                    artifacts: Vec::new(),
                    canonical_sha256: None,
                    positive: None,
                    large_confirmed: None,
                    stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
                    stage_peak_memory_mb: peak,
                },
            ));
        }
        emit_event(
            &layout,
            "holdout_rows_completed",
            json!({
                "holdout_completed": payload.holdout_completed,
                "holdout_total": payload.holdout_total,
                "holdout_rows_wall_ms": payload.stage2_holdout_rows_wall_ms,
                "holdout_rows_peak_memory_mb": payload.stage2_holdout_rows_peak_memory_mb,
                "holdout_sieve_limit": holdout_limit,
            }),
        )?;
    }

    if !payload.large_scale_done {
        if let Some(budget) = options.max_seconds {
            if invocation_start.elapsed().as_secs() >= budget {
                payload.stage2_wall_ms += stage2_start.elapsed().as_millis() as u64;
                payload.stage2_invocations += 1;
                payload.stage2_peak_memory_mb =
                    payload.stage2_peak_memory_mb.max(memory_sample().peak_mb);
                payload.status = "time_budget_exhausted".to_string();
                payload.updated_at_unix_ms = now_unix_ms();
                layout.save_checkpoint(&payload)?;
                emit_event(
                    &layout,
                    "time_budget_exhausted",
                    json!({
                        "stage": "large_scale",
                        "holdout_completed": payload.holdout_completed,
                        "large_scale_done": false,
                    }),
                )?;
                let peak = memory_sample().peak_mb;
                return Ok(make_outcome(
                    &payload,
                    &config,
                    stage,
                    resumed,
                    state_dir,
                    out_dir,
                    OutcomeParts {
                        status: "time_budget_exhausted".to_string(),
                        stop_reason: Some("invocation_wall_clock_budget_exhausted".to_string()),
                        computed_search,
                        skipped_search: initial_search_completed,
                        computed_holdout,
                        skipped_holdout: initial_holdout_completed,
                        artifacts: Vec::new(),
                        canonical_sha256: None,
                        positive: None,
                        large_confirmed: None,
                        stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
                        stage_peak_memory_mb: peak,
                    },
                ));
            }
        }
        let large_start = Instant::now();
        let champion = &frozen.entries[0];
        let candidate = candidate_by_id.get(&champion.candidate_id).ok_or_else(|| {
            error(format!(
                "frozen champion {} is not in the candidate pool",
                champion.candidate_id
            ))
        })?;
        let large_limit = config
            .large_scale_n
            .saturating_add(candidate.spec.kernel.shift().max(0) as u32);
        let tables = Tables::build(large_limit, &deadline).map_err(|e| {
            error(format!(
                "build large-scale sieve tables limit={large_limit} failed: {e}"
            ))
        })?;
        payload.large_scale_sieve_limit = large_limit;
        payload.large_scale_table_bytes = tables.table_bytes() as u64;
        let large = evaluate_large_scale(
            &tables,
            candidate,
            champion,
            config.large_scale_n,
            &deadline,
        )?;
        let bytes = result_bytes(&large)?;
        atomic_write(&layout.large_scale_result(), &bytes)
            .map_err(|e| error(format!("write large-scale result failed: {e}")))?;
        payload.large_scale_sha256 = Some(sha256_hex(&bytes));
        payload.large_scale_done = true;
        payload.stage2_large_scale_wall_ms += large_start.elapsed().as_millis() as u64;
        payload.updated_at_unix_ms = now_unix_ms();
        layout.save_checkpoint(&payload)?;
        let large_peak = memory_sample().peak_mb;
        emit_event(
            &layout,
            "large_scale_completed",
            json!({
                "N": config.large_scale_n,
                "champion_id": champion.candidate_id,
                "confirmed": large.confirmed,
                "verdict": large.verdict,
                "wall_ms": large_start.elapsed().as_millis() as u64,
                "peak_memory_mb": large_peak,
                "large_scale_sieve_limit": large_limit,
            }),
        )?;
    }

    // ---------------- Assemble and write artifacts ----------------
    let results = load_search_results(&layout, payload.search_total, config.checkpoint_batch)?;
    let mut holdout: Vec<HoldoutSlotResult> = Vec::with_capacity(frozen.entries.len());
    for entry in &frozen.entries {
        let bytes = fs::read(layout.holdout_result(entry.slot))
            .map_err(|e| error(format!("read holdout slot {} failed: {e}", entry.slot)))?;
        let slot_result: HoldoutSlotResult = serde_json::from_slice(&bytes)
            .map_err(|e| error(format!("holdout slot {} schema error: {e}", entry.slot)))?;
        holdout.push(slot_result);
    }
    let large_bytes = fs::read(layout.large_scale_result())
        .map_err(|e| error(format!("read large-scale result failed: {e}")))?;
    let large: LargeScaleResult = serde_json::from_slice(&large_bytes)
        .map_err(|e| error(format!("large-scale result schema error: {e}")))?;

    let holdout_wall_ms_so_far = payload.stage2_wall_ms + stage2_start.elapsed().as_millis() as u64;
    let current_peak = memory_sample().peak_mb;
    let resources = build_resources(
        &pool,
        &payload,
        &results,
        &holdout,
        &large,
        holdout_wall_ms_so_far,
        current_peak,
        initial_search_completed as u64,
        initial_holdout_completed as u64,
    );
    let (raw, bundle) = build_and_write_artifacts(
        out_dir,
        &artifact_prefix,
        &spec,
        &config,
        &pool,
        &results,
        &frozen,
        &holdout,
        &large,
        &resources,
    )?;
    let positive = raw
        .pointer("/verdict/holdout_positive_candidates")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let large_confirmed = raw
        .pointer("/verdict/large_scale_confirmed")
        .and_then(Value::as_bool);

    payload.stage2_wall_ms = holdout_wall_ms_so_far + bundle.write_ms;
    payload.stage2_invocations += 1;
    payload.stage2_peak_memory_mb = payload.stage2_peak_memory_mb.max(memory_sample().peak_mb);
    payload.status = "completed".to_string();
    payload.artifact_files = bundle.files.clone();
    payload.canonical_sha256 = Some(bundle.canonical_sha256.clone());
    payload.updated_at_unix_ms = now_unix_ms();
    layout.save_checkpoint(&payload)?;
    emit_event(
        &layout,
        "artifacts_written",
        json!({
            "out_dir": out_dir.display().to_string(),
            "files": bundle.files,
            "canonical_sha256": bundle.canonical_sha256,
            "raw_sha256": bundle.raw_sha256,
            "canonical_file_sha256": bundle.canonical_file_sha256,
            "rows_sha256": bundle.rows_sha256,
            "tables_sha256": bundle.tables_sha256,
            "write_ms": bundle.write_ms,
        }),
    )?;
    emit_event(
        &layout,
        "gap_campaign_completed",
        json!({
            "campaign_id": config.campaign_id,
            "search_total": payload.search_total,
            "holdout_total": payload.holdout_total,
            "holdout_positive_candidates": positive,
            "large_scale_confirmed": large_confirmed,
            "canonical_sha256": bundle.canonical_sha256,
            "stage1_wall_ms": payload.stage1_wall_ms,
            "stage1_peak_memory_mb": payload.stage1_peak_memory_mb,
            "stage2_wall_ms": payload.stage2_wall_ms,
            "stage2_peak_memory_mb": payload.stage2_peak_memory_mb,
        }),
    )?;

    let peak = memory_sample().peak_mb;
    Ok(make_outcome(
        &payload,
        &config,
        stage,
        resumed,
        state_dir,
        out_dir,
        OutcomeParts {
            status: "completed".to_string(),
            stop_reason: None,
            computed_search,
            skipped_search: initial_search_completed,
            computed_holdout,
            skipped_holdout: initial_holdout_completed,
            artifacts: bundle.files,
            canonical_sha256: Some(bundle.canonical_sha256),
            positive,
            large_confirmed,
            stage_wall_ms: invocation_start.elapsed().as_millis() as u64,
            stage_peak_memory_mb: peak,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pm-parity-daemon-gap-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create scratch dir");
        path
    }

    fn resolved(spec: &GapSpec, seed: u64) -> GapResolvedConfig {
        GapResolvedConfig::from_spec(
            spec,
            seed,
            spec.artifact_prefix.clone(),
            "test-gap-spec-sha".to_string(),
        )
        .expect("resolved config")
    }

    fn candidate(weight: WeightProfile, delta: [u32; 2], kernel: Kernel) -> NumericCandidateSpec {
        NumericCandidateSpec::new("test-candidate", weight, control_for(weight, delta), kernel)
    }

    #[test]
    fn reference_grid_counts_are_stable() {
        let spec = reference_gap_spec(725);
        spec.validate().expect("reference gap spec validates");
        let config = resolved(&spec, 725);
        let pool = generate_candidates(&spec, &config).expect("candidate generation succeeds");
        let generation = &pool.generation;
        assert_eq!(generation["raw_generated"], 1840);
        assert_eq!(generation["symmetry_excluded"], 52);
        assert_eq!(generation["mod5_artifact_samples_excluded"], 28);
        assert_eq!(generation["duplicates"], 96);
        assert_eq!(generation["unique_generated"], 1692);
        assert_eq!(generation["candidates_scored"], 1692);
        assert_eq!(pool.unique_generated, 1692);
        assert_eq!(pool.candidates.len(), 1692);
        assert_eq!(pool.barrier_interceptions, 0);
        assert_eq!(generation["decoys"], 16);
        let families: BTreeMap<String, u64> = generation["families"]
            .as_array()
            .expect("families")
            .iter()
            .map(|family| {
                (
                    family["family"].as_str().expect("family").to_string(),
                    family["unique_generated"].as_u64().expect("unique"),
                )
            })
            .collect();
        assert_eq!(families.get("reflected_bilinear"), Some(&384));
        assert_eq!(families.get("heath_brown_order_truncation"), Some(&384));
        assert_eq!(families.get("harman_weight_functions"), Some(&288));
        assert_eq!(families.get("short_shift_two_power_variance"), Some(&140));
        assert_eq!(families.get("trilinear_slices"), Some(&192));
        assert_eq!(families.get("divisor_stratification"), Some(&288));
        assert_eq!(families.get(DECOY_FAMILY), Some(&16));
        assert_eq!(generation["anti_cheat_precheck_rejected"], 0);

        // Five-class anti-cheat prechecks.
        let precheck_passed = pool
            .candidates
            .iter()
            .filter(|candidate| candidate.precheck.passed)
            .count();
        let decoys = pool
            .candidates
            .iter()
            .filter(|candidate| candidate.precheck.decoy)
            .count();
        assert_eq!(precheck_passed, 1676);
        assert_eq!(decoys, 16);
        for candidate in &pool.candidates {
            assert_eq!(candidate.precheck.classes.len(), 5);
            assert_eq!(candidate.precheck.passed, !candidate.precheck.decoy);
            for verdict in &candidate.precheck.classes {
                assert_eq!(
                    verdict.passed,
                    verdict.class != CheatClass::SmallPrimeDeception.as_str()
                        || !candidate.parity_blind
                );
            }
        }

        // Shared barrier ledger: 351 entries scanned per candidate; live
        // positive control hits a retired route.
        let barrier = &pool.preflight["barrier_ledger"];
        assert_eq!(barrier["ledger_entries"], 351);
        assert_eq!(barrier["candidates_checked"], 1692);
        assert_eq!(barrier["entry_checks"], 1692 * 351);
        assert_eq!(barrier["route_queries"].as_array().map(Vec::len), Some(7));
        for route in barrier["route_queries"].as_array().expect("routes") {
            assert_eq!(route["scanned_entries"], 351);
        }
        assert_eq!(barrier["positive_control"]["red_flag"], true);
        assert!(!barrier["positive_control"]["hits"]
            .as_array()
            .expect("hits")
            .is_empty());

        // modulus_support_symmetry gate details.
        let symmetry = &pool.preflight["modulus_support_symmetry"];
        assert_eq!(symmetry["enforced"], true);
        assert_eq!(symmetry["raw_character_candidates"], 128);
        assert_eq!(symmetry["excluded_raw"], 52);
        assert_eq!(symmetry["mod5_artifact_samples_excluded_raw"], 28);
        assert_eq!(symmetry["mod5_aligned_kept"], 4);
        assert_eq!(symmetry["kept_by_modulus"]["3"], 8);
        assert_eq!(symmetry["kept_by_modulus"]["4"], 32);
        assert_eq!(symmetry["kept_by_modulus"]["5"], 4);
        assert_eq!(symmetry["kept_by_modulus"]["8"], 32);
        assert_eq!(symmetry["excluded_by_modulus"]["3"], 24);
        assert_eq!(symmetry["excluded_by_modulus"]["5"], 28);

        // Every kept character candidate must pass the symmetry gate at every
        // sample point, and every kept mod-5 candidate must be prime-log with a
        // z-rough control (z >= 5).
        let samples: Vec<u32> = spec
            .experiment
            .search_n
            .iter()
            .chain(spec.experiment.holdout_n.iter())
            .copied()
            .chain(std::iter::once(spec.experiment.large_scale_n))
            .collect();
        let mut mod5_kept = 0usize;
        for candidate in &pool.candidates {
            let Kernel::Reflection {
                kernel: ReflectionKernel::Character(5),
                ..
            } = candidate.spec.kernel
            else {
                continue;
            };
            mod5_kept += 1;
            assert_eq!(candidate.spec.weight, WeightProfile::PrimeLog);
            assert!(modulus_support_symmetry(&candidate.spec, &samples).ok);
        }
        assert_eq!(mod5_kept, 4);
        assert!(samples.iter().all(|&n| modulus_support_symmetry(
            &candidate(
                WeightProfile::PrimeLog,
                [1, 4],
                Kernel::Reflection {
                    kernel: ReflectionKernel::Character(5),
                    shift: 2,
                },
            ),
            &[n],
        )
        .ok));
    }

    #[test]
    fn modulus_support_symmetry_rejects_mod5_artifact_and_accepts_aligned() {
        let asymmetric = candidate(
            WeightProfile::OddUnit,
            [1, 4],
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(5),
                shift: 2,
            },
        );
        let gate = modulus_support_symmetry(&asymmetric, &[10_000, 100_000]);
        assert!(!gate.ok, "OddUnit + mod-5 character must be rejected");
        assert_eq!(gate.modulus, Some(5));
        assert!(!gate.weight_excludes_multiples);
        assert!(gate.control_excludes_multiples);

        let aligned = candidate(
            WeightProfile::PrimeLog,
            [1, 4],
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(5),
                shift: 2,
            },
        );
        let gate = modulus_support_symmetry(&aligned, &[10_000, 5_000_000, 50_000_000]);
        assert!(gate.ok, "PrimeLog + z>=5 rough control is aligned");
        assert!(gate.weight_excludes_multiples && gate.control_excludes_multiples);
        assert_eq!(gate.z_min, Some(10));

        let aligned_3_20 = candidate(
            WeightProfile::PrimeLog,
            [3, 20],
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(5),
                shift: 0,
            },
        );
        assert!(
            !modulus_support_symmetry(&aligned_3_20, &[10_000]).ok,
            "delta 3/20 gives z=3 < 5 at N=10000 so the control admits multiples of 5"
        );

        // Even moduli need an even shift: odd k and odd r are never divisible
        // by 4 or 8.
        let even_modulus = candidate(
            WeightProfile::OddUnit,
            [1, 8],
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(8),
                shift: 2,
            },
        );
        assert!(modulus_support_symmetry(&even_modulus, &[1_000, 10_000]).ok);
        let odd_shift = candidate(
            WeightProfile::PrimeLog,
            [1, 4],
            Kernel::Reflection {
                kernel: ReflectionKernel::Character(4),
                shift: 1,
            },
        );
        assert!(!modulus_support_symmetry(&odd_shift, &[10_000]).ok);

        // Bilinear and non-character reflection kernels are not character
        // support artifacts.
        let bilinear = candidate(
            WeightProfile::OddUnit,
            [1, 4],
            Kernel::Bilinear {
                shift: 0,
                m_exp_num: 1,
                m_exp_den: 4,
                alpha: BilinearAlpha::Liouville,
                beta: BilinearBeta::One,
            },
        );
        assert!(modulus_support_symmetry(&bilinear, &[10_000]).ok);
        let mobius = candidate(
            WeightProfile::OddUnit,
            [1, 4],
            Kernel::Reflection {
                kernel: ReflectionKernel::Mobius,
                shift: 0,
            },
        );
        assert!(modulus_support_symmetry(&mobius, &[10_000]).ok);
    }

    #[test]
    fn candidate_generation_is_deterministic_and_validates_nonempty_manifest() {
        let spec = reference_gap_spec(725);
        let config = resolved(&spec, 725);
        let first = generate_candidates(&spec, &config).expect("first generation");
        let second = generate_candidates(&spec, &config).expect("second generation");
        assert_eq!(first.manifest_sha256, second.manifest_sha256);
        assert_eq!(first.manifest_bytes, second.manifest_bytes);
        assert_eq!(first.preflight, second.preflight);
        assert_eq!(first.generation, second.generation);
        let ids: BTreeSet<&str> = first
            .candidates
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            first.candidates.len(),
            "candidate ids are unique"
        );
        for candidate in &first.candidates {
            assert!(candidate.id.starts_with("expd-"));
            assert_eq!(candidate.id.len(), 21);
            assert_eq!(
                candidate.index,
                first
                    .candidates
                    .iter()
                    .position(|other| other.id == candidate.id)
                    .expect("index")
            );
            candidate.spec.validate().expect("generated spec validates");
            assert_eq!(candidate.config_sha256, candidate.spec.config_sha256());
            assert_eq!(candidate.declared_shift, candidate.spec.kernel.shift());
            assert_eq!(candidate.spec.injected_signal, 0.0);
        }
        assert_eq!(first.family_order.len(), 6);
        let manifest = &first.manifest_value;
        assert_eq!(
            manifest["candidates"].as_array().map(Vec::len),
            Some(first.candidates.len())
        );
    }

    #[test]
    fn gap_spec_validation_rejects_tampering() {
        let mut spec = reference_gap_spec(725);
        spec.schema = "other".to_string();
        assert!(spec.validate().is_err());

        let mut spec = reference_gap_spec(725);
        spec.families.pop();
        assert!(spec.validate().is_err());

        let mut spec = reference_gap_spec(725);
        spec.experiment.holdout_n = spec.experiment.search_n.clone();
        assert!(spec.validate().is_err());

        let mut spec = reference_gap_spec(725);
        spec.prechecks
            .as_mut()
            .expect("prechecks")
            .exclude_mod5_character_artifact = Some(false);
        assert!(spec.validate().is_err());

        let mut spec = reference_gap_spec(725);
        spec.prechecks
            .as_mut()
            .expect("prechecks")
            .barrier_ledger_entries_expected = Some(350);
        assert!(spec.validate().is_err());

        let mut spec = reference_gap_spec(725);
        spec.families[0].fractions = vec![[1, 8]];
        assert!(spec.validate().is_err());

        // A well-formed spec with a changed seed still parses.
        let spec = GapSpec::parse(&serde_json::to_string(&reference_gap_spec(999)).expect("json"))
            .expect("reference spec parses");
        assert_eq!(spec.seed, 999);
    }

    fn fake_result(
        index: usize,
        family: &str,
        score: f64,
        pass_count: usize,
        mean: f64,
        eligible: bool,
        _parity_blind: bool,
    ) -> SearchCandidateResult {
        SearchCandidateResult {
            index,
            candidate_id: format!("expd-{:016x}", index + 1),
            family: family.to_string(),
            config_sha256: format!("{:064x}", index + 1),
            rows: Vec::new(),
            search_score: score,
            search_pass_count: pass_count,
            search_mean_difference: mean,
            search_sign_consistent: mean > 0.0,
            eligible,
            symmetry_ok: true,
            endpoint_guard_ok: true,
            support_nonzero_all: true,
        }
    }

    #[test]
    #[allow(clippy::vec_init_then_push)]
    fn freeze_selection_reserves_decoy_and_cross_family_slots() {
        let families: Vec<String> = REQUIRED_FAMILIES.iter().map(|f| f.to_string()).collect();
        let mut results: Vec<SearchCandidateResult> = Vec::new();
        // Two strong candidates from reflected_bilinear, one runner-up from harman.
        results.push(fake_result(
            0,
            "reflected_bilinear",
            2.0,
            6,
            0.20,
            true,
            false,
        ));
        results.push(fake_result(
            1,
            "reflected_bilinear",
            1.8,
            5,
            0.18,
            true,
            false,
        ));
        results.push(fake_result(
            2,
            "harman_weight_functions",
            1.5,
            5,
            0.15,
            true,
            false,
        ));
        results.push(fake_result(
            3,
            "heath_brown_order_truncation",
            1.0,
            4,
            0.10,
            true,
            false,
        ));
        results.push(fake_result(
            4,
            "short_shift_two_power_variance",
            0.8,
            4,
            0.08,
            true,
            false,
        ));
        results.push(fake_result(
            5,
            "trilinear_slices",
            0.6,
            3,
            0.06,
            true,
            false,
        ));
        results.push(fake_result(
            6,
            "divisor_stratification",
            0.4,
            3,
            0.04,
            true,
            false,
        ));
        for index in 7..25 {
            let family = families[index % families.len()].clone();
            results.push(fake_result(
                index,
                &family,
                0.3 - index as f64 * 0.01,
                2,
                0.03 - index as f64 * 0.001,
                true,
                false,
            ));
        }
        // Ineligible non-decoy candidate must never be selected.
        results.push(fake_result(
            25,
            "reflected_bilinear",
            9.0,
            6,
            0.5,
            false,
            false,
        ));
        // Parity-blind decoys.
        results.push(fake_result(26, DECOY_FAMILY, 20.0, 6, 0.9, false, true));
        results.push(fake_result(27, DECOY_FAMILY, 10.0, 6, 0.5, false, true));

        let frozen = select_frozen(&families, 15, &results).expect("frozen manifest");
        assert_eq!(frozen.entries.len(), 15);
        assert_eq!(frozen.top_k_selected, 15);
        assert!(frozen.frozen_before_holdout);
        assert!(!frozen.holdout_used_for_tuning);
        assert_eq!(frozen.entries[0].role, "champion");
        assert_eq!(
            frozen.entries[0].candidate_id,
            fake_result(0, "reflected_bilinear", 2.0, 6, 0.2, true, false).candidate_id
        );
        assert_eq!(frozen.entries[1].role, "runner_up");
        assert_eq!(
            frozen.entries[1].candidate_id,
            fake_result(1, "reflected_bilinear", 1.8, 5, 0.18, true, false).candidate_id
        );
        let roles: Vec<&str> = frozen
            .entries
            .iter()
            .map(|entry| entry.role.as_str())
            .collect();
        for family in &families {
            if family == "reflected_bilinear" {
                // Champion and runner-up are the two strongest reflected
                // bilinear candidates, so the family is already represented.
                continue;
            }
            let role = format!("cross_family_{family}");
            assert!(
                roles.contains(&role.as_str()),
                "missing cross-family representative {role}"
            );
        }
        assert_eq!(
            frozen.entries.last().expect("last").role,
            "small_prime_decoy"
        );
        assert_eq!(frozen.entries.last().expect("last").family, DECOY_FAMILY);
        assert!(frozen
            .entries
            .iter()
            .filter(|entry| entry.role == "champion" || entry.role == "runner_up")
            .all(|entry| entry.eligible && !entry.parity_blind));
        assert_eq!(
            frozen
                .entries
                .iter()
                .filter(|entry| entry.role == "small_prime_decoy")
                .count(),
            1
        );
        assert!(frozen
            .entries
            .iter()
            .all(|entry| { entry.role == "small_prime_decoy" || !entry.parity_blind }));
        assert!(frozen.entries.iter().all(|entry| {
            entry.candidate_id
                != fake_result(25, "reflected_bilinear", 9.0, 6, 0.5, false, false).candidate_id
        }));
        assert!(frozen.entries.iter().all(|entry| {
            entry.candidate_id
                != fake_result(27, DECOY_FAMILY, 10.0, 6, 0.5, false, true).candidate_id
        }));
        let config_shas: Value = Value::Array(
            frozen
                .entries
                .iter()
                .map(|entry| Value::String(entry.config_sha256.clone()))
                .collect(),
        );
        assert_eq!(
            frozen.frozen_config_sha256,
            sha256_hex(canonical_json(&config_shas).as_bytes())
        );
        // Deterministic: re-running yields the identical manifest.
        let again = select_frozen(&families, 15, &results).expect("frozen manifest again");
        assert_eq!(frozen, again);
    }

    #[test]
    fn holdout_verdict_rules_match_the_frozen_contract() {
        assert_eq!(
            compute_holdout_verdict(true, true, 6, 6, 0.5, 0.1),
            "parity_blind"
        );
        assert_eq!(
            compute_holdout_verdict(false, true, 6, 6, 0.5, 0.1),
            "candidate_positive"
        );
        assert_eq!(
            compute_holdout_verdict(false, false, 5, 6, 0.2, 0.1),
            "negative_finding"
        );
        assert_eq!(
            compute_holdout_verdict(false, false, 3, 6, 0.05, 0.1),
            "no_holdout_improvement"
        );
        assert_eq!(
            compute_holdout_verdict(false, false, 3, 6, -0.05, 0.1),
            "no_holdout_improvement"
        );
        assert_eq!(
            compute_holdout_verdict(false, true, 5, 6, 0.5, 0.1),
            "negative_finding"
        );
    }

    #[test]
    fn checkpoint_envelope_fails_closed_on_tampering() {
        let dir = scratch_dir("checkpoint");
        let spec = reference_gap_spec(725);
        let config = resolved(&spec, 725);
        let pool = generate_candidates(&spec, &config).expect("pool");
        let payload =
            GapCheckpointPayload::initial(&spec, &config, &config.gap_spec_sha256, &pool, 42)
                .expect("initial payload");
        let layout = GapStateLayout::new(&dir);
        layout.save_checkpoint(&payload).expect("save");
        let loaded = layout.load_checkpoint().expect("load");
        assert_eq!(loaded.candidate_count, 1692);
        assert_eq!(loaded.search_total, 1692);
        assert_eq!(loaded.search_chain_sha256, search_chain_initial());
        assert_eq!(loaded.holdout_chain_sha256, holdout_chain_initial());
        assert_eq!(loaded.preflight, pool.preflight);
        // Tamper with the payload: verification must fail closed.
        let raw = fs::read_to_string(layout.checkpoint()).expect("read checkpoint");
        let mut envelope: Value = serde_json::from_str(&raw).expect("json");
        envelope["payload"]["search_total"] = json!(1691);
        fs::write(
            layout.checkpoint(),
            serde_json::to_vec(&envelope).expect("bytes"),
        )
        .expect("write");
        assert!(layout.load_checkpoint().is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
