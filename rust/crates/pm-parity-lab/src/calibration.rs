//! Five anti-false-positive discipline gates, split isolation, and calibration
//! helpers for the parity lab.

use crate::json::Json;
use crate::probes::{CandidateSpec, ProbeType, Statistic};
use crate::sha256::is_sha256_hex;
use crate::{DataSplit, LabError, LabResult};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The five hard rules that every numerical candidate run must satisfy.
pub const ANTI_FALSE_POSITIVE_RULES: [&str; 5] = [
    "three_way_digest_separation",
    "explore_holdout_split_with_frozen_config_sha256",
    "dual_calibration_negative_small_factor_and_positive_discriminator",
    "explicit_control_precondition_match",
    "finite_negative_finding_never_promoted_to_proof",
];

/// Explicit record of whether each control shares the candidate's support and
/// mass-normalisation preconditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlPreconditionMatch {
    pub shared_odd_support: bool,
    pub prime_support_nonzero: bool,
    pub global_control_support_nonzero: bool,
    pub rough_controls_support_nonzero: bool,
    pub matched_mass_normalization: bool,
}

impl ControlPreconditionMatch {
    pub fn new(
        prime_support_nonzero: bool,
        global_control_support_nonzero: bool,
        rough_controls_support_nonzero: bool,
    ) -> Self {
        Self {
            shared_odd_support: true,
            prime_support_nonzero,
            global_control_support_nonzero,
            rough_controls_support_nonzero,
            matched_mass_normalization: true,
        }
    }

    pub fn matched(&self) -> bool {
        self.shared_odd_support
            && self.prime_support_nonzero
            && self.global_control_support_nonzero
            && self.rough_controls_support_nonzero
            && self.matched_mass_normalization
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("shared_odd_support", Json::Bool(self.shared_odd_support)),
            (
                "prime_support_nonzero",
                Json::Bool(self.prime_support_nonzero),
            ),
            (
                "global_control_support_nonzero",
                Json::Bool(self.global_control_support_nonzero),
            ),
            (
                "rough_controls_support_nonzero",
                Json::Bool(self.rough_controls_support_nonzero),
            ),
            (
                "matched_mass_normalization",
                Json::Bool(self.matched_mass_normalization),
            ),
            ("matched", Json::Bool(self.matched())),
        ])
    }
}

/// Coarse calibration outcome; `ParityBlind` is reserved for the deliberately
/// trivial small-prime-factor discriminator that should never be promoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationOutcome {
    ParityBlind,
    NegativeFinding,
    CandidatePositive,
}

impl CalibrationOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            CalibrationOutcome::ParityBlind => "parity_blind",
            CalibrationOutcome::NegativeFinding => "negative_finding",
            CalibrationOutcome::CandidatePositive => "candidate_positive",
        }
    }
}

pub fn assess_report(spec: &CandidateSpec, report: &Json) -> CalibrationOutcome {
    let verdict = report
        .get("rough_control_verdict")
        .and_then(Json::as_str)
        .unwrap_or("negative_finding");
    if spec.probe_type == ProbeType::ReflectionMobius && spec.statistic == Statistic::SmallFactor {
        return CalibrationOutcome::ParityBlind;
    }
    if verdict == "candidate_positive"
        && report
            .get("control_precondition_match")
            .and_then(Json::as_bool)
            .unwrap_or(false)
    {
        CalibrationOutcome::CandidatePositive
    } else {
        CalibrationOutcome::NegativeFinding
    }
}

/// One recorded exploration trial (preserves every candidate that was tried).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrialRecord {
    pub candidate_id: String,
    pub config_sha256: String,
    pub split: DataSplit,
    pub verdict: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct TrialLedger {
    entries: Vec<TrialRecord>,
}

impl TrialLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &mut self,
        candidate_id: &str,
        config_sha256: &str,
        split: DataSplit,
        verdict: Option<&str>,
    ) -> LabResult<()> {
        if !is_sha256_hex(config_sha256) {
            return Err(LabError::Invalid(
                "config_sha256 must be 64 lowercase hex characters".into(),
            ));
        }
        self.entries.push(TrialRecord {
            candidate_id: candidate_id.to_string(),
            config_sha256: config_sha256.to_string(),
            split,
            verdict: verdict.map(str::to_string),
        });
        Ok(())
    }

    pub fn entries(&self) -> &[TrialRecord] {
        &self.entries
    }

    pub fn to_json(&self) -> Json {
        Json::Array(
            self.entries
                .iter()
                .map(|entry| {
                    Json::object(vec![
                        ("candidate_id", Json::String(entry.candidate_id.clone())),
                        ("config_sha256", Json::String(entry.config_sha256.clone())),
                        ("split", Json::String(entry.split.as_str().to_string())),
                        (
                            "verdict",
                            entry
                                .verdict
                                .as_ref()
                                .map(|value| Json::String(value.clone()))
                                .unwrap_or(Json::Null),
                        ),
                    ])
                })
                .collect(),
        )
    }
}

/// Holdout allow-list of frozen configuration digests.
#[derive(Clone, Debug, Default)]
pub struct FrozenHoldout {
    allowed: BTreeSet<String>,
}

impl FrozenHoldout {
    pub fn from_manifest(text: &str) -> LabResult<Self> {
        let mut allowed = BTreeSet::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !is_sha256_hex(line) {
                return Err(LabError::Invalid(format!(
                    "frozen holdout manifest contains a non-SHA-256 line: {line}"
                )));
            }
            allowed.insert(line.to_string());
        }
        Ok(Self { allowed })
    }

    pub fn from_file(path: &Path) -> LabResult<Self> {
        let text = fs::read_to_string(path)?;
        Self::from_manifest(&text)
    }

    pub fn allows(&self, config_sha256: &str) -> bool {
        self.allowed.contains(config_sha256)
    }
}

pub fn validate_split_config(
    split: DataSplit,
    config_sha256: &str,
    frozen: Option<&FrozenHoldout>,
) -> LabResult<()> {
    if split == DataSplit::Holdout {
        match frozen {
            Some(holdout) if holdout.allows(config_sha256) => Ok(()),
            Some(_) => Err(LabError::Invalid(
                "holdout candidate config_sha256 is not in the frozen holdout manifest".into(),
            )),
            None => Err(LabError::Invalid(
                "holdout split requires a frozen config_sha256 manifest".into(),
            )),
        }
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probes::RoughControl;

    #[test]
    fn frozen_holdout_manifest_isolates_configs() {
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);
        let manifest = format!("# frozen holdout\n{hash_a}\n\n");
        let holdout = FrozenHoldout::from_manifest(&manifest).unwrap();
        assert!(validate_split_config(DataSplit::Explore, &hash_b, Some(&holdout)).is_ok());
        assert!(validate_split_config(DataSplit::Holdout, &hash_a, Some(&holdout)).is_ok());
        assert!(validate_split_config(DataSplit::Holdout, &hash_b, Some(&holdout)).is_err());
        assert!(validate_split_config(DataSplit::Holdout, &hash_a, None).is_err());
        assert!(FrozenHoldout::from_manifest("not-a-hash").is_err());
    }

    #[test]
    fn trial_ledger_keeps_all_tried_candidates_and_validates_digest() {
        let mut ledger = TrialLedger::new();
        ledger
            .record(
                "candidate-a",
                &"a".repeat(64),
                DataSplit::Explore,
                Some("negative_finding"),
            )
            .unwrap();
        ledger
            .record(
                "candidate-a",
                &"b".repeat(64),
                DataSplit::Explore,
                Some("negative_finding"),
            )
            .unwrap();
        assert_eq!(ledger.entries().len(), 2);
        assert!(ledger
            .record("bad", &"A".repeat(64), DataSplit::Explore, None)
            .is_err());
    }

    #[test]
    fn synthetic_distinguishable_signal_is_detected_positive() {
        use crate::probes::triage_verdict;
        use std::collections::BTreeMap;

        let make_row = |n: u32| {
            let mut rough = Vec::new();
            for delta in ["0.15", "0.25"] {
                rough.push((
                    delta.to_string(),
                    RoughControl {
                        z: crate::sieve::floor_pow_rational(u64::from(n), 3, 20) as u32,
                        mean: Some(-0.4),
                        mass: 2_000.0,
                        difference: Some(0.5),
                    },
                ));
            }
            crate::probes::RowData {
                n,
                prime_mean: Some(0.1),
                prime_mass: 100_000.0,
                global_mean: Some(0.0),
                global_mass: 100_000.0,
                rough,
                detail: Json::object(vec![]),
                control_precondition_match: ControlPreconditionMatch::new(true, true, true),
                character_controls: Vec::new(),
            }
        };
        let rows = vec![make_row(10_000), make_row(100_000), make_row(1_000_000)];
        let mut trends = BTreeMap::new();
        trends.insert("0.15".to_string(), Some(0.2));
        trends.insert("0.25".to_string(), Some(0.45));
        assert_eq!(
            triage_verdict(&rows, &[0.15, 0.25], &trends),
            "candidate_positive"
        );
    }

    #[test]
    fn control_precondition_match_requires_nonzero_supports() {
        assert!(ControlPreconditionMatch::new(true, true, true).matched());
        assert!(!ControlPreconditionMatch::new(true, false, true).matched());
        assert!(!ControlPreconditionMatch::new(true, true, false).matched());
    }
}
