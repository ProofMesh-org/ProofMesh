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
