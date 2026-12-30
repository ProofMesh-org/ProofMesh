use super::*;

#[test]
fn proposal_review_requires_a_named_independent_member() {
    let mut reviewer = PlannerActor {
        role: "planner".into(),
        member_id: None,
    };
    for member in [None, Some(""), Some("  ")] {
        reviewer.member_id = member.map(str::to_owned);
        for proposer in ["anonymous", "AnOnYmOuS", "", "  ", "Alice"] {
            assert!(matches!(
                reviewer.check_independent_review(proposer),
                Err(DomainError::Forbidden(code)) if code == "named_member_required"
            ));
        }
    }
    reviewer.member_id = Some("Alice".into());
    assert!(matches!(
        reviewer.check_independent_review(" aLiCe "),
        Err(DomainError::Forbidden(code)) if code == "self_review_forbidden"
    ));
    assert!(reviewer.check_independent_review("anonymous").is_ok());
    assert!(reviewer.check_independent_review("Bob").is_ok());
}

#[test]
fn ownership_check_matches_assert_can_manage_task() {
    let admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("root".into()),
    };
    assert!(check_can_manage_task(&admin, Some("alice"), &[], false).is_ok());
    assert!(check_can_manage_task(&admin, Some("alice"), &[], true).is_ok());

    let host_token = PlannerActor {
        role: "planner".into(),
        member_id: None,
    };
    assert!(check_can_manage_task(&host_token, Some("alice"), &[], false).is_ok());
    assert!(check_can_manage_task(&host_token, Some("alice"), &[], true).is_ok());

    let owner = PlannerActor {
        role: "planner".into(),
        member_id: Some("alice".into()),
    };
    assert!(check_can_manage_task(&owner, Some("alice"), &["bob".into()], false).is_ok());
    assert!(check_can_manage_task(&owner, Some("alice"), &["bob".into()], true).is_ok());

    let co = PlannerActor {
        role: "planner".into(),
        member_id: Some("bob".into()),
    };
    assert!(check_can_manage_task(&co, Some("alice"), &["bob".into()], false).is_ok());
    assert!(matches!(
        check_can_manage_task(&co, Some("alice"), &["bob".into()], true),
        Err(DomainError::Forbidden(_))
    ));

    let other_planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("eve".into()),
    };
    assert!(matches!(
        check_can_manage_task(&other_planner, Some("alice"), &["bob".into()], false),
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        check_can_manage_task(&other_planner, Some("alice"), &["bob".into()], true),
        Err(DomainError::Forbidden(_))
    ));
    assert!(check_can_manage_task(&other_planner, None, &[], false).is_ok());
    assert!(check_can_manage_task(&other_planner, None, &[], true).is_ok());

    let prover = PlannerActor {
        role: "prover".into(),
        member_id: Some("charlie".into()),
    };
    assert!(matches!(
        check_can_manage_task(&prover, Some("alice"), &["bob".into()], false),
        Err(DomainError::Forbidden(_))
    ));
}

#[test]
fn routing_and_tag_validators_match_service_py() {
    assert_eq!(validate_node_difficulty("hard").unwrap(), "hard");
    assert!(validate_node_difficulty("extreme").is_err());
    assert_eq!(
        validate_model_tier("min_tier", Some("A")).unwrap(),
        Some("A".into())
    );
    assert_eq!(validate_model_tier("min_tier", Some("")).unwrap(), None);
    assert!(validate_model_tier("min_tier", Some("U")).is_err());

    let tags = compute_updated_task_tags(
        &[],
        Some(&[
            " number-theory ".into(),
            "number-theory".into(),
            "".into(),
            "algebra".into(),
        ]),
    )
    .unwrap();
    assert_eq!(tags, vec!["number-theory", "algebra"]);
}
