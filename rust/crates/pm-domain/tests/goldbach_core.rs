use pm_domain::{goldbach_gap, goldbach_receipt, submission_identity, validate_member_roles};
use serde_json::json;

/// Cross-check the pure part of the legacy Goldbach contract in one place.
/// Database orchestration and the Python outbox transition enum remain outside
/// this test because they have different runtime owners.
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

    let key = goldbach_receipt::submit_key("L-demo-1", &"a".repeat(64)).unwrap();
    assert_eq!(
        submission_identity::deterministic_submission_uuid(&key),
        submission_identity::deterministic_submission_uuid(&key)
    );

    let (primary, roles) = validate_member_roles(&["draft_verifier".into()], None).unwrap();
    assert_eq!(primary, "draft_verifier");
    assert!(roles.iter().any(|role| role == "draft_verifier"));
    assert!(validate_member_roles(&["verifier".into(), "draft_verifier".into()], None).is_err());
}
