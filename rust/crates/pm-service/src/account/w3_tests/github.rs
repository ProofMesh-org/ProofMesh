#[tokio::test]
async fn account_read_returns_401_for_empty_or_expired_and_403_for_removed_member() {
    let svc_none = GitHubAccountService::new(StubAccountRepo::default());
    assert!(matches!(
        svc_none.account_read("", json!({}), 100.0).await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc_none
            .account_read("pm_web_expired_token", json!({}), 100.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    let svc_removed = GitHubAccountService::new(StubAccountRepo {
        session: Some(GitHubSessionRecord {
            github_id: 47,
            login: "removed-gh".into(),
            expires_at: 9999.0,
            member: Some(GitHubMemberRecord {
                github_id: 47,
                login: "removed-gh".into(),
                member_id: "removed".into(),
                roles: Vec::new(),
                joined_at: 10.0,
            }),
        }),
        ..Default::default()
    });
    assert!(matches!(
        svc_removed
            .account_read("pm_web_valid_but_removed", json!({}), 100.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));
}

#[tokio::test]
async fn manage_github_normalizes_and_validates_expected_roles_cas() {
    let last_action = Arc::new(Mutex::new(None));
    let svc = GitHubAccountService::new(StubAccountRepo {
        session: None,
        last_action: last_action.clone(),
        ..Default::default()
    });

    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 42,
            "roles": ["maintainer"],
            "expected_roles": ["member", "draft_verifier"],
        }),
        100.0,
    )
    .await
    .unwrap();
    match last_action.lock().unwrap().take().unwrap() {
        GitHubManagement::Membership {
            uid,
            roles,
            expected_roles,
        } => {
            assert_eq!(uid, 42);
            assert_eq!(roles, Some(vec!["planner".to_string()]));
            assert_eq!(
                expected_roles,
                Some(vec!["draft_verifier".to_string(), "prover".to_string()])
            );
        }
        GitHubManagement::List | GitHubManagement::Search { .. } => {
            panic!("expected Membership")
        }
    }

    // Empty expected_roles (e.g. re-activating a removed member) is valid.
    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 42,
            "roles": ["member"],
            "expected_roles": [],
        }),
        100.0,
    )
    .await
    .unwrap();
    match last_action.lock().unwrap().take().unwrap() {
        GitHubManagement::Membership { expected_roles, .. } => {
            assert_eq!(expected_roles, Some(Vec::new()));
        }
        GitHubManagement::List | GitHubManagement::Search { .. } => {
            panic!("expected Membership")
        }
    }

    // Invalid expected_roles type or unknown role token -> 400 BadRequest.
    for bad in [
        json!({"action": "remove", "github_id": 42, "expected_roles": "prover"}),
        json!({"action": "remove", "github_id": 42, "expected_roles": ["bogus_role"]}),
    ] {
        assert!(matches!(
            svc.manage_github(bad, 100.0).await,
            Err(DomainError::BadRequest(_))
        ));
    }
}
