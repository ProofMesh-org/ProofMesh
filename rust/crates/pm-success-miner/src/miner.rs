//! Target-driven mining of reusable success cases and special-purpose tool proposals.

use crate::index::{
    sha256_hex, BigramEntry, CaseRecord, SourceStats, SuccessIndex, TrigramEntry, INDEX_GENERATOR,
    INDEX_SCHEMA_VERSION,
};
use crate::profiles::{RouteRequirement, TargetProfile};
use crate::scoring::{build_pair_map, round6, score_case, CaseScore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const REPORT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_TOP: usize = 15;
pub const MAX_TOP: usize = 100;
pub const TOP_COOCCURRENCE: usize = 20;
const EVIDENCE_LIMIT: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MineOptions {
    pub exclude_grh: bool,
    pub top: usize,
}

impl Default for MineOptions {
    fn default() -> Self {
        Self {
            exclude_grh: false,
            top: DEFAULT_TOP,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MineOptionsInfo {
    /// Effective exclusion: `--exclude-grh` OR the profile's `default_exclude_grh`.
    pub exclude_grh: bool,
    pub top: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexSummary {
    pub generator: String,
    pub generator_version: String,
    pub index_sha256: String,
    pub files_scanned: u64,
    pub files_indexed: u64,
    pub files_excluded_sorry: u64,
    pub files_excluded_axiom: u64,
    pub files_unreadable: u64,
    pub bytes_scanned: u64,
    pub declarations: u64,
    pub unconditional_declarations: u64,
    pub conditional_declarations: u64,
    pub assumes_grh_declarations: u64,
    pub assumes_rh_declarations: u64,
    pub assumes_eh_declarations: u64,
    pub sources: BTreeMap<String, SourceStats>,
    pub technique_counts: BTreeMap<String, u64>,
    pub proof_role_counts: BTreeMap<String, u64>,
}

impl IndexSummary {
    fn from_index(index: &SuccessIndex) -> Self {
        let corpus = &index.corpus;
        Self {
            generator: index.generator.clone(),
            generator_version: index.generator_version.clone(),
            index_sha256: index.canonical_sha256.clone(),
            files_scanned: corpus.files_scanned,
            files_indexed: corpus.files_indexed,
            files_excluded_sorry: corpus.files_excluded_sorry,
            files_excluded_axiom: corpus.files_excluded_axiom,
            files_unreadable: corpus.files_unreadable,
            bytes_scanned: corpus.bytes_scanned,
            declarations: corpus.declarations,
            unconditional_declarations: corpus.unconditional_declarations,
            conditional_declarations: corpus.conditional_declarations,
            assumes_grh_declarations: corpus.assumes_grh_declarations,
            assumes_rh_declarations: corpus.assumes_rh_declarations,
            assumes_eh_declarations: corpus.assumes_eh_declarations,
            sources: corpus.sources.clone(),
            technique_counts: corpus.technique_counts.clone(),
            proof_role_counts: corpus.proof_role_counts.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScoringSpec {
    pub formula: String,
    pub coverage: String,
    pub compatibility: String,
    pub cooccurrence_salience: String,
    pub score_rounding: String,
}

impl Default for ScoringSpec {
    fn default() -> Self {
        Self {
            formula: "score = technique_coverage * unconditional_compatibility * cooccurrence_salience".into(),
            coverage: "sum of weights of profile techniques present on the case, divided by the total profile weight".into(),
            compatibility: "1.0 for unconditional cases; otherwise 0.4 * 0.8^(assumes_grh) * 0.7^(assumes_rh) * 0.6^(assumes_eh); cases with exclude_grh=true must be unconditional".into(),
            cooccurrence_salience: "1 + 0.1 * mean over matched profile techniques t of [sum over other weighted profile techniques u of weight(u) * ln(1 + corpus_count(cases with t and u)) / sum of those weights]".into(),
            score_rounding: "all scores are rounded to 6 decimal places; ties are broken by ascending case id".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequirementAudit {
    pub id: String,
    pub description: String,
    pub bridge_lemma: String,
    pub blocked_route: String,
    pub required_techniques: Vec<String>,
    pub required_role: Option<String>,
    pub weight: f64,
    /// `covered_unconditionally` | `conditional_only` | `missing`.
    pub status: String,
    pub unconditional_support_count: u64,
    pub conditional_support_count: u64,
    pub best_unconditional_case_ids: Vec<String>,
    pub conditional_case_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReusableComponent {
    pub requirement_id: String,
    pub component: String,
    pub techniques: Vec<String>,
    pub proof_role: Option<String>,
    pub description: String,
    pub unconditional_support_count: u64,
    pub evidence_case_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MissingBridgeLemma {
    pub requirement_id: String,
    pub bridge_lemma: String,
    pub description: String,
    pub blocked_route: String,
    pub required_techniques: Vec<String>,
    pub required_role: Option<String>,
    pub weight: f64,
    /// `conditional_only` | `absent`.
    pub support_level: String,
    pub conditional_support_count: u64,
    pub conditional_case_ids: Vec<String>,
    /// Reachability class of the target while this bridge stays missing.
    pub reachability_impact: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MigrationGapAudit {
    pub target_profile: String,
    pub exclude_grh: bool,
    pub reachability_class: String,
    pub reachability_reason: String,
    pub unconditional_requirement_coverage: f64,
    pub covered_requirement_weight: f64,
    pub total_requirement_weight: f64,
    pub covered_requirements: u64,
    pub missing_requirements: u64,
    pub requirements: Vec<RequirementAudit>,
    pub reusable_components: Vec<ReusableComponent>,
    pub missing_bridge_lemmas: Vec<MissingBridgeLemma>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseMigrationGap {
    /// Requirement ids this single case satisfies.
    pub reusable_components: Vec<String>,
    pub satisfied_techniques: Vec<String>,
    /// Requirement ids this single case does not satisfy.
    pub missing_bridge_lemmas: Vec<String>,
    pub requirement_weight_satisfied: f64,
    /// `R0` (satisfies every requirement), `R1` (unconditional and satisfies at
    /// least one requirement) or `R2`.
    pub reachability_class: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RankedCase {
    pub rank: usize,
    #[serde(flatten)]
    pub case: CaseRecord,
    pub score: f64,
    pub technique_coverage: f64,
    pub unconditional_compatibility: f64,
    pub cooccurrence_salience: f64,
    pub matched_techniques: Vec<String>,
    pub migration_gap: CaseMigrationGap,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolProposal {
    pub rank: usize,
    pub proposal_id: String,
    pub title: String,
    pub target_requirement_ids: Vec<String>,
    pub target_blocked_routes: Vec<String>,
    pub blocked_route_coverage: usize,
    pub blocked_route_weight: f64,
    pub technique_combination: Vec<String>,
    pub required_proof_role: Option<String>,
    pub cooccurrence_count: u64,
    pub unconditional_partial_support_count: u64,
    pub conditional_partial_support_count: u64,
    pub unconditional_evidence_case_ids: Vec<String>,
    pub conditional_evidence_case_ids: Vec<String>,
    pub priority_score: f64,
    /// Reachability class if a kit implementing this bridge were available.
    pub reachability_if_built: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CooccurrenceRanking {
    pub bigrams: Vec<BigramEntry>,
    pub trigrams: Vec<TrigramEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MineReport {
    pub schema_version: u32,
    pub generator: String,
    pub generator_version: String,
    pub index_sha256: String,
    pub target_profile: TargetProfile,
    pub options: MineOptionsInfo,
    pub index_summary: IndexSummary,
    pub scoring: ScoringSpec,
    pub migration_gap_audit: MigrationGapAudit,
    pub top_cases: Vec<RankedCase>,
    pub tool_proposals: Vec<ToolProposal>,
    pub corpus_cooccurrence_top: CooccurrenceRanking,
    pub canonical_sha256: String,
}

#[derive(Serialize)]
struct MineReportDigestView<'a> {
    schema_version: u32,
    generator: &'a str,
    generator_version: &'a str,
    index_sha256: &'a str,
    target_profile: &'a TargetProfile,
    options: &'a MineOptionsInfo,
    index_summary: &'a IndexSummary,
    scoring: &'a ScoringSpec,
    migration_gap_audit: &'a MigrationGapAudit,
    top_cases: &'a [RankedCase],
    tool_proposals: &'a [ToolProposal],
    corpus_cooccurrence_top: &'a CooccurrenceRanking,
    canonical_sha256: &'a str,
}

impl MineReport {
    /// SHA-256 over the compact JSON of this report with `canonical_sha256`
    /// replaced by the empty string.
    pub fn compute_canonical_sha256(&self) -> String {
        let view = MineReportDigestView {
            schema_version: self.schema_version,
            generator: &self.generator,
            generator_version: &self.generator_version,
            index_sha256: &self.index_sha256,
            target_profile: &self.target_profile,
            options: &self.options,
            index_summary: &self.index_summary,
            scoring: &self.scoring,
            migration_gap_audit: &self.migration_gap_audit,
            top_cases: &self.top_cases,
            tool_proposals: &self.tool_proposals,
            corpus_cooccurrence_top: &self.corpus_cooccurrence_top,
            canonical_sha256: "",
        };
        let bytes = serde_json::to_vec(&view).expect("mine report serializes");
        sha256_hex(&bytes)
    }

    pub fn to_canonical_json(&self) -> String {
        serde_json::to_string(self).expect("mine report serializes")
    }

    pub fn to_pretty_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("mine report serializes")
    }
}

struct RequirementSupport {
    status: &'static str,
    unconditional: Vec<(usize, f64)>,
    conditional: Vec<(usize, f64)>,
}

fn sort_hits(hits: &mut [(usize, f64)]) {
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

fn top_ids(hits: &[(usize, f64)], index: &SuccessIndex, limit: usize) -> Vec<String> {
    hits.iter()
        .take(limit)
        .map(|(idx, _)| index.cases[*idx].id.clone())
        .collect()
}

fn component_label(techniques: &[String], proof_role: &Option<String>) -> String {
    let base = techniques.join(" + ");
    match proof_role {
        Some(role) => format!("{base} [{role}]"),
        None => base,
    }
}

/// Effective exclusion: the CLI flag or the profile default.
pub fn effective_exclude_grh(profile: &TargetProfile, flag: bool) -> bool {
    flag || profile.default_exclude_grh
}

/// Mine the index against one target profile and produce a deterministic report.
pub fn mine(
    index: &SuccessIndex,
    profile: &TargetProfile,
    options: &MineOptions,
) -> Result<MineReport, String> {
    if options.top == 0 || options.top > MAX_TOP {
        return Err(format!("top must be an integer from 1 to {MAX_TOP}"));
    }
    profile.validate()?;
    let pairs = build_pair_map(&index.cooccurrence);
    let exclude_grh = effective_exclude_grh(profile, options.exclude_grh);

    // Score every case once (without exclusion) so the gap audit can report
    // conditional evidence even when exclude_grh is in force.
    let mut all_scores: Vec<(usize, CaseScore)> = Vec::new();
    for (idx, case) in index.cases.iter().enumerate() {
        if let Some(scored) = score_case(profile, case, &pairs, false) {
            all_scores.push((idx, scored));
        }
    }

    // Requirement audit against the corpus.
    let total_requirement_weight: f64 = profile.requirements.iter().map(|r| r.weight).sum();
    let mut supports: Vec<RequirementSupport> = Vec::with_capacity(profile.requirements.len());
    for req in &profile.requirements {
        let mut unconditional: Vec<(usize, f64)> = Vec::new();
        let mut conditional: Vec<(usize, f64)> = Vec::new();
        for (idx, scored) in &all_scores {
            let case = &index.cases[*idx];
            if !req.matches(case) {
                continue;
            }
            if case.unconditional {
                unconditional.push((*idx, scored.score));
            } else {
                conditional.push((*idx, scored.score));
            }
        }
        sort_hits(&mut unconditional);
        sort_hits(&mut conditional);
        let status = if !unconditional.is_empty() {
            "covered_unconditionally"
        } else if !conditional.is_empty() {
            "conditional_only"
        } else {
            "missing"
        };
        supports.push(RequirementSupport {
            status,
            unconditional,
            conditional,
        });
    }
    let covered_requirement_weight: f64 = profile
        .requirements
        .iter()
        .zip(supports.iter())
        .filter(|(_, s)| s.status == "covered_unconditionally")
        .map(|(req, _)| req.weight)
        .sum();
    let covered_requirements = supports
        .iter()
        .filter(|s| s.status == "covered_unconditionally")
        .count() as u64;
    let missing_requirements = profile.requirements.len() as u64 - covered_requirements;
    let coverage = if total_requirement_weight > 0.0 {
        round6(covered_requirement_weight / total_requirement_weight)
    } else {
        0.0
    };
    let reachability_class = if missing_requirements == 0 {
        "R0"
    } else if coverage >= 0.5 {
        "R1"
    } else {
        "R2"
    };
    let missing_ids: Vec<String> = profile
        .requirements
        .iter()
        .zip(supports.iter())
        .filter(|(_, s)| s.status != "covered_unconditionally")
        .map(|(req, _)| req.id.clone())
        .collect();
    let reachability_reason = match reachability_class {
        "R0" => format!(
            "All {} route requirements are covered by unconditional indexed cases (weighted coverage 1.0); the reusable components can be combined directly.",
            profile.requirements.len()
        ),
        "R1" => format!(
            "{covered_requirements}/{} route requirements (weighted coverage {coverage}) have unconditional reusable components; {} bridge lemma(s) remain missing ({}), to be built by composing the reusable components.",
            profile.requirements.len(),
            missing_requirements,
            missing_ids.join(", ")
        ),
        _ => format!(
            "Only weighted coverage {coverage} of route requirements has unconditional support; the missing core bridges ({}) have conditional-only or no support, so the target route stays open (R2).",
            missing_ids.join(", ")
        ),
    };

    let mut requirements = Vec::new();
    let mut reusable_components = Vec::new();
    let mut missing_bridge_lemmas = Vec::new();
    let mut missing_reqs: Vec<&RouteRequirement> = Vec::new();
    for (req, support) in profile.requirements.iter().zip(supports.iter()) {
        let best_unconditional = top_ids(&support.unconditional, index, EVIDENCE_LIMIT);
        let conditional_ids = top_ids(&support.conditional, index, EVIDENCE_LIMIT);
        requirements.push(RequirementAudit {
            id: req.id.clone(),
            description: req.description.clone(),
            bridge_lemma: req.bridge_lemma.clone(),
            blocked_route: req.blocked_route.clone(),
            required_techniques: req.techniques.clone(),
            required_role: req.proof_role.clone(),
            weight: req.weight,
            status: support.status.to_string(),
            unconditional_support_count: support.unconditional.len() as u64,
            conditional_support_count: support.conditional.len() as u64,
            best_unconditional_case_ids: best_unconditional.clone(),
            conditional_case_ids: conditional_ids.clone(),
        });
        if support.status == "covered_unconditionally" {
            reusable_components.push(ReusableComponent {
                requirement_id: req.id.clone(),
                component: component_label(&req.techniques, &req.proof_role),
                techniques: req.techniques.clone(),
                proof_role: req.proof_role.clone(),
                description: req.description.clone(),
                unconditional_support_count: support.unconditional.len() as u64,
                evidence_case_ids: best_unconditional,
            });
        } else {
            missing_reqs.push(req);
            missing_bridge_lemmas.push(MissingBridgeLemma {
                requirement_id: req.id.clone(),
                bridge_lemma: req.bridge_lemma.clone(),
                description: req.description.clone(),
                blocked_route: req.blocked_route.clone(),
                required_techniques: req.techniques.clone(),
                required_role: req.proof_role.clone(),
                weight: req.weight,
                support_level: if support.conditional.is_empty() {
                    "absent".to_string()
                } else {
                    "conditional_only".to_string()
                },
                conditional_support_count: support.conditional.len() as u64,
                conditional_case_ids: conditional_ids,
                reachability_impact: if coverage >= 0.5 {
                    "R1".to_string()
                } else {
                    "R2".to_string()
                },
            });
        }
    }

    let migration_gap_audit = MigrationGapAudit {
        target_profile: profile.name.clone(),
        exclude_grh,
        reachability_class: reachability_class.to_string(),
        reachability_reason,
        unconditional_requirement_coverage: coverage,
        covered_requirement_weight: round6(covered_requirement_weight),
        total_requirement_weight: round6(total_requirement_weight),
        covered_requirements,
        missing_requirements,
        requirements,
        reusable_components,
        missing_bridge_lemmas,
    };

    // Top-K cases: eligible (exclusion applied) and ranked by score desc, id asc.
    let mut eligible: Vec<(usize, CaseScore)> = all_scores
        .iter()
        .filter(|(idx, _)| !exclude_grh || index.cases[*idx].unconditional)
        .cloned()
        .collect();
    eligible.sort_by(|a, b| {
        b.1.score
            .total_cmp(&a.1.score)
            .then_with(|| index.cases[a.0].id.cmp(&index.cases[b.0].id))
    });
    let mut top_cases = Vec::new();
    for (rank, (idx, scored)) in eligible.iter().take(options.top).enumerate() {
        let case = &index.cases[*idx];
        let satisfied: Vec<&RouteRequirement> = profile
            .requirements
            .iter()
            .filter(|r| r.matches(case))
            .collect();
        let missing: Vec<&RouteRequirement> = profile
            .requirements
            .iter()
            .filter(|r| !r.matches(case))
            .collect();
        let weight_satisfied: f64 = satisfied.iter().map(|r| r.weight).sum();
        let weight_ratio = if total_requirement_weight > 0.0 {
            round6(weight_satisfied / total_requirement_weight)
        } else {
            0.0
        };
        let case_class = if missing.is_empty() {
            "R0"
        } else if case.unconditional && !satisfied.is_empty() {
            "R1"
        } else {
            "R2"
        };
        top_cases.push(RankedCase {
            rank: rank + 1,
            case: case.clone(),
            score: scored.score,
            technique_coverage: scored.coverage,
            unconditional_compatibility: scored.compatibility,
            cooccurrence_salience: scored.salience,
            matched_techniques: scored.matched_techniques.clone(),
            migration_gap: CaseMigrationGap {
                reusable_components: satisfied.iter().map(|r| r.id.clone()).collect(),
                satisfied_techniques: scored.matched_techniques.clone(),
                missing_bridge_lemmas: missing.iter().map(|r| r.id.clone()).collect(),
                requirement_weight_satisfied: weight_ratio,
                reachability_class: case_class.to_string(),
            },
        });
    }

    // Tool proposals: merge missing requirements sharing one technique/role signature.
    struct ProposalGroup<'a> {
        key: Vec<String>,
        role: Option<String>,
        requirements: Vec<&'a RouteRequirement>,
    }
    let mut groups: Vec<ProposalGroup> = Vec::new();
    for req in &missing_reqs {
        let mut key: Vec<String> = req.techniques.clone();
        key.sort();
        key.dedup();
        let role = req.proof_role.clone();
        if let Some(group) = groups.iter_mut().find(|g| g.key == key && g.role == role) {
            group.requirements.push(req);
        } else {
            groups.push(ProposalGroup {
                key,
                role,
                requirements: vec![req],
            });
        }
    }
    let mut tool_proposals = Vec::new();
    for group in &groups {
        let mut combination = group.key.clone();
        combination.sort_by_key(|t| {
            crate::techniques::TECHNIQUES
                .iter()
                .position(|x| x == t)
                .unwrap_or(usize::MAX)
        });
        let mut unconditional_hits: Vec<(usize, usize)> = Vec::new();
        let mut conditional_hits: Vec<(usize, usize)> = Vec::new();
        let mut cooccurrence_count = 0u64;
        for (idx, case) in index.cases.iter().enumerate() {
            if !combination
                .iter()
                .all(|t| case.techniques.iter().any(|ct| ct == t))
            {
                continue;
            }
            cooccurrence_count += 1;
            if case.unconditional {
                unconditional_hits.push((idx, case.techniques.len()));
            } else {
                conditional_hits.push((idx, case.techniques.len()));
            }
        }
        unconditional_hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        conditional_hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let unconditional_ids: Vec<String> = unconditional_hits
            .iter()
            .take(EVIDENCE_LIMIT)
            .map(|(idx, _)| index.cases[*idx].id.clone())
            .collect();
        let conditional_ids: Vec<String> = conditional_hits
            .iter()
            .take(EVIDENCE_LIMIT)
            .map(|(idx, _)| index.cases[*idx].id.clone())
            .collect();
        let blocked_route_weight: f64 = group.requirements.iter().map(|r| r.weight).sum();
        let coverage_routes = group.requirements.len();
        let priority_score = round6(
            blocked_route_weight
                * (1.0 + 0.25 * (coverage_routes.saturating_sub(1)) as f64)
                * (1.0 + (1.0 + cooccurrence_count as f64).ln()),
        );
        let remaining_missing = missing_requirements.saturating_sub(coverage_routes as u64);
        let reachability_if_built = if remaining_missing == 0 {
            "R0"
        } else if coverage >= 0.5 {
            "R1"
        } else {
            "R2"
        };
        let requirement_ids: Vec<String> =
            group.requirements.iter().map(|r| r.id.clone()).collect();
        let mut routes: Vec<String> = group
            .requirements
            .iter()
            .map(|r| r.blocked_route.clone())
            .collect();
        routes.dedup();
        let title = format!(
            "Special-purpose bridge kit: {} ({})",
            component_label(&combination, &group.role),
            requirement_ids.join(", ")
        );
        let id_material = format!(
            "{}\n{}\n{}",
            combination.join("|"),
            group.role.clone().unwrap_or_default(),
            requirement_ids.join("|")
        );
        let proposal_id = format!("pt-{}", &sha256_hex(id_material.as_bytes())[..12]);
        let rationale = format!(
            "Unlocks {coverage_routes} blocked route(s) (requirement weight {blocked_route_weight}); {cooccurrence_count} indexed case(s) carry the technique combination, of which {unconditional_partial_support} are unconditional and {conditional_partial_support} are conditional. {}",
            if conditional_hits.is_empty() {
                "No conditional precedent exists; the bridge must be proved from reusable unconditional components."
            } else {
                "Conditional precedent exists and can guide the bridge, but it must be rebuilt unconditionally before it is usable under exclude_grh."
            },
            unconditional_partial_support = unconditional_hits.len(),
            conditional_partial_support = conditional_hits.len(),
        );
        tool_proposals.push(ToolProposal {
            rank: 0,
            proposal_id,
            title,
            target_requirement_ids: requirement_ids,
            target_blocked_routes: routes,
            blocked_route_coverage: coverage_routes,
            blocked_route_weight: round6(blocked_route_weight),
            technique_combination: combination,
            required_proof_role: group.role.clone(),
            cooccurrence_count,
            unconditional_partial_support_count: unconditional_hits.len() as u64,
            conditional_partial_support_count: conditional_hits.len() as u64,
            unconditional_evidence_case_ids: unconditional_ids,
            conditional_evidence_case_ids: conditional_ids,
            priority_score,
            reachability_if_built: reachability_if_built.to_string(),
            rationale,
        });
    }
    tool_proposals.sort_by(|a, b| {
        b.priority_score
            .total_cmp(&a.priority_score)
            .then_with(|| a.proposal_id.cmp(&b.proposal_id))
    });
    for (i, proposal) in tool_proposals.iter_mut().enumerate() {
        proposal.rank = i + 1;
    }

    let corpus_cooccurrence_top = CooccurrenceRanking {
        bigrams: index
            .cooccurrence
            .bigrams
            .iter()
            .take(TOP_COOCCURRENCE)
            .cloned()
            .collect(),
        trigrams: index
            .cooccurrence
            .trigrams
            .iter()
            .take(TOP_COOCCURRENCE)
            .cloned()
            .collect(),
    };

    let report = MineReport {
        schema_version: REPORT_SCHEMA_VERSION,
        generator: INDEX_GENERATOR.to_string(),
        generator_version: env!("CARGO_PKG_VERSION").to_string(),
        index_sha256: index.canonical_sha256.clone(),
        target_profile: profile.clone(),
        options: MineOptionsInfo {
            exclude_grh,
            top: options.top,
        },
        index_summary: IndexSummary::from_index(index),
        scoring: ScoringSpec::default(),
        migration_gap_audit,
        top_cases,
        tool_proposals,
        corpus_cooccurrence_top,
        canonical_sha256: String::new(),
    };
    let digest = report.compute_canonical_sha256();
    Ok(MineReport {
        canonical_sha256: digest,
        ..report
    })
}

/// Verify an index against `mine` constraints: schema version matches this crate.
pub fn check_index_schema(index: &SuccessIndex) -> Result<(), String> {
    if index.schema_version != INDEX_SCHEMA_VERSION {
        return Err(format!(
            "unsupported success index schema_version {} (expected {})",
            index.schema_version, INDEX_SCHEMA_VERSION
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_mine_reports_missing_major_arc_bridge_and_tool_proposal() {
        let index = SuccessIndex::builtin();
        let profile = TargetProfile::builtin("strong_goldbach_reflected_parity").unwrap();
        // Explicitly request the GRH-free view; built-in profiles no longer
        // exclude the locally proved GRH/RH cases by default.
        let report = mine(
            &index,
            &profile,
            &MineOptions {
                exclude_grh: true,
                top: 10,
            },
        )
        .expect("mine");
        assert!(report.options.exclude_grh);
        let audit = &report.migration_gap_audit;
        assert_eq!(audit.reachability_class, "R1");
        assert!(audit.unconditional_requirement_coverage >= 0.5);
        assert_eq!(audit.missing_requirements, 1);
        let missing = &audit.missing_bridge_lemmas[0];
        assert_eq!(missing.requirement_id, "REQ-MAJOR-ARC-DISTRIBUTION");
        assert_eq!(missing.support_level, "conditional_only");
        assert!(missing.conditional_support_count >= 2);
        assert!(audit
            .reusable_components
            .iter()
            .any(|c| c.requirement_id == "REQ-VAUGHAN-BILINEAR"));
        // Every returned case is unconditional under the profile default.
        assert!(!report.top_cases.is_empty());
        for ranked in &report.top_cases {
            assert!(ranked.case.unconditional);
            assert!(!ranked.case.assumes_grh);
            assert_eq!(
                ranked.score,
                round6(
                    ranked.technique_coverage
                        * ranked.unconditional_compatibility
                        * ranked.cooccurrence_salience
                )
            );
        }
        // Scores are non-increasing.
        for pair in report.top_cases.windows(2) {
            assert!(pair[0].score >= pair[1].score);
        }
        // One proposal for the missing bridge.
        assert_eq!(report.tool_proposals.len(), 1);
        let proposal = &report.tool_proposals[0];
        assert_eq!(
            proposal.target_requirement_ids,
            vec!["REQ-MAJOR-ARC-DISTRIBUTION".to_string()]
        );
        assert_eq!(proposal.blocked_route_coverage, 1);
        assert!(proposal.conditional_partial_support_count >= 2);
        assert!(proposal.cooccurrence_count >= 2);
    }

    #[test]
    fn builtin_profiles_allow_proved_grh_cases_by_default() {
        let index = SuccessIndex::builtin();
        let profile = TargetProfile::builtin("strong_goldbach_reflected_parity").unwrap();
        let report = mine(
            &index,
            &profile,
            &MineOptions {
                exclude_grh: false,
                top: 50,
            },
        )
        .expect("mine");
        assert!(!report.options.exclude_grh);
        assert!(
            report
                .top_cases
                .iter()
                .any(|ranked| ranked.case.assumes_grh),
            "the built-in fixture must expose its GRH-labelled case when not explicitly excluded"
        );
    }

    #[test]
    fn excluding_grh_removes_all_conditional_cases_from_top_list() {
        let index = SuccessIndex::builtin();
        let profile = TargetProfile::builtin("blue_linnik_short_shift_minor_arc").unwrap();
        let report = mine(
            &index,
            &profile,
            &MineOptions {
                exclude_grh: true,
                top: 50,
            },
        )
        .expect("mine");
        for ranked in &report.top_cases {
            assert!(ranked.case.unconditional);
            assert!(!ranked.case.assumes_grh && !ranked.case.assumes_rh && !ranked.case.assumes_eh);
        }
        assert!(report
            .top_cases
            .iter()
            .all(|r| !r.case.decl_name.contains("siegel_walfisz")));
    }

    #[test]
    fn report_is_deterministic_and_self_verifying() {
        let index = SuccessIndex::builtin();
        let profile = TargetProfile::builtin("harman_bilinear_sieve_improvement").unwrap();
        let options = MineOptions {
            exclude_grh: true,
            top: 10,
        };
        let a = mine(&index, &profile, &options).unwrap();
        let b = mine(&index, &profile, &options).unwrap();
        assert_eq!(a.to_canonical_json(), b.to_canonical_json());
        assert_eq!(a.canonical_sha256, b.canonical_sha256);
        assert_eq!(a.canonical_sha256.len(), 64);
        assert_eq!(a.compute_canonical_sha256(), a.canonical_sha256);
        assert!(!a.top_cases.is_empty());
    }

    #[test]
    fn custom_profile_can_be_mined() {
        let index = SuccessIndex::builtin();
        let profile = TargetProfile::from_json_str(
            r#"{
              "name": "custom_kloosterman",
              "title": "Custom Kloosterman target",
              "obstacle": "Cancel Kloosterman sums with large sieve",
              "target_shift_regime": "custom",
              "techniques": [
                {"technique": "kloosterman_weil", "weight": 1.0},
                {"technique": "large_sieve", "weight": 1.0}
              ],
              "requirements": [
                {"id": "R1", "description": "cancellation", "bridge_lemma": "Kloosterman-Weil bound",
                 "techniques": ["kloosterman_weil"], "proof_role": "exponential_sum_cancellation",
                 "weight": 1.0, "blocked_route": "Kloosterman cancellation"}
              ]
            }"#,
        )
        .unwrap();
        let report = mine(
            &index,
            &profile,
            &MineOptions {
                exclude_grh: true,
                top: 5,
            },
        )
        .unwrap();
        assert_eq!(report.migration_gap_audit.reachability_class, "R0");
        assert!(report.tool_proposals.is_empty());
        assert_eq!(
            report.top_cases[0].case.decl_name,
            "kloosterman_weil_cancellation"
        );
    }
}
