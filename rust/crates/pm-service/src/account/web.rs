//! Browser GitHub OAuth. Only the short-lived exchange needs GitHub credentials.
use super::{
    device::{GitHubApiError, GitHubDeviceApi, GitHubDeviceHttpClient, GitHubProfile},
    sha256_hex, GitHubAccountService,
};
use async_trait::async_trait;
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::DomainError;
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
        })
    }
    fn callback(&self) -> String {
        format!("{}/auth/github/callback", self.origin)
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
}
