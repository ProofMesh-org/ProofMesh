#[tokio::test]
async fn github_oauth_flow_atomic_session_and_manage() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let pats = PatTokenService::new(repo).with_secrets(FixedSecrets::new());

    let started = svc.begin_oauth_flow("/", 500.0).await.unwrap();
    let browser = FixedSecrets::new();
    let callback_state = browser.token_urlsafe(32).unwrap();
    let expected_verifier = browser.token_urlsafe(48).unwrap();
    assert_eq!(started.state, callback_state);
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, "wrong", "code123", 510.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    let (verifier, next) = svc
        .consume_oauth_flow(&callback_state, &started.state, "code123", 510.0)
        .await
        .unwrap();
    assert_eq!(verifier, expected_verifier);
    assert_eq!(next, "/");
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, &started.state, "code123", 511.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // First session creation atomically provisions the default member row
    let bearer = svc
        .create_web_session(42, "ada-gh", &[], 520.0)
        .await
        .unwrap();
    assert!(bearer.starts_with(GITHUB_WEB_TOKEN_PREFIX));
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["draft_verifier".to_string(), "prover".to_string()])
    );

    let read = svc.account_read(&bearer, json!({}), 525.0).await.unwrap();
    assert_eq!(read.member_id.as_deref(), Some("ada-gh"));
    assert_eq!(read.tier, Some(CanonicalRole::Member));
    assert!(read.pending.is_none());
    assert!(read.devices.is_empty());

    // Mint a PAT for ada-gh, then remove via admin manage_github -> revokes session & PAT
    let pat = pats
        .create_pat(
            "ada-gh",
            &BTreeSet::from(["prover".to_string()]),
            CreatePatInput {
                label: "laptop".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            526.0,
        )
        .await
        .unwrap();
    let promoted = svc
        .manage_github(
            json!({"action": "roles", "github_id": 42, "roles": ["maintainer"]}),
            528.0,
        )
        .await
        .unwrap();
    assert!(promoted["deadline"].is_null());
    assert_eq!(promoted["requests"], json!([]));
    assert_eq!(promoted["audit"], json!([]));
    assert_eq!(promoted["legacy"], json!([]));
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["planner".to_string()])
    );

    svc.manage_github(json!({"action": "remove", "github_id": 42}), 530.0)
        .await
        .unwrap();
    assert_eq!(fetch_member_roles(&pool, 42).await, Some(Vec::new()));
    assert!(!svc.logout(&bearer).await.unwrap());
    let own = pats.list_own_pats("ada-gh", 531.0).await.unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].token_id, pat.pat.token_id);
    assert!(!own[0].active);
    cleanup.finish().await;
}

#[tokio::test]
async fn first_login_auto_provisions_idempotently_and_preserves_custom_and_removed_members() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let github = GitHubAccountService::new(repo).with_secrets(FixedSecrets::new());

    // First login auto-provisions default low-tier grants
    let s1 = github
        .create_web_session(42, "ada-gh", &[], 500.0)
        .await
        .unwrap();
    let s2 = github
        .create_web_session(42, "ada-gh", &[], 510.0)
        .await
        .unwrap();
    assert_ne!(s1, s2);
    assert_eq!(member_count(&pool).await, 1);
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["draft_verifier".to_string(), "prover".to_string()])
    );

    // Removed member (`roles = []`) stays rejected and is never re-enabled
    seed_member(&pool, 47, "removed-gh", "removed", &[], 400.0).await;
    let removed_sess = github
        .create_web_session(47, "removed-gh", &[], 520.0)
        .await
        .unwrap();
    assert_eq!(fetch_member_roles(&pool, 47).await, Some(Vec::new()));
    assert!(matches!(
        github
            .account_read(&removed_sess, json!({}), 521.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // Demoted member (`["prover"]`) does not regain `draft_verifier`
    seed_member(&pool, 48, "demoted-gh", "demoted", &["prover"], 400.0).await;
    github
        .create_web_session(48, "demoted-gh", &[], 530.0)
        .await
        .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 48).await,
        Some(vec!["prover".to_string()])
    );

    // Existing custom maintainer/planner member survives re-login untouched
    seed_member(&pool, 49, "linus-gh", "linus", &["planner"], 400.0).await;
    github
        .create_web_session(49, "linus-gh", &[], 540.0)
        .await
        .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 49).await,
        Some(vec!["planner".to_string()])
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn admin_notices_maintenance_and_runtime_settings_cas() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = AdminControlService::new(repo);

    let m = svc.set_maintenance(true, 100.0).await.unwrap();
    assert!(m.enabled);

    // Idempotent publish + conflict on mismatched reuse
    let input = PublishNoticeInput {
        publisher: "admin".into(),
        request_key: "rk-1".into(),
        body: "Scheduled pause".into(),
        audience: "agent".into(),
        level: "warning".into(),
        public: false,
        action: "pause".into(),
        task_id: None,
        starts_at: Some(200.0),
        expires_at: Some(900.0),
        deadline: None,
    };
    let mut secret_notice = input.clone();
    secret_notice.audience = "human".into();
    secret_notice.public = true;
    secret_notice.action = "inform".into();
    secret_notice.body = format!("example pm_agent_{}", "x".repeat(43));
    assert!(matches!(
        svc.publish_notice(secret_notice, 200.0).await,
        Err(DomainError::BadRequest(_))
    ));

    let n1 = svc.publish_notice(input.clone(), 200.0).await.unwrap();
    assert_eq!(n1.deadline, Some(500.0));
    let n2 = svc.publish_notice(input.clone(), 205.0).await.unwrap();
    assert_eq!(n1.id, n2.id);

    // Cannot revoke non-inform notice
    assert!(matches!(
        svc.revoke_notice(n1.id, "admin", 210.0).await.unwrap_err(),
        DomainError::BadRequest(_)
    ));
    cleanup.finish().await;
}

#[tokio::test]
async fn account_read_unauthorized_and_manage_github_cas_last_admin_guard() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = GitHubAccountService::new(repo).with_secrets(FixedSecrets::new());

    // C-005: empty and expired/missing bearers return Unauthorized (401).
    assert!(matches!(
        svc.account_read("", json!({}), 600.0).await.unwrap_err(),
        DomainError::Unauthorized(_)
    ));
    assert!(matches!(
        svc.account_read("pm_web_expired", json!({}), 600.0)
            .await
            .unwrap_err(),
        DomainError::Unauthorized(_)
    ));

    // C-007: seed sole active admin, verify CAS mismatch & last-admin lockout -> 409,
    // and verify roles are emitted as a JSON array.
    seed_member(&pool, 801, "admin-one", "admin-one", &["admin"], 500.0).await;
    let listed = svc.manage_github(json!({}), 601.0).await.unwrap();
    let row = listed["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["github_id"] == 801)
        .unwrap();
    assert_eq!(row["roles"], json!(["admin"]));

    assert!(matches!(
        svc.manage_github(
            json!({
                "action": "roles",
                "github_id": 801,
                "roles": ["member"],
                "expected_roles": ["member"],
            }),
            602.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));
    assert!(matches!(
        svc.manage_github(
            json!({
                "action": "remove",
                "github_id": 801,
                "expected_roles": ["admin"],
            }),
            603.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));

    // Adding a second admin unlocks demoting the first.
    seed_member(&pool, 802, "admin-two", "admin-two", &["admin"], 501.0).await;
    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 801,
            "roles": ["maintainer"],
            "expected_roles": ["admin"],
        }),
        604.0,
    )
    .await
    .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 801).await,
        Some(vec!["planner".to_string()])
    );
    cleanup.finish().await;
}
