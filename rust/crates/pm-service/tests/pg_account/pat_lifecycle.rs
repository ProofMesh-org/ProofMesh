#[tokio::test]
async fn pat_create_list_trust_and_revoke_enforce_grants() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PatTokenService::new(repo).with_secrets(FixedSecrets::new());

    let caller_roles = BTreeSet::from(["planner".to_string(), "draft_verifier".to_string()]);
    let created = svc
        .create_pat(
            "Euler_1",
            &caller_roles,
            CreatePatInput {
                label: "cli".into(),
                roles: Some(vec!["maintainer".into(), "verifier".into()]),
                expires_hours: Some(24.0),
            },
            1000.0,
        )
        .await
        .unwrap();
    assert!(created.token.starts_with(PAT_PREFIX));
    assert_eq!(created.pat.role, "planner");
    assert_eq!(created.pat.roles, vec!["planner", "verifier"]);
    assert_eq!(created.pat.label, "cli");
    assert_eq!(created.pat.expires_at, Some(1000.0 + 24.0 * 3600.0));
    assert!(created.pat.active);

    // Caller cannot mint roles above own grants
    let escalated = svc
        .create_pat(
            "Euler_1",
            &caller_roles,
            CreatePatInput {
                label: "bad".into(),
                roles: Some(vec!["admin".into()]),
                expires_hours: None,
            },
            1005.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(escalated, DomainError::Forbidden(_)));

    // Own PAT list includes token metadata
    let own = svc.list_own_pats("Euler_1", 1010.0).await.unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].token_id, created.pat.token_id);

    // Promote to trusted_verifier (built-in verifier_workers retired in migration 0026)
    let promoted = svc
        .set_member_token_trusted(&created.pat.token_id, true, 1030.0)
        .await
        .unwrap();
    assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);

    // Revoke token -> subsequent trust change rejected
    let revoked = svc
        .revoke_member_token(&created.pat.token_id, 1040.0)
        .await
        .unwrap();
    assert!(!revoked.active);
    assert!(matches!(
        svc.set_member_token_trusted(&created.pat.token_id, false, 1050.0)
            .await
            .unwrap_err(),
        DomainError::BadRequest(_)
    ));
    cleanup.finish().await;
}

#[tokio::test]
async fn pat_enforces_active_cap_and_own_revocation_scope() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PatTokenService::new(repo).with_secrets(FixedSecrets::new());
    let roles = BTreeSet::from(["prover".to_string()]);

    let mut first_id = String::new();
    for i in 0..PAT_MAX_ACTIVE_PER_MEMBER {
        let created = svc
            .create_pat(
                "Ada",
                &roles,
                CreatePatInput {
                    label: format!("tok-{i}"),
                    roles: Some(vec!["member".into()]),
                    expires_hours: None,
                },
                1000.0 + i as f64,
            )
            .await
            .unwrap();
        if i == 0 {
            first_id = created.pat.token_id;
        }
    }
    let over_cap = svc
        .create_pat(
            "Ada",
            &roles,
            CreatePatInput {
                label: "too-many".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            2000.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(over_cap, DomainError::Conflict(_)));

    // Another member cannot revoke Ada's PAT
    assert!(matches!(
        svc.revoke_own_pat("Bob", &first_id, 2001.0)
            .await
            .unwrap_err(),
        DomainError::NotFound(_)
    ));

    // Revoking one frees a slot under the active cap
    let revoked = svc.revoke_own_pat("Ada", &first_id, 2002.0).await.unwrap();
    assert!(!revoked.active);
    let replacement = svc
        .create_pat(
            "Ada",
            &roles,
            CreatePatInput {
                label: "replacement".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            2003.0,
        )
        .await
        .unwrap();
    assert!(replacement.pat.active);
    cleanup.finish().await;
}
