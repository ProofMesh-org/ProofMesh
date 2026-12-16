//! Fixed review-regression samples for the #725 promotion gate (#729 round 2).

use pm_service::mcp::promotion_gate::{
    default_failure_ledger, evaluate_promotion_candidate, parse_promotion_candidate,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const SAMPLES: &str = include_str!("fixtures/parity_promotion_false_pass.json");

fn samples() -> Value {
    serde_json::from_str(SAMPLES).expect("regression fixture JSON")
}

#[test]
fn minimal_insufficient_evidence_false_pass_sample_is_now_blocked() {
    let fixture = samples();
    for case in fixture["cases"].as_array().expect("cases") {
        let candidate_value = &case["candidate"];
        let candidate = parse_promotion_candidate(&candidate_value.to_string())
            .expect("fixture candidate parses");
        let decision =
            evaluate_promotion_candidate(&candidate, &BTreeSet::new(), default_failure_ledger());
        let expected = &case["expected"];
        assert_eq!(decision.allowed, expected["allowed"].as_bool().unwrap());
        assert_eq!(decision.tier.as_str(), expected["tier"].as_str().unwrap());
        let expected_reason = expected["blocked_reason_contains"].as_str().unwrap();
        assert!(
            decision
                .blocked_reasons
                .iter()
                .any(|reason| reason == expected_reason),
            "expected blocking reason {expected_reason}, got {:?}",
            decision.blocked_reasons
        );
        assert_eq!(case["original_behavior"]["allowed"].as_bool(), Some(true));
        assert!(case["hit_basis"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        assert!(case["missing_theorem"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
    }
}

#[test]
fn fixed_parse_error_samples_return_machine_readable_reasons() {
    let fixture = samples();
    let base = &fixture["cases"][0]["candidate"];
    for case in fixture["parse_error_cases"]
        .as_array()
        .expect("parse cases")
    {
        let mut candidate = base.clone();
        if let Some(field) = case["remove_field"].as_str() {
            candidate.as_object_mut().unwrap().remove(field);
        }
        if let Some(mutation) = case["mutate"].as_object() {
            for (key, value) in mutation {
                candidate[key.as_str()] = value.clone();
            }
        }
        let reasons = parse_promotion_candidate(&candidate.to_string())
            .expect_err("sample must be rejected by the parser");
        let expected_fragment = case["expected_reason_contains"].as_str().unwrap();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains(expected_fragment)),
            "expected fragment {expected_fragment}, got {reasons:?}"
        );
    }
    assert_eq!(
        base["missing_inputs"][0]["tier"],
        json!("InsufficientEvidence")
    );
}
