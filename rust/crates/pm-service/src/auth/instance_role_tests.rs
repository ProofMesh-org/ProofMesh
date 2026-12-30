use super::*;
use async_trait::async_trait;
use pm_domain::*;

struct FakeAuthRepo {
    issuer_roles: Vec<String>,
}

#[async_trait]
impl AuthRepository for FakeAuthRepo {
    async fn member_token(
        &self,
        _token_hash: &str,
        _now: f64,
    ) -> Result<Option<MemberTokenRecord>, DataError> {
        Ok(Some(MemberTokenRecord {
            token_id: "tok".into(),
            member_id: "m1".into(),
            role: self.issuer_roles.first().cloned().unwrap_or_default(),
            roles: self.issuer_roles.clone(),
            label: String::new(),
            created_at: 0.0,
            expires_at: None,
            last_used_at: None,
        }))
    }
    async fn github_member(
        &self,
        _member_id: &str,
    ) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }
    async fn github_session(
        &self,
        _session_hash: &str,
        _now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        Ok(None)
    }
    async fn prover_instance(
        &self,
        _session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError> {
        Ok(Some(ProverInstanceRecord {
            member_id: "m1".into(),
            slot: 1,
            agent_id: "agent-1".into(),
            enabled: true,
            issuer_hash: Some("issuer".into()),
            last_seen_at: Some(100.0),
        }))
    }
}

fn service(issuer_roles: &[&str]) -> AuthService<FakeAuthRepo> {
    AuthService::new(
        FakeAuthRepo {
            issuer_roles: issuer_roles.iter().map(|r| r.to_string()).collect(),
        },
        StaticTokenConfig::default(),
    )
}

#[tokio::test]
async fn verifier_only_dynamic_issuer_cannot_back_prover_instance() {
    let svc = service(&["verifier", "trusted_verifier"]);
    let ctx = svc.instance("sess", 100.0).await.unwrap();
    assert!(
        ctx.is_none(),
        "verifier-only issuer escalated to a prover session"
    );
}

#[tokio::test]
async fn prover_capable_dynamic_issuer_backs_prover_instance() {
    let svc = service(&["member"]);
    let ctx = svc
        .instance("sess", 100.0)
        .await
        .unwrap()
        .expect("prover-capable issuer should resolve");
    assert_eq!(ctx.member_id.as_deref(), Some("m1"));
    assert!(ctx.roles.contains("prover"));
    assert_eq!(ctx.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(ctx.instance_enabled, Some(true));
}
// #1031: a static roster "verifier" carries the same trust as the dynamic
// credential paths (identity() -> draft_verifier, untrusted); trust needs an
// explicit "trusted_verifier" (or admin) role.
#[test]
fn static_verifier_role_matches_dynamic_identity_semantics() {
    let roster = [
        ("k-verifier", vec!["verifier"], false),
        ("k-draft", vec!["draft_verifier"], false),
        ("k-trusted", vec!["trusted_verifier"], true),
        ("k-prover-verifier", vec!["prover", "verifier"], false),
        ("k-admin", vec!["admin"], true),
    ];
    let config = StaticTokenConfig {
        host_token: Some("k-host".into()),
        members: roster
            .iter()
            .map(|(key, roles, _)| {
                (
                    (*key).to_string(),
                    StaticMember {
                        member_id: format!("m-{key}"),
                        roles: roles.iter().map(|r| r.to_string()).collect(),
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    let svc = AuthService::new(
        FakeAuthRepo {
            issuer_roles: vec![],
        },
        config,
    );
    for (key, roles, trusted) in roster {
        let grants: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let ctx = svc
            .static_identity(&digest(key))
            .unwrap()
            .unwrap_or_else(|| panic!("{key} should resolve"));
        let dynamic = identity(Some(format!("m-{key}")), &grants).unwrap();
        assert_eq!(ctx.roles, dynamic.roles, "{key}");
        assert!(!ctx.roles.contains("verifier"), "{key}");
        assert_eq!(ctx.trusted_verifier, trusted, "{key}");
    }
    let host = svc.static_identity(&digest("k-host")).unwrap().unwrap();
    assert!(host.trusted_verifier && host.member_id.is_none());
    assert!(svc.static_identity(&digest("unknown")).unwrap().is_none());
}

#[tokio::test]
async fn web_backed_prover_instance_rejected_when_github_login_disabled() {
    struct WebOnlyRepo;
    #[async_trait]
    impl AuthRepository for WebOnlyRepo {
        async fn member_token(
            &self,
            _token_hash: &str,
            _now: f64,
        ) -> Result<Option<MemberTokenRecord>, DataError> {
            Ok(None)
        }
        async fn github_member(
            &self,
            _member_id: &str,
        ) -> Result<Option<GitHubMemberRecord>, DataError> {
            Ok(None)
        }
        async fn github_session(
            &self,
            _session_hash: &str,
            _now: f64,
        ) -> Result<Option<GitHubSessionRecord>, DataError> {
            Ok(Some(GitHubSessionRecord {
                github_id: 7,
                login: "octo".into(),
                expires_at: 999.0,
                member: Some(GitHubMemberRecord {
                    github_id: 7,
                    login: "octo".into(),
                    member_id: "m1".into(),
                    roles: vec!["prover".into()],
                    joined_at: 1.0,
                }),
            }))
        }
        async fn prover_instance(
            &self,
            _session_hash: &str,
        ) -> Result<Option<ProverInstanceRecord>, DataError> {
            Ok(Some(ProverInstanceRecord {
                member_id: "m1".into(),
                slot: 1,
                agent_id: "agent-1".into(),
                enabled: true,
                issuer_hash: Some("web-hash".into()),
                last_seen_at: Some(100.0),
            }))
        }
    }
    let disabled = AuthService::new(
        WebOnlyRepo,
        StaticTokenConfig {
            github_login: false,
            ..Default::default()
        },
    );
    assert!(disabled.instance("sess", 100.0).await.unwrap().is_none());
    let enabled = AuthService::new(
        WebOnlyRepo,
        StaticTokenConfig {
            github_login: true,
            ..Default::default()
        },
    );
    assert!(enabled.instance("sess", 100.0).await.unwrap().is_some());
}

#[test]
fn verifier_only_credentials_are_forbidden_on_notices_but_allowed_on_site_notices() {
    for roles in [
        vec!["verifier".to_string()],
        vec!["draft_verifier".to_string()],
        vec!["trusted_verifier".to_string()],
    ] {
        let ctx = identity(Some("v1".into()), &roles).unwrap();
        assert!(ctx.verifier_only(), "{roles:?}");
        assert!(
            matches!(
                ctx.authorize(ReadRoute::Notices),
                Err(DomainError::Forbidden(_))
            ),
            "{roles:?} must be forbidden on ReadRoute::Notices"
        );
        assert!(
            ctx.authorize(ReadRoute::SiteNotices).is_ok(),
            "{roles:?} should remain allowed on ReadRoute::SiteNotices"
        );
    }

    for roles in [
        vec!["prover".to_string()],
        vec!["planner".to_string()],
        vec!["admin".to_string()],
        vec!["prover".to_string(), "verifier".to_string()],
    ] {
        let ctx = identity(Some("m1".into()), &roles).unwrap();
        assert!(!ctx.verifier_only(), "{roles:?}");
        assert!(
            ctx.authorize(ReadRoute::Notices).is_ok(),
            "{roles:?} should be allowed on ReadRoute::Notices"
        );
    }

    let anon = AuthContext::default();
    assert!(matches!(
        anon.authorize(ReadRoute::Notices),
        Err(DomainError::Unauthorized(_))
    ));
    assert!(anon.authorize(ReadRoute::SiteNotices).is_ok());
}
