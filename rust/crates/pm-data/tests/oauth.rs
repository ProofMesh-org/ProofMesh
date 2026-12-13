use pm_data::{
    MockOAuthRepository, OAuthClientRecord, OAuthCodeRecord, OAuthRepository, OAuthTokenRecord,
    PgOAuthRepository, PgPoolConfig, PgPoolHandle,
};

fn token(id: &str, refresh: bool) -> OAuthTokenRecord {
    OAuthTokenRecord {
        id: id.into(),
        token_hash: format!("digest-{id}"),
        client_id: "client".into(),
        member_id: String::new(),
        roles: Default::default(),
        family: "family".into(),
        expires_at: 100.,
        refresh,
        used: false,
        revoked: false,
        last_used_at: 1.,
    }
}
async fn seed(repo: &dyn OAuthRepository) {
    repo.register(
        OAuthClientRecord {
            client_id: "client".into(),
            client_name: "test".into(),
            redirect_uris: vec!["https://example.org".into()],
        },
        0.,
    )
    .await
    .unwrap();
    repo.issue_code(
        "digest".into(),
        OAuthCodeRecord {
            client_id: "client".into(),
            redirect_uri: "https://example.org".into(),
            challenge: "challenge".into(),
            resource: Some("resource".into()),
            member_id: "Ada".into(),
            roles: ["prover".into()].into(),
            expires_at: 5.,
        },
    )
    .await
    .unwrap();
}
async fn exchange(
    repo: &dyn OAuthRepository,
    resource: &str,
    id: &str,
) -> Result<bool, pm_data::DataError> {
    repo.exchange_code(
        "digest",
        "client",
        "https://example.org",
        Some(resource),
        "challenge",
        1.,
        token("access", false),
        token(id, true),
    )
    .await
}
async fn check(repo: &dyn OAuthRepository) {
    assert!(repo.client("client").await.unwrap().is_some());
    assert!(!exchange(repo, "other", "refresh").await.unwrap());
    assert!(exchange(repo, "resource", "refresh").await.unwrap());
    assert!(!exchange(repo, "resource", "second").await.unwrap());
    assert!(repo.resolve("digest-refresh", 2.).await.unwrap().is_none());
    assert!(!repo.revoke_member_grant("Bob", "access").await.unwrap());
    assert_eq!(
        repo.resolve("digest-access", 2.)
            .await
            .unwrap()
            .unwrap()
            .member_id,
        "Ada"
    );
    assert!(repo
        .refresh(
            "digest-refresh",
            "client",
            3.,
            token("new", false),
            token("next", true)
        )
        .await
        .unwrap());
    assert!(repo.resolve("digest-new", 4.).await.unwrap().is_some());
    assert!(!repo
        .refresh(
            "digest-refresh",
            "client",
            5.,
            token("bad", false),
            token("again", true)
        )
        .await
        .unwrap());
    assert!(repo.resolve("digest-new", 6.).await.unwrap().is_none());
}
#[tokio::test]
async fn mock_oauth_contract() {
    let repo = MockOAuthRepository::new();
    seed(&repo).await;
    check(&repo).await;
}

#[tokio::test]
async fn pg_oauth_reconnect_and_failed_pair_rollback() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_oauth_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            let pool = PgPoolHandle::connect_isolated(&config).await.unwrap();
            pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
                .await
                .unwrap();
            let repo = PgOAuthRepository::new(pool.clone());
            seed(&repo).await;
            // Duplicating the first id forces the second INSERT to fail.
            assert!(exchange(&repo, "resource", "access").await.is_err());
            pool.close().await;
            let pool = PgPoolHandle::connect_isolated(&config).await.unwrap();
            let repo = PgOAuthRepository::new(pool.clone());
            check(&repo).await;
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
