//! Deterministic scoring shared by the miner and the MCP search surface.
//!
//! `score = technique_coverage × unconditional_compatibility × cooccurrence_salience`

use crate::index::{CaseRecord, Cooccurrence};
use crate::profiles::TargetProfile;
use std::collections::HashMap;

/// Round to six decimal places so equal scores compare identically everywhere.
pub fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

/// Unconditional compatibility factor:
/// * unconditional cases: `1.0`;
/// * conditional cases: `0.4`, multiplied by `0.8` per GRH, `0.7` per RH and
///   `0.6` per EH assumption.
pub fn compatibility(case: &CaseRecord) -> f64 {
    if case.unconditional {
        return 1.0;
    }
    let mut value = 0.4;
    if case.assumes_grh {
        value *= 0.8;
    }
    if case.assumes_rh {
        value *= 0.7;
    }
    if case.assumes_eh {
        value *= 0.6;
    }
    value
}

pub fn pair_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Unordered bigram count index built once from the corpus co-occurrence table.
pub fn build_pair_map(cooccurrence: &Cooccurrence) -> HashMap<(String, String), u64> {
    let mut map = HashMap::new();
    for entry in &cooccurrence.bigrams {
        let (a, b) = (&entry.techniques[0], &entry.techniques[1]);
        map.insert(pair_key(a, b), entry.count);
    }
    map
}

/// Cross-problem co-occurrence salience in `[1.0, ...)`.
///
/// For every matched profile technique `t` and every other weighted profile
/// technique `u`, accumulate `weight(u) * ln(1 + count_cases_with_both(t, u))`
/// and divide by the total profile weight.  `salience = 1 + 0.1 * mean`.
pub fn salience(
    profile: &TargetProfile,
    matched: &[String],
    pairs: &HashMap<(String, String), u64>,
) -> f64 {
    if matched.is_empty() {
        return 1.0;
    }
    let mut sum = 0.0;
    let mut weight = 0.0;
    let mut terms = 0.0;
    for t in matched {
        for tw in &profile.techniques {
            if tw.technique == *t {
                continue;
            }
            let count = pairs.get(&pair_key(t, &tw.technique)).copied().unwrap_or(0) as f64;
            sum += tw.weight * (1.0 + count).ln();
            weight += tw.weight;
            terms += 1.0;
        }
    }
    if weight <= 0.0 || terms == 0.0 {
        return 1.0;
    }
    round6(1.0 + 0.1 * (sum / weight))
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseScore {
    pub coverage: f64,
    pub compatibility: f64,
    pub salience: f64,
    pub score: f64,
    pub matched_techniques: Vec<String>,
}

/// Score one case against a profile.  Returns `None` when the case is excluded
/// (`exclude_grh` and not unconditional) or matches no weighted technique.
pub fn score_case(
    profile: &TargetProfile,
    case: &CaseRecord,
    pairs: &HashMap<(String, String), u64>,
    exclude_grh: bool,
) -> Option<CaseScore> {
    if exclude_grh && !case.unconditional {
        return None;
    }
    let matched = profile.matched_techniques(&case.techniques);
    if matched.is_empty() {
        return None;
    }
    let coverage = round6(profile.coverage(&case.techniques));
    if coverage <= 0.0 {
        return None;
    }
    let compat = round6(compatibility(case));
    let sal = salience(profile, &matched, pairs);
    let score = round6(coverage * compat * sal);
    Some(CaseScore {
        coverage,
        compatibility: compat,
        salience: sal,
        score,
        matched_techniques: matched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::BigramEntry;

    fn unconditional_case(techniques: &[&str]) -> CaseRecord {
        CaseRecord {
            id: "sc-test".into(),
            file_path: "fixture/test.lean".into(),
            corpus_source: "toolkit".into(),
            namespace: String::new(),
            decl_name: "test".into(),
            qualified_name: "test".into(),
            kind: "theorem".into(),
            line_no: 1,
            signature_excerpt: "theorem test : True".into(),
            imports: vec![],
            unconditional: true,
            assumes_grh: false,
            assumes_rh: false,
            assumes_eh: false,
            techniques: techniques.iter().map(|s| s.to_string()).collect(),
            proof_role: "helper_lemma".into(),
        }
    }

    #[test]
    fn compatibility_and_salience_are_deterministic() {
        let profile = TargetProfile::builtin("harman_bilinear_sieve_improvement").unwrap();
        let cooccurrence = Cooccurrence {
            bigrams: vec![BigramEntry {
                techniques: ["selberg_sieve".into(), "vaughan_decomp".into()],
                count: 7,
            }],
            trigrams: vec![],
        };
        let pairs = build_pair_map(&cooccurrence);
        let matched = vec!["vaughan_decomp".to_string()];
        let sal = salience(&profile, &matched, &pairs);
        assert!(sal >= 1.0);
        let expected = 1.0
            + 0.1
                * (profile
                    .techniques
                    .iter()
                    .filter(|tw| tw.technique != "vaughan_decomp")
                    .map(|tw| {
                        let c = if tw.technique == "large_sieve" { 7 } else { 0 } as f64;
                        tw.weight * (1.0 + c).ln()
                    })
                    .sum::<f64>()
                    / profile
                        .techniques
                        .iter()
                        .filter(|tw| tw.technique != "vaughan_decomp")
                        .map(|tw| tw.weight)
                        .sum::<f64>());
        assert!((sal - round6(expected)).abs() < 1e-9, "{sal} vs {expected}");

        let case = unconditional_case(&["vaughan_decomp"]);
        let scored = score_case(&profile, &case, &pairs, true).expect("eligible");
        assert_eq!(scored.compatibility, 1.0);
        assert_eq!(
            scored.score,
            round6(scored.coverage * scored.compatibility * scored.salience)
        );

        let mut conditional = case.clone();
        conditional.unconditional = false;
        conditional.assumes_grh = true;
        assert!(score_case(&profile, &conditional, &pairs, true).is_none());
        let conditional_score = score_case(&profile, &conditional, &pairs, false).unwrap();
        assert!((conditional_score.compatibility - 0.32).abs() < 1e-12);
        assert!(conditional_score.score < scored.score);
    }
}
