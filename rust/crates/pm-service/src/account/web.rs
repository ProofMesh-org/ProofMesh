//! Browser GitHub OAuth. Only the short-lived exchange needs GitHub credentials.
use super::{
    device::{GitHubApiError, GitHubDeviceApi, GitHubDeviceHttpClient, GitHubProfile},
    sha256_hex, GitHubAccountService,
};
use async_trait::async_trait;
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::{contains_proofmesh_secret, validate_member_id, DomainError, GitHubJoinParams};
use reqwest::Url;
use std::sync::Arc;

pub(super) fn validate_next(next: &str) -> Result<(), DomainError> {
    let path = next.split(['?', '#']).next().unwrap_or_default();
    // Keep nested OAuth query escapes intact. Disallow encoded separators,
    // dot segments and ambiguous authorities in the path itself.
    if next.len() > 8192
        || !next.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('%')
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(DomainError::BadRequest("invalid next".into()));
    }
    Ok(())
}

#[async_trait]
pub trait GitHubWebApi: Send + Sync {
    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError>;
}

#[async_trait]
impl GitHubWebApi for GitHubDeviceHttpClient {
    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        let value = self
            .post_form(
                "https://github.com/login/oauth/access_token",
                &[
                    ("client_id", &self.client_id),
                    ("client_secret", secret),
                    ("redirect_uri", callback),
                    ("code", code),
                    ("code_verifier", verifier),
                ],
            )
            .await?;
        let token = value["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(GitHubApiError::Unavailable)?;
        self.profile(token).await
    }
}

#[async_trait]
pub trait WebFlow: Send + Sync {
    fn origin(&self) -> &str;
    async fn start(&self, next: &str, now: f64) -> Result<(String, String), DomainError>;
    async fn finish(
        &self,
        state: &str,
        cookie: &str,
        code: &str,
        now: f64,
    ) -> Result<(String, String), DomainError>;
    async fn session(&self, bearer: &str, now: f64) -> Result<Option<(String, bool)>, DomainError>;
    async fn logout(&self, bearer: &str) -> Result<(), DomainError>;
}

pub struct GitHubWebService<R> {
    account: GitHubAccountService<R>,
    api: Arc<dyn GitHubWebApi>,
    id: String,
    secret: String,
    origin: String,
    open_registration: bool,
    reserved_members: Vec<String>,
}

impl<R: AccountAdminRepository> GitHubWebService<R> {
    pub fn new(
        repo: R,
        api: Arc<dyn GitHubWebApi>,
        id: &str,
        secret: &str,
        origin: &str,
    ) -> Result<Self, String> {
        let invalid = "configure GitHub credentials and canonical HTTPS PROOFMESH_ORIGIN";
        let url = Url::parse(origin).map_err(|_| invalid)?;
        let canonical = url.origin().ascii_serialization();
        if id.trim().is_empty()
            || secret.trim().is_empty()
            || origin.trim_end_matches('/') != canonical
            || !(url.scheme() == "https"
                || url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        {
            return Err(invalid.into());
        }
        Ok(Self {
            account: GitHubAccountService::new(repo),
            api,
            id: id.into(),
            secret: secret.into(),
            origin: canonical,
            open_registration: false,
            reserved_members: Vec::new(),
        })
    }

    pub fn with_open_registration(
        mut self,
        open_registration: bool,
        reserved_members: Vec<String>,
    ) -> Self {
        self.open_registration = open_registration;
        self.reserved_members = reserved_members;
        self
    }

    fn callback(&self) -> String {
        format!("{}/auth/github/callback", self.origin)
    }
}

impl<R: AccountAdminRepository + AuthRepository> GitHubWebService<R> {
    async fn try_auto_bind(&self, bearer: &str, profile: &GitHubProfile, now: f64) {
        if !self.open_registration {
            return;
        }
        let session_hash = sha256_hex(bearer);
        let session = match self.account.repo.github_session(&session_hash, now).await {
            Ok(Some(session)) => session,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(
                    github_id = profile.id,
                    %error,
                    "skipping GitHub web auto-bind: session lookup failed"
                );
                return;
            }
        };
        // Skip already-bound accounts (including previously removed rows with roles = [])
        // so browser login never overwrites custom roles or re-enables removed members.
        if session.member.is_some() {
            return;
        }
        let Ok(member_id) = validate_member_id(&profile.login) else {
            tracing::debug!(
                github_id = profile.id,
                "skipping GitHub web auto-bind: login is not a valid member_id"
            );
            return;
        };
        if contains_proofmesh_secret(&member_id) {
            tracing::debug!(
                github_id = profile.id,
                "skipping GitHub web auto-bind: login matches credential pattern"
            );
            return;
        }
        // Pass empty requested roles so first-time rows receive DEFAULT_NEW_MEMBER_GRANTS
        // under lock while any concurrently created/demoted existing row is a strict no-op.
        let params = GitHubJoinParams {
            bind_only: false,
            session_hash,
            code_hash: None,
            open_registration: self.open_registration,
            member_id,
            roles: Vec::new(),
            now,
        };
        if let Err(error) = self
            .account
            .repo
            .join_github(&params, &self.reserved_members)
            .await
        {
            if matches!(error, DataError::Conflict(_) | DataError::NotFound(_)) {
                tracing::debug!(
                    github_id = profile.id,
                    %error,
                    "GitHub web auto-bind skipped (fail-soft)"
                );
            } else {
                tracing::warn!(
                    github_id = profile.id,
                    %error,
                    "GitHub web auto-bind failed (fail-soft)"
                );
            }
        }
    }
}

#[async_trait]
impl<R: AccountAdminRepository + AuthRepository> WebFlow for GitHubWebService<R> {
    fn origin(&self) -> &str {
        &self.origin
    }
    async fn start(&self, next: &str, now: f64) -> Result<(String, String), DomainError> {
        let flow = self.account.begin_oauth_flow(next, now).await?;
        let mut url = Url::parse("https://github.com/login/oauth/authorize").unwrap();
        url.query_pairs_mut()
            .append_pair("client_id", &self.id)
            .append_pair("redirect_uri", &self.callback())
            .append_pair("state", &flow.state)
            .append_pair("code_challenge", &flow.code_challenge)
            .append_pair("code_challenge_method", "S256");
        Ok((flow.state, url.into()))
    }
    async fn finish(
        &self,
        state: &str,
        cookie: &str,
        code: &str,
        now: f64,
    ) -> Result<(String, String), DomainError> {
        let (verifier, next) = self
            .account
            .consume_oauth_flow(state, cookie, code, now)
            .await?;
        let profile = self
            .api
            .identify(&self.secret, &self.callback(), code, &verifier)
            .await
            .ok()
            .filter(|p| p.id > 0 && !p.login.is_empty())
            .ok_or_else(|| DomainError::ServiceUnavailable("GitHub login unavailable".into()))?;
        let token = self
            .account
            .create_web_session(profile.id, &profile.login, now)
            .await?;
        self.try_auto_bind(&token, &profile, now).await;
        Ok((token, next))
    }
    async fn session(&self, bearer: &str, now: f64) -> Result<Option<(String, bool)>, DomainError> {
        let row = self
            .account
            .repo
            .github_session(&sha256_hex(bearer), now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(row
            .filter(|s| !s.member.as_ref().is_some_and(|m| m.roles.is_empty()))
            .map(|s| (s.login, s.member.is_some())))
    }
    async fn logout(&self, bearer: &str) -> Result<(), DomainError> {
        self.account.logout(bearer).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::mock::MockAccountRepo;
    use sha2::{Digest, Sha256};
    struct Mock;
    #[async_trait]
    impl GitHubWebApi for Mock {
        async fn identify(
            &self,
            _: &str,
            _: &str,
            code: &str,
            verifier: &str,
        ) -> Result<GitHubProfile, GitHubApiError> {
            if code == "fail" {
                return Err(GitHubApiError::Unavailable);
            }
            assert_eq!(
                code,
                crate::account::base64url_no_pad(&Sha256::digest(verifier.as_bytes()))
            );
            Ok(GitHubProfile {
                id: 42,
                login: "octo".into(),
            })
        }
    }

    #[test]
    fn canonical_origins() {
        let valid = |origin: &str| {
            GitHubWebService::new(
                MockAccountRepo::new(),
                Arc::new(Mock),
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
    }

    #[tokio::test]
    async fn pkce_expiry_and_current_membership() {
        let repo = MockAccountRepo::new();
        let flow = GitHubWebService::new(
            repo.clone(),
            Arc::new(Mock),
            "app",
            "fixture",
            "https://host.test",
        )
        .unwrap();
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
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(params["state"], nonce);
        assert!(!params.contains_key("next") && !params.contains_key("client_secret"));
        let (token, path) = flow
            .finish(&nonce, &nonce, &params["code_challenge"], 701.)
            .await
            .unwrap();
        assert_eq!(path, next);
        assert_eq!(
            flow.session(&token, 702.).await.unwrap(),
            Some(("octo".into(), false))
        );
        assert_eq!(flow.session(&token, 701. + 28800.).await.unwrap(), None);
        repo.seed(|s| {
            s.github_members
                .insert(42, pm_domain::GitHubMemberRecord::default());
        });
        assert_eq!(flow.session(&token, 703.).await.unwrap(), None);
    }

    struct FixedProfile {
        id: i64,
        login: String,
    }
    #[async_trait]
    impl GitHubWebApi for FixedProfile {
        async fn identify(
            &self,
            _: &str,
            _: &str,
            code: &str,
            verifier: &str,
        ) -> Result<GitHubProfile, GitHubApiError> {
            assert_eq!(
                code,
                crate::account::base64url_no_pad(&Sha256::digest(verifier.as_bytes()))
            );
            Ok(GitHubProfile {
                id: self.id,
                login: self.login.clone(),
            })
        }
    }

    fn flow_for(
        repo: MockAccountRepo,
        id: i64,
        login: &str,
        open: bool,
        reserved: Vec<String>,
    ) -> GitHubWebService<MockAccountRepo> {
        GitHubWebService::new(
            repo,
            Arc::new(FixedProfile {
                id,
                login: login.into(),
            }),
            "app",
            "fixture",
            "https://host.test",
        )
        .unwrap()
        .with_open_registration(open, reserved)
    }

    async fn complete_login(flow: &GitHubWebService<MockAccountRepo>, now: f64) -> String {
        let (nonce, url) = flow.start("/", now).await.unwrap();
        let challenge = Url::parse(&url)
            .unwrap()
            .query_pairs()
            .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
            .unwrap();
        let (token, path) = flow
            .finish(&nonce, &nonce, &challenge, now + 1.)
            .await
            .unwrap();
        assert_eq!(path, "/");
        token
    }

    fn web_auth(repo: MockAccountRepo) -> crate::auth::AuthService<MockAccountRepo> {
        crate::auth::AuthService::new(
            repo,
            crate::auth::StaticTokenConfig {
                github_login: true,
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn open_registration_auto_binds_new_user_and_authenticates() {
        let repo = MockAccountRepo::new();
        let flow = flow_for(repo.clone(), 101, "new-user", true, vec![]);
        let token = complete_login(&flow, 1000.).await;

        assert_eq!(
            flow.session(&token, 1002.).await.unwrap(),
            Some(("new-user".into(), true))
        );
        repo.inspect(|s| {
            let member = &s.github_members[&101];
            assert_eq!(member.member_id, "new-user");
            assert_eq!(
                member.roles,
                vec!["draft_verifier".to_string(), "prover".to_string()]
            );
            assert_eq!(s.github_audit.len(), 1);
            assert_eq!(s.github_audit[0].action, "bind");
        });

        let ctx = web_auth(repo)
            .resolve_identity(crate::auth::Credentials::Bearer(&token), 1002.)
            .await
            .unwrap();
        assert_eq!(ctx.member_id.as_deref(), Some("new-user"));
        assert_eq!(ctx.primary_role.as_deref(), Some("prover"));
        assert!(!ctx.trusted_verifier);
        assert_eq!(
            ctx.roles,
            std::collections::BTreeSet::from(["draft_verifier".to_string(), "prover".to_string()])
        );
    }

    #[tokio::test]
    async fn closed_registration_keeps_new_user_unbound() {
        let repo = MockAccountRepo::new();
        let flow = flow_for(repo.clone(), 102, "closed-user", false, vec![]);
        let token = complete_login(&flow, 1000.).await;

        assert_eq!(
            flow.session(&token, 1002.).await.unwrap(),
            Some(("closed-user".into(), false))
        );
        repo.inspect(|s| assert!(!s.github_members.contains_key(&102)));
        assert!(matches!(
            web_auth(repo)
                .resolve_identity(crate::auth::Credentials::Bearer(&token), 1002.)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn open_registration_fail_soft_on_invalid_or_overlong_login() {
        let overlong = "a".repeat(33);
        let cred_like = "pmi_0123456789abcdefghijklmnop";
        for (idx, login) in [overlong.as_str(), "-bad-start", cred_like]
            .into_iter()
            .enumerate()
        {
            let repo = MockAccountRepo::new();
            let flow = flow_for(repo.clone(), 200 + idx as i64, login, true, vec![]);
            let token = complete_login(&flow, 1000.).await;
            assert_eq!(
                flow.session(&token, 1002.).await.unwrap(),
                Some((login.into(), false))
            );
            repo.inspect(|s| assert!(s.github_members.is_empty()));
        }
    }

    #[tokio::test]
    async fn open_registration_fail_soft_on_reserved_and_colliding_member_id() {
        let repo = MockAccountRepo::new();
        repo.seed(|s| {
            s.github_members.insert(
                10,
                pm_domain::GitHubMemberRecord {
                    github_id: 10,
                    login: "octo-orig".into(),
                    member_id: "Octo".into(),
                    roles: vec!["planner".into()],
                    joined_at: 100.,
                    legacy_blocked: false,
                },
            );
        });

        let reserved_flow = flow_for(repo.clone(), 20, "alice", true, vec!["Alice".into()]);
        let reserved_token = complete_login(&reserved_flow, 1000.).await;
        assert_eq!(
            reserved_flow.session(&reserved_token, 1002.).await.unwrap(),
            Some(("alice".into(), false))
        );

        let collide_flow = flow_for(repo.clone(), 21, "octo", true, vec![]);
        let collide_token = complete_login(&collide_flow, 1010.).await;
        assert_eq!(
            collide_flow.session(&collide_token, 1012.).await.unwrap(),
            Some(("octo".into(), false))
        );

        repo.inspect(|s| {
            assert_eq!(s.github_members.len(), 1);
            assert_eq!(s.github_members[&10].member_id, "Octo");
            assert_eq!(s.github_members[&10].roles, vec!["planner".to_string()]);
            assert!(s.github_audit.is_empty());
        });
    }

    #[tokio::test]
    async fn open_registration_never_reenables_removed_member() {
        let repo = MockAccountRepo::new();
        repo.seed(|s| {
            s.github_members.insert(
                30,
                pm_domain::GitHubMemberRecord {
                    github_id: 30,
                    login: "ex-member".into(),
                    member_id: "ex-member".into(),
                    roles: vec![],
                    joined_at: 100.,
                    legacy_blocked: true,
                },
            );
        });

        let flow = flow_for(repo.clone(), 30, "ex-member", true, vec![]);
        let token = complete_login(&flow, 1000.).await;
        assert_eq!(flow.session(&token, 1002.).await.unwrap(), None);
        repo.inspect(|s| {
            assert!(s.github_members[&30].roles.is_empty());
            assert!(s.github_audit.is_empty());
        });
        assert!(matches!(
            web_auth(repo)
                .resolve_identity(crate::auth::Credentials::Bearer(&token), 1002.)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn open_registration_fail_soft_on_pending_legacy_request() {
        let repo = MockAccountRepo::new();
        repo.seed(|s| {
            s.github_requests.insert(40, "LegacyMember".into());
        });

        let flow = flow_for(repo.clone(), 40, "legacy-user", true, vec![]);
        let token = complete_login(&flow, 1000.).await;
        assert_eq!(
            flow.session(&token, 1002.).await.unwrap(),
            Some(("legacy-user".into(), false))
        );
        repo.inspect(|s| {
            assert!(!s.github_members.contains_key(&40));
            assert_eq!(
                s.github_requests.get(&40).map(String::as_str),
                Some("LegacyMember")
            );
        });
    }

    #[tokio::test]
    async fn open_registration_preserves_already_bound_and_demoted_members() {
        let repo = MockAccountRepo::new();
        repo.seed(|s| {
            s.github_members.insert(
                50,
                pm_domain::GitHubMemberRecord {
                    github_id: 50,
                    login: "ada".into(),
                    member_id: "Ada".into(),
                    roles: vec!["prover".into(), "trusted_verifier".into()],
                    joined_at: 100.,
                    legacy_blocked: false,
                },
            );
            s.github_members.insert(
                51,
                pm_domain::GitHubMemberRecord {
                    github_id: 51,
                    login: "demoted".into(),
                    member_id: "demoted".into(),
                    roles: vec!["prover".into()],
                    joined_at: 100.,
                    legacy_blocked: false,
                },
            );
        });

        let ada_flow = flow_for(repo.clone(), 50, "ada", true, vec![]);
        let ada_token = complete_login(&ada_flow, 1000.).await;
        assert_eq!(
            ada_flow.session(&ada_token, 1002.).await.unwrap(),
            Some(("ada".into(), true))
        );

        let demoted_flow = flow_for(repo.clone(), 51, "demoted", true, vec![]);
        let demoted_token = complete_login(&demoted_flow, 1010.).await;
        assert_eq!(
            demoted_flow.session(&demoted_token, 1012.).await.unwrap(),
            Some(("demoted".into(), true))
        );

        repo.inspect(|s| {
            assert_eq!(s.github_members[&50].member_id, "Ada");
            assert_eq!(
                s.github_members[&50].roles,
                vec!["prover".to_string(), "trusted_verifier".to_string()]
            );
            assert_eq!(s.github_members[&51].roles, vec!["prover".to_string()]);
            assert!(s.github_audit.is_empty());
        });
    }
}
