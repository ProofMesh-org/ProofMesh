#[tokio::test]
async fn first_login_auto_provisions_new_user_and_authenticates() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let flow = flow_for(repo.clone(), 101, "new-user", vec![]);
    let token = complete_login(&flow, 1000.).await;

    assert_eq!(
        flow.session(&token, 1002.).await.unwrap(),
        Some(("new-user".into(), true))
    );
    let (member_id, roles) = fetch_member(&pool, 101).await.unwrap();
    assert_eq!(member_id, "new-user");
    assert_eq!(
        roles,
        vec!["draft_verifier".to_string(), "prover".to_string()]
    );

    let ctx = web_auth(repo)
        .resolve_identity(Credentials::Bearer(&token), 1002.)
        .await
        .unwrap();
    assert_eq!(ctx.member_id.as_deref(), Some("new-user"));
    assert_eq!(ctx.primary_role.as_deref(), Some("prover"));
    assert!(!ctx.trusted_verifier);
    assert_eq!(
        ctx.roles,
        BTreeSet::from(["draft_verifier".to_string(), "prover".to_string()])
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn invalid_or_overlong_login_falls_back_to_gh_id() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let overlong = "a".repeat(33);
    let cred_like = "pmi_0123456789abcdefghijklmnop";
    for (idx, login) in [overlong.as_str(), "-bad-start", cred_like]
        .into_iter()
        .enumerate()
    {
        let github_id = 200 + idx as i64;
        let flow = flow_for(repo.clone(), github_id, login, vec![]);
        let token = complete_login(&flow, 1000.).await;
        assert_eq!(
            flow.session(&token, 1002.).await.unwrap(),
            Some((login.into(), true))
        );
        let (member_id, roles) = fetch_member(&pool, github_id).await.unwrap();
        assert_eq!(member_id, format!("gh-{github_id}"));
        assert_eq!(
            roles,
            vec!["draft_verifier".to_string(), "prover".to_string()]
        );
    }
    assert_eq!(member_count(&pool).await, 3);
    cleanup.finish().await;
}

#[tokio::test]
async fn reserved_and_colliding_login_falls_back_to_gh_id() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_member(&pool, 10, "octo-orig", "Octo", &["planner"], 100.).await;

    let reserved_flow = flow_for(repo.clone(), 20, "alice", vec!["Alice".into()]);
    let reserved_token = complete_login(&reserved_flow, 1000.).await;
    assert_eq!(
        reserved_flow.session(&reserved_token, 1002.).await.unwrap(),
        Some(("alice".into(), true))
    );
    assert_eq!(fetch_member(&pool, 20).await.unwrap().0, "gh-20");

    let collide_flow = flow_for(repo, 21, "octo", vec![]);
    let collide_token = complete_login(&collide_flow, 1010.).await;
    assert_eq!(
        collide_flow.session(&collide_token, 1012.).await.unwrap(),
        Some(("octo".into(), true))
    );
    assert_eq!(fetch_member(&pool, 21).await.unwrap().0, "gh-21");

    assert_eq!(member_count(&pool).await, 3);
    let (member_id, roles) = fetch_member(&pool, 10).await.unwrap();
    assert_eq!(member_id, "Octo");
    assert_eq!(roles, vec!["planner".to_string()]);
    cleanup.finish().await;
}

#[tokio::test]
async fn first_login_never_reenables_removed_member() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_member(&pool, 30, "ex-member", "ex-member", &[], 100.).await;

    let flow = flow_for(repo.clone(), 30, "ex-member", vec![]);
    let token = complete_login(&flow, 1000.).await;
    assert_eq!(flow.session(&token, 1002.).await.unwrap(), None);
    let (_, roles) = fetch_member(&pool, 30).await.unwrap();
    assert!(roles.is_empty());
    assert!(matches!(
        web_auth(repo)
            .resolve_identity(Credentials::Bearer(&token), 1002.)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    cleanup.finish().await;
}

#[tokio::test]
async fn first_login_preserves_already_bound_and_demoted_members() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_member(
        &pool,
        50,
        "ada",
        "Ada",
        &["prover", "trusted_verifier"],
        100.,
    )
    .await;
    seed_member(&pool, 51, "demoted", "demoted", &["prover"], 100.).await;

    let ada_flow = flow_for(repo.clone(), 50, "ada", vec![]);
    let ada_token = complete_login(&ada_flow, 1000.).await;
    assert_eq!(
        ada_flow.session(&ada_token, 1002.).await.unwrap(),
        Some(("ada".into(), true))
    );

    let demoted_flow = flow_for(repo, 51, "demoted", vec![]);
    let demoted_token = complete_login(&demoted_flow, 1010.).await;
    assert_eq!(
        demoted_flow.session(&demoted_token, 1012.).await.unwrap(),
        Some(("demoted".into(), true))
    );

    let (ada_id, ada_roles) = fetch_member(&pool, 50).await.unwrap();
    assert_eq!(ada_id, "Ada");
    assert_eq!(
        ada_roles,
        vec!["prover".to_string(), "trusted_verifier".to_string()]
    );
    let (_, demoted_roles) = fetch_member(&pool, 51).await.unwrap();
    assert_eq!(demoted_roles, vec!["prover".to_string()]);
    cleanup.finish().await;
}
