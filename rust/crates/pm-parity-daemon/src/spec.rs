//! Campaign queue specification for the v1.3 unattended research daemon.
//!
//! A campaign is an ordered list of independent research tasks.  Every task
//! names the parity class / shift regime / candidate family it explores, its
//! target problem, the failure-ledger query used as a pre-flight circuit
//! breaker, and the exact `pm-parity-lab` subtasks it wants executed.  The
//! daemon never invents research results: every subtask maps one-to-one onto a
//! public `pm-parity-lab` entry point and its raw output is stored verbatim.

use pm_barrier_ledger::{
    contains_local_path, is_valid_identifier, is_valid_parity_class, is_valid_representation_kind,
    is_valid_shift_regime, ReachabilityTier,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Schema version of a `campaign.json` document.
pub const CAMPAIGN_SCHEMA_VERSION: u32 = 1;

/// Default per-subtask wall-clock guard when the spec omits `timeout_secs`.
/// The campaign's `--max-seconds` guard always takes precedence when smaller.
pub const DEFAULT_SUBTASK_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignSpec {
    pub schema_version: u32,
    pub campaign_id: String,
    #[serde(default)]
    pub description: String,
    /// Cumulative candidate-count budget for the whole campaign.  Each
    /// subtask declares its `candidate_cost` (default 1); the daemon refuses
    /// to start a subtask that would push the cumulative spend past this
    /// budget and exits gracefully with a checkpoint.
    pub candidate_budget: u64,
    pub tasks: Vec<TaskSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub task_id: String,
    #[serde(default)]
    pub title: String,
    pub family_id: String,
    /// Promotion-request candidate id.  Defaults to `<campaign_id>-<task_id>`
    /// when omitted; it must be a valid gate identifier and filename stem.
    #[serde(default)]
    pub candidate_id: Option<String>,
    pub parity_class: String,
    #[serde(default)]
    pub shift_regime: Option<String>,
    #[serde(default)]
    pub representation_kind: Option<String>,
    #[serde(default)]
    pub target_problem: String,
    #[serde(default)]
    pub route_description: String,
    /// Optional explicit failure-ledger query.  When omitted the daemon builds
    /// one from the task's route description, target problem and candidate id.
    #[serde(default)]
    pub barrier_query: Option<String>,
    #[serde(default)]
    pub missing_inputs: Vec<MissingInputSpec>,
    #[serde(default)]
    pub lean_reduction_skeleton: Option<String>,
    pub subtasks: Vec<SubtaskSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissingInputSpec {
    pub text: String,
    pub tier: String,
    #[serde(default)]
    pub isolated: bool,
}

/// One unit of research work.  `kind` selects the `pm-parity-lab` entry point;
/// the fields of each variant are validated before the campaign starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtaskSpec {
    pub subtask_id: String,
    #[serde(default)]
    pub candidate_cost: Option<u64>,
    #[serde(flatten)]
    pub kind: SubtaskKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubtaskKind {
    /// `pm_parity_lab::probes::run_probe_with_source` on an explore split.
    Probe {
        candidate_path: String,
        max_n: u32,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    /// Frozen holdout evaluation.  `mode = "bridge"` runs the real
    /// search → freeze → holdout bridge (`run_bridged_experiment_with_candidates`);
    /// `mode = "frozen_probe"` runs a probe candidate under `DataSplit::Holdout`
    /// only after its `config_sha256` is found in the supplied frozen manifest.
    Holdout {
        mode: String,
        #[serde(default)]
        candidate_ids: Option<Vec<String>>,
        #[serde(default)]
        candidate_path: Option<String>,
        #[serde(default)]
        frozen_manifest: Option<Vec<String>>,
        #[serde(default)]
        max_n: Option<u32>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    /// Engine v1.1 inequality-chain search (`search_best_inequality_chain`).
    InequalityChain {
        target: TargetSpec,
        #[serde(default)]
        rules: Option<Vec<String>>,
        #[serde(default)]
        max_depth: Option<usize>,
        #[serde(default)]
        node_budget: Option<usize>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    /// Dual-representation complementary-control audit
    /// (`evaluate_dual_representations`).
    DualRep {
        fixture_path: String,
        #[serde(default)]
        target_domain: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSpec {
    pub name: String,
    /// Exact rational such as `"1/1"` or `"1/2"`.
    pub theta: String,
    /// Exact rational such as `"0/1"`.
    pub log_power: String,
    #[serde(default)]
    pub required_theta: Option<String>,
    #[serde(default)]
    pub required_log_power: Option<String>,
}

impl SubtaskSpec {
    pub fn candidate_cost(&self) -> u64 {
        self.candidate_cost.unwrap_or(1)
    }

    pub fn timeout_secs(&self) -> u64 {
        match &self.kind {
            SubtaskKind::Probe { timeout_secs, .. }
            | SubtaskKind::Holdout { timeout_secs, .. }
            | SubtaskKind::InequalityChain { timeout_secs, .. }
            | SubtaskKind::DualRep { timeout_secs, .. } => {
                timeout_secs.unwrap_or(DEFAULT_SUBTASK_TIMEOUT_SECS)
            }
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match &self.kind {
            SubtaskKind::Probe { .. } => "probe",
            SubtaskKind::Holdout { .. } => "holdout",
            SubtaskKind::InequalityChain { .. } => "inequality_chain",
            SubtaskKind::DualRep { .. } => "dual_rep",
        }
    }
}

impl TaskSpec {
    /// Candidate id used in the promotion request packet.
    pub fn resolved_candidate_id(&self, campaign_id: &str) -> String {
        self.candidate_id
            .clone()
            .unwrap_or_else(|| format!("{campaign_id}-{}", self.task_id))
    }

    /// Failure-ledger query for the pre-flight barrier check.
    pub fn resolved_barrier_query(&self, campaign_id: &str) -> String {
        if let Some(query) = &self.barrier_query {
            if !query.trim().is_empty() {
                return query.clone();
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if !self.route_description.trim().is_empty() {
            parts.push(self.route_description.trim().to_string());
        }
        if !self.target_problem.trim().is_empty() {
            parts.push(self.target_problem.trim().to_string());
        }
        // The promotion gate also scans the Lean reduction skeleton, so the
        // pre-flight query must include it; otherwise a task could spend its
        // whole budget before producing a request the gate already rejects.
        if let Some(skeleton) = &self.lean_reduction_skeleton {
            if !skeleton.trim().is_empty() {
                parts.push(skeleton.trim().to_string());
            }
        }
        if parts.is_empty() {
            parts.push(self.title.trim().to_string());
        }
        if parts.is_empty() {
            parts.push(self.parity_class.clone());
        }
        parts.push(self.resolved_candidate_id(campaign_id));
        parts.join(" ")
    }
}

impl CampaignSpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let spec: CampaignSpec = serde_json::from_str(raw)
            .map_err(|error| format!("invalid campaign spec JSON: {error}"))?;
        spec.validate()?;
        Ok(spec)
    }

    /// Fail-fast campaign validation.  Every rule here is a hard contract of
    /// the promotion gate or of the state directory layout, so a malformed
    /// campaign never spends compute or writes half-valid request packets.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != CAMPAIGN_SCHEMA_VERSION {
            return Err(format!(
                "campaign schema_version must be {CAMPAIGN_SCHEMA_VERSION}, got {}",
                self.schema_version
            ));
        }
        if !is_valid_identifier(&self.campaign_id) {
            return Err(format!(
                "campaign_id '{}' must be a valid identifier (1..=128 bytes, [A-Za-z0-9_.-], first alphanumeric)",
                self.campaign_id
            ));
        }
        if self.candidate_budget == 0 {
            return Err("candidate_budget must be at least 1".to_string());
        }
        if self.tasks.is_empty() {
            return Err("campaign must contain at least one task".to_string());
        }
        let mut task_ids = BTreeSet::new();
        let mut family_ids = BTreeSet::new();
        let mut candidate_ids = BTreeSet::new();
        for task in &self.tasks {
            if !is_valid_identifier(&task.task_id) {
                return Err(format!(
                    "task_id '{}' is not a valid identifier",
                    task.task_id
                ));
            }
            if !task_ids.insert(task.task_id.clone()) {
                return Err(format!("duplicate task_id '{}'", task.task_id));
            }
            if !is_valid_identifier(&task.family_id) {
                return Err(format!(
                    "task '{}': family_id '{}' is not a valid identifier",
                    task.task_id, task.family_id
                ));
            }
            if !family_ids.insert(task.family_id.clone()) {
                return Err(format!(
                    "task '{}': duplicate family_id '{}' (the promotion gate rejects duplicate active families)",
                    task.task_id, task.family_id
                ));
            }
            let candidate_id = task.resolved_candidate_id(&self.campaign_id);
            if !is_valid_identifier(&candidate_id) {
                return Err(format!(
                    "task '{}': candidate_id '{}' is not a valid identifier",
                    task.task_id, candidate_id
                ));
            }
            if !candidate_ids.insert(candidate_id.clone()) {
                return Err(format!(
                    "task '{}': duplicate candidate_id '{}'",
                    task.task_id, candidate_id
                ));
            }
            if !is_valid_parity_class(&task.parity_class) {
                return Err(format!(
                    "task '{}': unknown parity_class '{}'",
                    task.task_id, task.parity_class
                ));
            }
            if let Some(shift_regime) = &task.shift_regime {
                if !is_valid_shift_regime(shift_regime) {
                    return Err(format!(
                        "task '{}': unknown shift_regime '{}'",
                        task.task_id, shift_regime
                    ));
                }
            }
            if let Some(representation_kind) = &task.representation_kind {
                if !is_valid_representation_kind(representation_kind) {
                    return Err(format!(
                        "task '{}': unknown representation_kind '{}'",
                        task.task_id, representation_kind
                    ));
                }
            }
            if contains_local_path(&task.route_description) {
                return Err(format!(
                    "task '{}': route_description must not contain a local filesystem path",
                    task.task_id
                ));
            }
            if let Some(skeleton) = &task.lean_reduction_skeleton {
                if contains_local_path(skeleton) {
                    return Err(format!(
                        "task '{}': lean_reduction_skeleton must not contain a local filesystem path",
                        task.task_id
                    ));
                }
            }
            if task.subtasks.is_empty() {
                return Err(format!(
                    "task '{}': at least one subtask is required",
                    task.task_id
                ));
            }
            let mut subtask_ids = BTreeSet::new();
            for subtask in &task.subtasks {
                if !is_valid_identifier(&subtask.subtask_id) {
                    return Err(format!(
                        "task '{}': subtask_id '{}' is not a valid identifier",
                        task.task_id, subtask.subtask_id
                    ));
                }
                // Result files share the task directory with these daemon artifacts.
                if ["barrier", "evidence", "task_summary"]
                    .iter()
                    .any(|stem| subtask.subtask_id.eq_ignore_ascii_case(stem))
                {
                    return Err(format!(
                        "task '{}': subtask_id '{}' is reserved for a task artifact",
                        task.task_id, subtask.subtask_id
                    ));
                }
                if !subtask_ids.insert(subtask.subtask_id.clone()) {
                    return Err(format!(
                        "task '{}': duplicate subtask_id '{}'",
                        task.task_id, subtask.subtask_id
                    ));
                }
                if subtask.candidate_cost() == 0 {
                    return Err(format!(
                        "task '{}' subtask '{}': candidate_cost must be at least 1",
                        task.task_id, subtask.subtask_id
                    ));
                }
                validate_subtask(task, subtask)?;
            }
            for missing in &task.missing_inputs {
                if missing.text.trim().is_empty() {
                    return Err(format!(
                        "task '{}': missing_inputs[].text must not be empty",
                        task.task_id
                    ));
                }
                if contains_local_path(&missing.text) {
                    return Err(format!(
                        "task '{}': missing_inputs[].text must not contain a local filesystem path",
                        task.task_id
                    ));
                }
                let Some(tier) = ReachabilityTier::parse(&missing.tier) else {
                    return Err(format!(
                        "task '{}': unknown missing_inputs tier '{}'",
                        task.task_id, missing.tier
                    ));
                };
                if missing.isolated && tier != ReachabilityTier::R2OpenOrUnprovedConjecture {
                    return Err(format!(
                        "task '{}': missing_inputs[].isolated is only allowed for R2_open_or_unproved_conjecture",
                        task.task_id
                    ));
                }
            }
        }
        Ok(())
    }
}

fn validate_subtask(task: &TaskSpec, subtask: &SubtaskSpec) -> Result<(), String> {
    let prefix = format!("task '{}' subtask '{}'", task.task_id, subtask.subtask_id);
    match &subtask.kind {
        SubtaskKind::Probe {
            candidate_path,
            max_n,
            ..
        } => {
            if candidate_path.trim().is_empty() {
                return Err(format!("{prefix}: probe candidate_path must not be empty"));
            }
            if !(100..=pm_parity_lab::sieve::MAX_SUPPORTED_N).contains(max_n) {
                return Err(format!(
                    "{prefix}: probe max_n must be in 100..={}",
                    pm_parity_lab::sieve::MAX_SUPPORTED_N
                ));
            }
        }
        SubtaskKind::Holdout {
            mode,
            candidate_ids,
            candidate_path,
            frozen_manifest,
            max_n,
            ..
        } => match mode.as_str() {
            "bridge" => {
                if candidate_path.is_some() || frozen_manifest.is_some() {
                    return Err(format!(
                        "{prefix}: bridge holdout does not accept candidate_path or frozen_manifest"
                    ));
                }
                if let Some(ids) = candidate_ids {
                    if ids.is_empty() {
                        return Err(format!(
                            "{prefix}: bridge holdout candidate_ids must not be empty when present"
                        ));
                    }
                    let known: BTreeSet<String> = pm_parity_lab::probe_bridge::default_candidates()
                        .into_iter()
                        .map(|candidate| candidate.id)
                        .collect();
                    for id in ids {
                        if !known.contains(id) {
                            return Err(format!(
                                "{prefix}: unknown bridge candidate id '{id}' (must be one of the default candidates)"
                            ));
                        }
                    }
                }
            }
            "frozen_probe" => {
                let Some(path) = candidate_path else {
                    return Err(format!(
                        "{prefix}: frozen_probe holdout requires candidate_path"
                    ));
                };
                if path.trim().is_empty() {
                    return Err(format!(
                        "{prefix}: holdout candidate_path must not be empty"
                    ));
                }
                if candidate_ids.is_some() {
                    return Err(format!(
                        "{prefix}: frozen_probe holdout does not accept candidate_ids"
                    ));
                }
                let Some(manifest) = frozen_manifest else {
                    return Err(format!(
                        "{prefix}: frozen_probe holdout requires frozen_manifest with at least one config_sha256"
                    ));
                };
                if manifest.is_empty() {
                    return Err(format!(
                        "{prefix}: frozen_probe holdout frozen_manifest must not be empty"
                    ));
                }
                for digest in manifest {
                    if digest.len() != 64
                        || !digest
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(format!(
                            "{prefix}: frozen_manifest entry '{digest}' is not a lowercase SHA-256"
                        ));
                    }
                }
                let Some(max_n) = max_n else {
                    return Err(format!("{prefix}: frozen_probe holdout requires max_n"));
                };
                if !(100..=pm_parity_lab::sieve::MAX_SUPPORTED_N).contains(max_n) {
                    return Err(format!(
                        "{prefix}: holdout max_n must be in 100..={}",
                        pm_parity_lab::sieve::MAX_SUPPORTED_N
                    ));
                }
            }
            other => {
                return Err(format!(
                    "{prefix}: holdout mode must be 'bridge' or 'frozen_probe', got '{other}'"
                ));
            }
        },
        SubtaskKind::InequalityChain {
            target,
            rules,
            max_depth,
            node_budget,
            ..
        } => {
            if target.name.trim().is_empty() {
                return Err(format!(
                    "{prefix}: inequality chain target.name must not be empty"
                ));
            }
            for (field, raw) in [("theta", &target.theta), ("log_power", &target.log_power)] {
                pm_parity_lab::harman_opt::Rational::parse(raw)
                    .map_err(|error| format!("{prefix}: target.{field}: {error}"))?;
            }
            for (field, raw) in [
                ("required_theta", &target.required_theta),
                ("required_log_power", &target.required_log_power),
            ] {
                if let Some(raw) = raw {
                    pm_parity_lab::harman_opt::Rational::parse(raw)
                        .map_err(|error| format!("{prefix}: target.{field}: {error}"))?;
                }
            }
            if let Some(rules) = rules {
                let known: BTreeSet<String> = pm_parity_lab::ineq_tracker::AnalyticRule::ALL
                    .iter()
                    .map(|rule| rule.label())
                    .collect();
                for rule in rules {
                    if !known.contains(rule) {
                        return Err(format!("{prefix}: unknown v1.1 analytic rule '{rule}'"));
                    }
                }
            }
            if let Some(max_depth) = max_depth {
                if !(1..=6).contains(max_depth) {
                    return Err(format!("{prefix}: max_depth must be in 1..=6"));
                }
            }
            if let Some(node_budget) = node_budget {
                if !(1..=100_000).contains(node_budget) {
                    return Err(format!("{prefix}: node_budget must be in 1..=100000"));
                }
            }
        }
        SubtaskKind::DualRep { fixture_path, .. } => {
            if fixture_path.trim().is_empty() {
                return Err(format!("{prefix}: dual_rep fixture_path must not be empty"));
            }
        }
    }
    Ok(())
}
