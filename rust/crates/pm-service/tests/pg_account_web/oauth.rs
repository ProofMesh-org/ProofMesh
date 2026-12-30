#[tokio::test]
async fn canonical_origins() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let valid = |origin: &str| {
        GitHubWebService::new(
            repo.clone(),
            Arc::new(MockGitHubWebApi),
            "app",
            "fixture",
            origin,
        )
        .is_ok()
    };
    for origin in [
        "https://host.test/",
        "http://localhost:8080",
        "http://127.0.0.1",
        "http://[::1]",
    ] {
        assert!(valid(origin));
    }
    for origin in [
        "",
        "http://host.test",
        "https://user@host.test",
        "https://host.test/path",
        "https://host.test?query",
        "https://host.test#fragment",
        "http://localhost.evil",
    ] {
        assert!(!valid(origin));
    }
    cleanup.finish().await;
}

#[tokio::test]
async fn pkce_expiry_and_current_membership() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let flow = GitHubWebService::new(
        repo,
        Arc::new(MockGitHubWebApi),
        "app",
        "fixture",
        "https://host.test",
    )
    .unwrap()
    .with_open_registration(true);
    let (expired, _) = flow.start("/", 0.).await.unwrap();
    assert!(matches!(
        flow.finish(&expired, &expired, "code", 600.).await,
        Err(DomainError::Forbidden(_))
    ));
    let (failed, _) = flow.start("/", 600.).await.unwrap();
    assert!(matches!(
        flow.finish(&failed, &failed, "fail", 601.).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(matches!(
        flow.finish(&failed, &failed, "fail", 602.).await,
        Err(DomainError::Forbidden(_))
    ));
    let next = "/oauth/authorize?state=a%26b&redirect_uri=https%3A%2F%2Fexample.org";
    let (nonce, url) = flow.start(next, 700.).await.unwrap();
    let params = Url::parse(&url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(params["state"], nonce);
    assert!(!params.contains_key("next") && !params.contains_key("client_secret"));
    let (token, path) = flow
        .finish(&nonce, &nonce, &params["code_challenge"], 701.)
        .await
        .unwrap();
    assert_eq!(path, next);
    assert_eq!(
        flow.session(&token, 702.).await.unwrap(),
        Some(("octo".into(), true))
    );
    assert_eq!(flow.session(&token, 701. + 28800.).await.unwrap(), None);
    sqlx::query("UPDATE github_members SET roles = '[]' WHERE github_id = 42")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(flow.session(&token, 703.).await.unwrap(), None);
    cleanup.finish().await;
}
