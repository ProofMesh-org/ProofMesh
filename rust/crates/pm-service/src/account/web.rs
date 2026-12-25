//! Browser GitHub OAuth. Only the short-lived code exchange needs GitHub credentials.
pub mod device;
use super::{sha256_hex, GitHubAccountService};
use async_trait::async_trait;
use device::{DeviceGrant, Exchange, PendingDevices};
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::DomainError;
use reqwest::Url;
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// A validated `api.github.com/user` profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubProfile {
    pub id: i64,
    pub login: String,
}

/// Outbound failure taxonomy for GitHub Web OAuth exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubApiError {
    Unavailable,
    InvalidProfile,
    DeviceFlowDisabled,
}

impl fmt::Display for GitHubApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unavailable => "GitHub login unavailable",
            Self::DeviceFlowDisabled => "Enable Device Flow in the GitHub App",
            Self::InvalidProfile => "invalid GitHub profile",
        };
        f.write_str(message)
    }
}

impl std::error::Error for GitHubApiError {}

pub(super) fn validate_next(next: &str) -> Result<(), DomainError> {
    let path = next.split(['?', '#']).next().unwrap_or_default();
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
    async fn device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        Err(GitHubApiError::DeviceFlowDisabled)
    }
    async fn exchange_device(&self, _code: &str) -> Result<Exchange, GitHubApiError> {
        Err(GitHubApiError::DeviceFlowDisabled)
    }

    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError>;
}

/// Minimal production GitHub Web OAuth client (code exchange + `/user` profile).
pub struct GitHubOAuthClient {
    http: reqwest::Client,
    client_id: String,
}

impl GitHubOAuthClient {
    pub fn new(client_id: impl Into<String>) -> Result<Self, GitHubApiError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| GitHubApiError::Unavailable)?;
        Ok(Self {
            http,
            client_id: client_id.into(),
        })
    }

    async fn read_json(mut response: reqwest::Response) -> Result<Value, GitHubApiError> {
        const LIMIT: usize = 64 * 1024;
        if !response.status().is_success()
            || response.content_length().is_some_and(|n| n > LIMIT as u64)
        {
            return Err(GitHubApiError::Unavailable);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?
        {
            if chunk.len() > LIMIT - bytes.len() {
                return Err(GitHubApiError::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| GitHubApiError::Unavailable)
    }

    async fn profile(&self, access_token: &str) -> Result<GitHubProfile, GitHubApiError> {
        let response = self
            .http
            .get("https://api.github.com/user")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        let value = Self::read_json(response).await?;
        let id = value.get("id").and_then(Value::as_i64).filter(|id| *id > 0);
        let login = value
            .get("login")
            .and_then(Value::as_str)
            .filter(|login| !login.is_empty());
        match (id, login) {
            (Some(id), Some(login)) => Ok(GitHubProfile {
                id,
                login: login.to_string(),
            }),
            _ => Err(GitHubApiError::InvalidProfile),
        }
    }
}

#[async_trait]
impl GitHubWebApi for GitHubOAuthClient {
    async fn device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        self.request_device_code().await
    }
    async fn exchange_device(&self, code: &str) -> Result<Exchange, GitHubApiError> {
        self.exchange_device_code(code).await
    }

    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        let response = self
            .http
            .post("https://github.com/login/oauth/access_token")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", secret),
                ("redirect_uri", callback),
                ("code", code),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        let value = Self::read_json(response).await?;
        let token = value["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(GitHubApiError::Unavailable)?;
        self.profile(token).await
    }
}

#[async_trait]
pub trait WebFlow: Send + Sync {
    async fn device_start(&self, _roles: Vec<String>, _now: f64) -> Result<Value, DomainError> {
        Err(DomainError::NotFound("device flow disabled".into()))
    }
    async fn device_poll(&self, _key: String, _now: f64) -> Result<Value, DomainError> {
        Err(DomainError::NotFound("device flow disabled".into()))
    }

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
    devices: PendingDevices,
    account: GitHubAccountService<R>,
    api: Arc<dyn GitHubWebApi>,
    id: String,
    secret: String,
    origin: String,
    reserved_members: Vec<String>,
    open_registration: bool,
}

impl<R> GitHubWebService<R> {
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
            devices: PendingDevices::default(),
            account: GitHubAccountService::new(repo),
            api,
            id: id.into(),
            secret: secret.into(),
            origin: canonical,
            reserved_members: Vec::new(),
            open_registration: false,
        })
    }

    pub fn with_reserved_members(mut self, reserved_members: Vec<String>) -> Self {
        self.reserved_members = reserved_members;
        self
    }

    pub fn with_open_registration(mut self, open_registration: bool) -> Self {
        self.open_registration = open_registration;
        self
    }

    fn callback(&self) -> String {
        format!("{}/auth/github/callback", self.origin)
    }
}

#[async_trait]
impl<R: AccountAdminRepository + AuthRepository> WebFlow for GitHubWebService<R> {
    async fn device_start(&self, roles: Vec<String>, now: f64) -> Result<Value, DomainError> {
        self.begin_device(roles, now).await
    }
    async fn device_poll(&self, key: String, now: f64) -> Result<Value, DomainError> {
        self.poll_device(key, now).await
    }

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
            .create_web_session_with_registration(
                profile.id,
                &profile.login,
                &self.reserved_members,
                self.open_registration,
                now,
            )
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
    use pm_data::UnwiredRepository;

    struct DummyGitHubApi;

    #[async_trait]
    impl GitHubWebApi for DummyGitHubApi {
        async fn identify(
            &self,
            _secret: &str,
            _callback: &str,
            _code: &str,
            _verifier: &str,
        ) -> Result<GitHubProfile, GitHubApiError> {
            Err(GitHubApiError::Unavailable)
        }
    }

    #[test]
    fn github_web_service_defaults_open_registration_fail_closed() {
        let svc = GitHubWebService::new(
            UnwiredRepository,
            Arc::new(DummyGitHubApi),
            "client-id",
            "client-secret",
            "https://proofmesh.goldbach.tech",
        )
        .expect("service constructs");
        assert!(
            !svc.open_registration,
            "GitHubWebService::new must default open_registration to false (C-067)"
        );
        let opted_in = svc.with_open_registration(true);
        assert!(opted_in.open_registration);
    }
}
