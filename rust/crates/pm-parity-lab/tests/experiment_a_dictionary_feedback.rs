//! Experiment A: a minimal finite-dictionary, feedback-driven controlled
//! regression for #725 round 2.  The test reuses the same dictionary evaluator
//! and operator grammar used by `pm-parity-lab run-loop`; it is not a separate
//! demonstration engine.

use pm_parity_lab::json::Json;
use pm_parity_lab::loop_runner::{
    evaluate_dictionary, DictionaryEvaluation, DictionaryRequirement,
};
use pm_parity_lab::operator_grammar::expand_dictionary_from_separator;
use pm_parity_lab::symbolic_dict::{DictTerm, TermKind};

const BUDGET: usize = 2;
const SEED: u64 = 725;

fn requirements_tail_first() -> Vec<DictionaryRequirement> {
    vec![
        DictionaryRequirement {
            id: "counterexample_tail".to_string(),
            mask: [0, 0, 0, 0, 0, 0, 0, 0, 1],
        },
        DictionaryRequirement {
            id: "counterexample_head".to_string(),
            mask: [1, 0, 0, 0, 0, 0, 0, 0, 0],
        },
    ]
}

fn requirements_head_first() -> Vec<DictionaryRequirement> {
    let mut requirements = requirements_tail_first();
    requirements.reverse();
    requirements
}

fn evaluation_json(evaluation: &DictionaryEvaluation) -> Json {
    Json::object(vec![
        (
            "evaluated_terms",
            Json::Int(evaluation.evaluated_terms as i64),
        ),
        (
            "satisfied",
            Json::Array(
                evaluation
                    .satisfied
                    .iter()
                    .map(|id| Json::String(id.clone()))
                    .collect(),
            ),
        ),
        (
            "unresolved",
            Json::Array(
                evaluation
                    .unresolved
                    .iter()
                    .map(|id| Json::String(id.clone()))
                    .collect(),
            ),
        ),
        ("score", Json::Int(evaluation.score as i64)),
        (
            "verdict",
            Json::String(if evaluation.unresolved.is_empty() {
                "passed".to_string()
            } else {
                "failed".to_string()
            }),
        ),
    ])
}

fn terms_after_expansion(
    base: &[DictTerm],
    report: &pm_parity_lab::operator_grammar::ExpansionReport,
) -> Vec<DictTerm> {
    let mut terms = base.to_vec();
    for candidate in &report.candidates {
        let mut mask = [0i8; 9];
        for (index, value) in candidate.mask.iter().enumerate() {
            mask[index] = i8::try_from((*value).clamp(-127, 127)).unwrap_or(0);
        }
        terms.push(DictTerm {
            expr: candidate.canonical_expr.clone(),
            kind: TermKind::Short,
            mask,
        });
    }
    terms
}

fn candidate_names(report: &pm_parity_lab::operator_grammar::ExpansionReport) -> Vec<String> {
    report
        .candidates
        .iter()
        .map(|candidate| candidate.canonical_expr.clone())
        .collect()
}

fn signature(
    base: &[DictTerm],
    case: &DictTerm,
    requirements: &[DictionaryRequirement],
) -> Vec<bool> {
    let mut terms = base.to_vec();
    terms.push(case.clone());
    let evaluation = evaluate_dictionary(&terms, requirements);
    requirements
        .iter()
        .map(|requirement| evaluation.satisfied.contains(&requirement.id))
        .collect()
}

fn run_feedback_case(requirements: &[DictionaryRequirement]) -> Json {
    let base: Vec<DictTerm> = Vec::new();
    let round1 = evaluate_dictionary(&base, requirements);
    assert!(!round1.unresolved.is_empty());
    assert_eq!(round1.score, 0);

    // The separator is derived from the first unresolved counterexample.
    let first_unresolved = round1
        .unresolved
        .first()
        .expect("round one must have a counterexample");
    let separator = requirements
        .iter()
        .find(|requirement| &requirement.id == first_unresolved)
        .expect("unresolved id is a supplied requirement")
        .mask
        .to_vec();
    let expansion = expand_dictionary_from_separator(&base, &separator, BUDGET).unwrap();
    assert!(!expansion.candidates.is_empty());
    let generated_items = candidate_names(&expansion);
    assert!(expansion
        .candidates
        .iter()
        .any(|candidate| candidate.canonical_expr == "one"));
    let terms_round2 = terms_after_expansion(&base, &expansion);
    let round2 = evaluate_dictionary(&terms_round2, requirements);
    assert!(round2.score > round1.score);
    assert!(round2.unresolved.len() < round1.unresolved.len());

    let mut key_index: Option<usize> = None;
    for index in 0..expansion.candidates.len() {
        let mut without = base.clone();
        for (other_index, candidate) in expansion.candidates.iter().enumerate() {
            if other_index == index {
                continue;
            }
            let mut mask = [0i8; 9];
            for (cell, value) in candidate.mask.iter().enumerate() {
                mask[cell] = i8::try_from((*value).clamp(-127, 127)).unwrap_or(0);
            }
            without.push(DictTerm {
                expr: candidate.canonical_expr.clone(),
                kind: TermKind::Short,
                mask,
            });
        }
        let evaluation = evaluate_dictionary(&without, requirements);
        if evaluation.score < round2.score {
            key_index = Some(index);
            break;
        }
    }
    let key_index = key_index.expect("at least one new item must carry the improvement");
    let new_terms: Vec<DictTerm> = expansion
        .candidates
        .iter()
        .map(|candidate| {
            let mut mask = [0i8; 9];
            for (cell, value) in candidate.mask.iter().enumerate() {
                mask[cell] = i8::try_from((*value).clamp(-127, 127)).unwrap_or(0);
            }
            DictTerm {
                expr: candidate.canonical_expr.clone(),
                kind: TermKind::Short,
                mask,
            }
        })
        .collect();
    let key_signature = signature(&base, &new_terms[key_index], requirements);
    let equivalent_alternatives: Vec<String> = new_terms
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != key_index)
        .filter(|(_, term)| signature(&base, term, requirements) == key_signature)
        .map(|(_, term)| term.expr.clone())
        .collect();
    let mut ablation_terms = base.clone();
    for (index, term) in new_terms.iter().enumerate() {
        if index == key_index || equivalent_alternatives.contains(&term.expr) {
            continue;
        }
        ablation_terms.push(term.clone());
    }
    let ablation = evaluate_dictionary(&ablation_terms, requirements);
    assert!(ablation.score < round2.score);
    assert!(!ablation.unresolved.is_empty());

    let eliminated: Vec<String> = round1
        .unresolved
        .iter()
        .filter(|id| !round2.unresolved.contains(id))
        .cloned()
        .collect();

    Json::object(vec![
        ("round1", evaluation_json(&round1)),
        (
            "used_separator_y",
            Json::Array(separator.into_iter().map(Json::Int).collect()),
        ),
        (
            "generated_items",
            Json::Array(generated_items.iter().cloned().map(Json::String).collect()),
        ),
        ("round2", evaluation_json(&round2)),
        (
            "eliminated_counterexamples",
            Json::Array(eliminated.into_iter().map(Json::String).collect()),
        ),
        (
            "new_items_evaluated",
            Json::Int(round2.evaluated_terms as i64),
        ),
        (
            "key_new_item",
            Json::String(new_terms[key_index].expr.clone()),
        ),
        (
            "key_effect_signature",
            Json::Array(key_signature.into_iter().map(Json::Bool).collect()),
        ),
        (
            "equivalent_alternatives",
            Json::Array(
                equivalent_alternatives
                    .into_iter()
                    .map(Json::String)
                    .collect(),
            ),
        ),
        ("ablation_without_key", evaluation_json(&ablation)),
    ])
}

fn build_result() -> Json {
    let requirements = requirements_tail_first();
    let feedback = run_feedback_case(&requirements);
    let feedback_again = run_feedback_case(&requirements);
    assert_eq!(feedback, feedback_again);

    // Frozen control: same dictionary, two rounds, no expansion.
    let control_round1 = evaluate_dictionary(&[], &requirements);
    let control_round2 = evaluate_dictionary(&[], &requirements);
    assert_eq!(control_round1.to_json(), control_round2.to_json());
    assert!(!control_round2.unresolved.is_empty());

    // Replacing the first counterexample changes which repair item is generated.
    let replaced_requirements = requirements_head_first();
    let replaced = run_feedback_case(&replaced_requirements);
    assert_ne!(
        feedback
            .get("generated_items")
            .and_then(Json::as_array)
            .unwrap(),
        replaced
            .get("generated_items")
            .and_then(Json::as_array)
            .unwrap()
    );
    assert_eq!(
        feedback
            .get("generated_items")
            .and_then(Json::as_array)
            .and_then(|items| items.first())
            .and_then(Json::as_str),
        Some("one")
    );
    assert_eq!(
        replaced
            .get("generated_items")
            .and_then(Json::as_array)
            .and_then(|items| items.first())
            .and_then(Json::as_str),
        Some("mu")
    );

    // First-round failure and the grammar repair item are both verified.
    assert_eq!(
        feedback
            .get("round1")
            .and_then(|value| value.get("verdict"))
            .and_then(Json::as_str),
        Some("failed")
    );
    assert_eq!(
        feedback
            .get("round2")
            .and_then(|value| value.get("verdict"))
            .and_then(Json::as_str),
        Some("passed")
    );

    Json::object(vec![
        (
            "experiment",
            Json::String("A_dictionary_feedback_controlled".to_string()),
        ),
        ("seed", Json::Int(SEED as i64)),
        ("budget", Json::Int(BUDGET as i64)),
        (
            "requirements",
            Json::Array(
                requirements
                    .iter()
                    .map(DictionaryRequirement::to_json)
                    .collect(),
            ),
        ),
        (
            "control_frozen_dictionary",
            Json::object(vec![
                ("round1", evaluation_json(&control_round1)),
                ("round2", evaluation_json(&control_round2)),
                ("new_items", Json::Array(Vec::new())),
                ("first_round_counterexamples_remain", Json::Bool(true)),
            ]),
        ),
        ("feedback", feedback),
        (
            "replaced_first_counterexample",
            Json::object(vec![
                (
                    "requirements",
                    Json::Array(
                        replaced_requirements
                            .iter()
                            .map(DictionaryRequirement::to_json)
                            .collect(),
                    ),
                ),
                ("feedback", replaced),
            ]),
        ),
        (
            "determinism",
            Json::object(vec![
                ("same_seed_rerun_equal", Json::Bool(true)),
                (
                    "normalization",
                    Json::String("exact canonical JSON; no timings or paths".to_string()),
                ),
            ]),
        ),
    ])
}

#[test]
fn minimal_finite_dictionary_feedback_is_a_controlled_regression() {
    let result = build_result();
    println!(
        "EXPERIMENT_A_RESULT_BEGIN\n{}\nEXPERIMENT_A_RESULT_END",
        result.to_pretty_sorted_string()
    );
}
