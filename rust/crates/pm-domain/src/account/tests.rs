use super::*;

#[test]
fn goldbach_draft_roles_preserve_the_primary_member_role() {
    let draft = "draft_verifier";
    assert!(is_verifier_role(draft));
    let (primary, roles) = validate_member_roles(&[draft.into()], Some(draft)).unwrap();
    assert_eq!(primary, draft);
    assert_eq!(roles, [draft]);
    let (primary, _) = validate_member_roles(&["prover".into(), draft.into()], None).unwrap();
    assert_eq!(primary, "prover");
    assert!(matches!(
        validate_member_roles(&["verifier".into(), draft.into()], None),
        Err(DomainError::BadRequest(message)) if message == "conflicting verifier roles"
    ));
}

#[test]
fn canonical_three_tier_roles_normalize_cleanly() {
    let (primary, roles) = validate_member_roles(&["member".into()], None).unwrap();
    assert_eq!(primary, "prover");
    assert_eq!(roles, vec!["prover"]);
    assert_eq!(CanonicalRole::tier_for_roles(&roles), CanonicalRole::Member);

    let (primary, roles) = validate_member_roles(&["maintainer".into()], None).unwrap();
    assert_eq!(primary, "planner");
    assert_eq!(roles, vec!["planner"]);
    assert_eq!(
        CanonicalRole::tier_for_roles(&roles),
        CanonicalRole::Maintainer
    );

    let (primary, roles) = validate_member_roles(&["admin".into()], None).unwrap();
    assert_eq!(primary, "admin");
    assert_eq!(roles, vec!["admin"]);
    assert_eq!(CanonicalRole::tier_for_roles(&roles), CanonicalRole::Admin);
}

#[test]
fn member_id_matches_ascii_32_contract() {
    assert_eq!(validate_member_id("  Ada_01-x.y ").unwrap(), "Ada_01-x.y");
    assert!(validate_member_id("").is_err());
    assert!(validate_member_id("-bad").is_err());
    assert!(validate_member_id(&"a".repeat(33)).is_err());
    assert!(validate_member_id("中文名").is_err());
}

#[test]
fn secret_pattern_detects_tokens_and_ignores_normal_text() {
    let fake_pat = format!("pmt_{}", "a".repeat(43));
    let fake_agent = format!("pm_agent_{}", "B".repeat(43));
    assert!(contains_proofmesh_secret(&fake_pat));
    assert!(contains_proofmesh_secret(&format!("note: {fake_agent}!")));
    assert!(!contains_proofmesh_secret("pmt_short_token"));
    assert!(!contains_proofmesh_secret("pm_short_token"));
}

#[test]
fn secret_hint_matches_format() {
    assert_eq!(secret_hint("pmt_1234567890abcdef"), "pmt_12…cdef");
}

#[test]
fn effective_token_roles_blocks_downgraded_grants_and_preserves_promoted_subsets() {
    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
    // Downgraded admin loses admin PAT completely.
    assert!(effective_token_roles(&s(&["admin"]), &s(&["prover"])).is_empty());
    assert!(effective_token_roles(&s(&["admin"]), &s(&["planner"])).is_empty());
    assert!(effective_token_roles(&s(&["admin"]), &s(&[])).is_empty());
    // Downgraded trusted_verifier loses trusted_verifier while keeping prover.
    assert_eq!(
        effective_token_roles(
            &s(&["prover", "trusted_verifier"]),
            &s(&["prover", "draft_verifier"]),
        ),
        s(&["prover"])
    );
    // Promotion preserves least-privilege scoped PATs.
    assert_eq!(
        effective_token_roles(&s(&["prover"]), &s(&["planner"])),
        s(&["prover"])
    );
    assert_eq!(
        effective_token_roles(&s(&["draft_verifier"]), &s(&["trusted_verifier"])),
        s(&["draft_verifier"])
    );
}
