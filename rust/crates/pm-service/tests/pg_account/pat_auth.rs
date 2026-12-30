#[tokio::test]
async fn pat_dynamic_role_intersection_and_revocation_expire_demotion_invalidate_auth() {
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let auth = AuthService::new(repo.clone(), StaticTokenConfig::default());
    let now = 10_000.0;

    seed_member(
        &pool,
        7001,
        "Ada",
        "Ada",
        &["planner", "draft_verifier"],
        1000.0,
    )
    .await;

    let insert_pat = |token_id: &str,
                      token: &str,
                      roles: serde_json::Value,
                      role: &str,
                      expires_at: Option<f64>| {
        let pool = pool.clone();
        let token_id = token_id.to_string();
        let token_hash = sha256_hex(token);
        let role = role.to_string();
        async move {
            sqlx::query(
                "INSERT INTO member_tokens(token_id, token_hash, token_hint, member_id, role, roles, created_at, expires_at)
                 VALUES ($1, $2, 'hint', 'Ada', $3, $4, 1000.0, $5)",
            )
            .bind(token_id)
            .bind(token_hash)
            .bind(role)
            .bind(roles.to_string())
            .bind(expires_at)
            .execute(pool.pool())
            .await
            .unwrap();
        }
    };

    // PAT1: PAT roles ["planner","draft_verifier"] while member roles are ["planner","draft_verifier"]
    // -> first check role intersection trims when member lacks draft_verifier.
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    let tok1 = "pmt_dynamic_roles_intersection_1";
    insert_pat(
        "tok-1",
        tok1,
        json!(["planner", "draft_verifier", "trusted_verifier"]),
        "planner",
        Some(now + 3600.0),
    )
    .await;

    let ctx = auth
        .resolve_identity(Credentials::Bearer(tok1), now)
        .await
        .unwrap();
    assert_eq!(ctx.member_id.as_deref(), Some("Ada"));
    assert_eq!(ctx.primary_role.as_deref(), Some("planner"));
    assert_eq!(
        ctx.roles,
        BTreeSet::from(["planner".to_string()]),
        "PAT roles trimmed to member's current roles"
    );
    assert!(!ctx.trusted_verifier);
    assert!(ctx.via_pat);
    assert!(auth
        .authenticate_mcp(Credentials::Bearer(tok1), now)
        .await
        .is_ok());

    // Member promoted to include draft_verifier: PAT still only grants its own intersection (draft_verifier joins).
    sqlx::query("UPDATE github_members SET roles = '[\"planner\",\"draft_verifier\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool()).await.unwrap();
    let ctx2 = auth
        .resolve_identity(Credentials::Bearer(tok1), now + 1.0)
        .await
        .unwrap();
    assert_eq!(
        ctx2.roles,
        BTreeSet::from(["planner".to_string(), "draft_verifier".to_string()])
    );

    // Member downgraded so planner no longer held: planner PAT's remaining role (if any) must exclude planner.
    // Give PAT roles ["planner", "trusted_verifier"] on a member with planner+trusted_verifier, then demote member to trusted_verifier only.
    let tok2 = "pmt_planner_trusted_combo_2";
    insert_pat(
        "tok-2",
        tok2,
        json!(["planner", "trusted_verifier"]),
        "planner",
        None,
    )
    .await;
    sqlx::query("UPDATE github_members SET roles = '[\"planner\",\"trusted_verifier\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool()).await.unwrap();
    let ctx3 = auth
        .resolve_identity(Credentials::Bearer(tok2), now)
        .await
        .unwrap();
    assert_eq!(ctx3.primary_role.as_deref(), Some("planner"));
    assert!(ctx3.roles.contains("trusted_verifier"));

    sqlx::query(
        "UPDATE github_members SET roles = '[\"trusted_verifier\"]' WHERE member_id = 'Ada'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let ctx4 = auth
        .resolve_identity(Credentials::Bearer(tok2), now + 1.0)
        .await
        .unwrap();
    assert!(
        !ctx4.roles.contains("planner"),
        "demoted member's old planner PAT must lose planner immediately"
    );
    assert_eq!(ctx4.primary_role.as_deref(), Some("trusted_verifier"));
    assert!(ctx4.verifier_only());
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok2), now + 2.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Member roles = [] (removed member) -> Unauthorized on both resolve_identity and authenticate_mcp.
    sqlx::query("UPDATE github_members SET roles = '[]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok2), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok2), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    // Restore member roles and test expires_at == now -> Unauthorized (expires_at > now strict check).
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    let tok3 = "pmt_expiry_boundary_token_3";
    insert_pat("tok-3", tok3, json!(["planner"]), "planner", Some(now)).await;
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok3), now).await,
        Err(DomainError::Unauthorized(_))
    ));
    // One second before expiry it still authenticates (control proving token_hash & roles are valid).
    assert!(auth
        .resolve_identity(Credentials::Bearer(tok3), now - 1.0)
        .await
        .is_ok());

    // Setting revoked_at immediately invalidates an otherwise valid non-expired PAT (use tok1).
    assert!(auth
        .resolve_identity(Credentials::Bearer(tok1), now)
        .await
        .is_ok());
    sqlx::query("UPDATE member_tokens SET revoked_at = $1 WHERE token_id = 'tok-1'")
        .bind(now - 1.0)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok1), now).await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok1), now).await,
        Err(DomainError::Unauthorized(_))
    ));

    cleanup.finish().await;
}

#[tokio::test]
async fn pat_auth_touches_last_used_at_and_default_slot_agent_id_is_deterministic() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let now = 1_700_001_000.0;
    seed_member(&pool, 909, "ada", "Ada", &["prover"], now - 100.0).await;

    let pat_svc = PatTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let caller_roles = BTreeSet::from(["prover".to_string()]);
    let issued = pat_svc
        .create_pat(
            "Ada",
            &caller_roles,
            CreatePatInput {
                label: "cli-test".into(),
                roles: Some(vec!["prover".into()]),
                expires_hours: None,
            },
            now,
        )
        .await
        .unwrap();
    assert!(issued.pat.last_used_at.is_none());

    let auth_svc = pm_service::auth::AuthService::new(
        repo.clone(),
        pm_service::auth::StaticTokenConfig::default(),
    );
    let _ctx = auth_svc
        .resolve_identity(
            pm_service::auth::Credentials::Bearer(&issued.token),
            now + 10.0,
        )
        .await
        .unwrap();
    let listed = pat_svc.list_own_pats("Ada", now + 10.0).await.unwrap();
    assert_eq!(listed[0].last_used_at, Some(now + 10.0));

    // Repeated read-only snapshots for a member without persisted slot rows must
    // return a stable deterministic slot-1 agent_id (never random per GET).
    let prover_svc = ProverInstanceService::new(repo, 4);
    let snap_a = prover_svc.snapshot("Ada", false, now + 20.0).await.unwrap();
    let snap_b = prover_svc.snapshot("Ada", false, now + 21.0).await.unwrap();
    assert_eq!(snap_a.agents[0].agent_id, snap_b.agents[0].agent_id);
    assert!(snap_a.agents[0].agent_id.starts_with("Ada:prover-"));

    cleanup.finish().await;
}

#[tokio::test]
async fn pg_member_token_lookup_distinguishes_member_disabled_from_permanently_invalid() {
    use pm_data::{AuthRepository, MemberTokenLookup};
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let now = 20_000.0;
    seed_member(&pool, 8101, "grace", "Grace", &["planner"], now - 100.0).await;

    let pat_svc = PatTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let caller_roles = BTreeSet::from(["planner".to_string()]);
    let issued = pat_svc
        .create_pat(
            "Grace",
            &caller_roles,
            CreatePatInput {
                label: "neg-cache-pg".into(),
                roles: Some(vec!["planner".into()]),
                expires_hours: Some(1.0),
            },
            now,
        )
        .await
        .unwrap();
    let hash = sha256_hex(&issued.token);

    // 1. Unknown hash -> PermanentlyInvalid.
    assert!(matches!(
        repo.member_token_lookup(&sha256_hex("pmt_unknown_hash"), now)
            .await
            .unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));

    // 2. Active token -> Active.
    assert!(matches!(
        repo.member_token_lookup(&hash, now).await.unwrap(),
        MemberTokenLookup::Active(_)
    ));

    // 3. Emptying member roles -> MemberDisabled (NOT negative-cached; restoring works at 0ms).
    let auth = AuthService::new(repo.clone(), StaticTokenConfig::default());
    sqlx::query("UPDATE github_members SET roles = '[]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 1.0).await.unwrap(),
        MemberTokenLookup::MemberDisabled
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 1.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    // Restore roles immediately -> AuthService must NOT be blocked by negative cache!
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    let restored = auth
        .resolve_identity(Credentials::Bearer(&issued.token), now + 1.5)
        .await
        .expect("restored member must authenticate immediately at 0ms");
    assert_eq!(restored.member_id.as_deref(), Some("Grace"));

    // 4. Disjoint member roles (prover vs planner-only PAT) -> MemberDisabled, also immediately recoverable.
    sqlx::query("UPDATE github_members SET roles = '[\"prover\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 2.0).await.unwrap(),
        MemberTokenLookup::MemberDisabled
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 2.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(auth
        .resolve_identity(Credentials::Bearer(&issued.token), now + 2.5)
        .await
        .is_ok());

    // 5. Expired and revoked tokens -> PermanentlyInvalid.
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 3600.0).await.unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));
    pat_svc
        .revoke_own_pat("Grace", &issued.pat.token_id, now + 3.0)
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 3.0).await.unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    cleanup.finish().await;
}
