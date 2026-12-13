use pm_domain::{goldbach_gap, goldbach_receipt, submission_identity, validate_member_roles};
use serde_json::json;

/// Cross-check the pure part of the legacy Goldbach contract in one place.
#[test]
fn goldbach_pure_projection_identity_and_roles_match_legacy_contract() {
    let gap = json!({
        "id": "L-demo-1",
        "module": "Conjectures.Demo.GapOne",
        "statement": "∀ n : Nat, n%2 = n%2",
        "imports": ["Mathlib"]
    });
    let public = goldbach_gap::public_gap(&gap).unwrap();
    assert_eq!(public.task_id, "L-demo-1");
    assert_eq!(public.module_name, "Conjectures.Demo.GapOne");
    assert!(public.frozen_statement.contains("n % 2"));
    assert_eq!(public.imports, vec!["Mathlib"]);

    let mut compact = gap.clone();
    compact["statement"] = json!("n%2 = 0");
    assert_eq!(
        goldbach_gap::public_gap(&compact).unwrap().frozen_statement,
        "n % 2 = 0"
    );
    let key = goldbach_receipt::submit_key("L-demo-1", &"a".repeat(64)).unwrap();
    assert!(submission_identity::deterministic_submission_uuid(&key).is_some());
    assert_eq!(
        submission_identity::deterministic_submission_uuid(&key),
        submission_identity::deterministic_submission_uuid(&key)
    );

    let (primary, roles) = validate_member_roles(&["draft_verifier".into()], None).unwrap();
    assert_eq!(primary, "draft_verifier");
    assert!(roles.iter().any(|role| role == "draft_verifier"));
    assert!(validate_member_roles(&["verifier".into(), "draft_verifier".into()], None).is_err());
}

#[test]
fn goldbach_outbox_and_gateway_transitions_match_legacy_contract() {
    use pm_domain::{
        goldbach_outbox::*,
        goldbach_retry::{classify_http_error, ErrorClass},
    };
    for (from, to) in [
        ("PENDING", "DISPATCHING"),
        ("DISPATCHING", "REMOTE_ACCEPTED"),
        ("REMOTE_ACCEPTED", "RECONCILED"),
        ("FAILED_RETRYABLE", "DISPATCHING"),
    ] {
        assert_eq!(outbox_transition(from, to), Some(to));
    }
    for (from, to) in [
        ("RECONCILED", "PENDING"),
        ("DISPATCHING", "RECONCILED"),
        ("DISPATCHING", "DISPATCHING"),
        ("FAILED_TERMINAL", "DISPATCHING"),
    ] {
        assert_eq!(outbox_transition(from, to), None);
    }
    assert_eq!(gateway_transition(None, "claiming"), Some("claiming"));
    assert_eq!(
        gateway_transition(Some("claiming"), "claimed"),
        Some("claimed")
    );
    for (from, to) in [
        ("unknown", "claiming"),
        ("accepted", "checking"),
        ("checking", "submitted"),
        ("kernel_verified", "checking"),
    ] {
        assert_eq!(gateway_transition(Some(from), to), None);
    }
    for code in [408, 429, 503] {
        assert_eq!(classify_http_error(code), Some(ErrorClass::Retryable));
    }
    for code in [400, 403, 404, 409, 422] {
        assert_eq!(classify_http_error(code), Some(ErrorClass::Terminal));
    }
}
