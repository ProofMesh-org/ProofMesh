//! Device grant for single-process Hosts. GitHub's device code never leaves the Host.
//! The CLI gets a random handle bound to its requested roles, consumed on approval.
use super::*;
use crate::account::{caller_allows_role, PatTokenService, SecretGenerator, SystemSecretGenerator};
use pm_domain::{CreatePatInput, PAT_MAX_ACTIVE_PER_MEMBER};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

pub struct DeviceGrant {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub enum Exchange {
    Pending,
    SlowDown,
    Approved(GitHubProfile),
    Denied,
}

struct Request {
    code: String,
    roles: Vec<String>,
    expires: f64,
    next: f64,
    interval: u64,
}

#[derive(Default)]
pub(super) struct PendingDevices(Mutex<HashMap<String, Request>>);

impl GitHubOAuthClient {
    async fn device_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, GitHubApiError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .form(fields)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        Self::read_json(response).await
    }

    pub(super) async fn request_device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/device/code",
                &[("client_id", &self.client_id)],
            )
            .await?;
        if value["error"] == "device_flow_disabled" {
            return Err(GitHubApiError::DeviceFlowDisabled);
        }
        let code = |key: &str| {
            value[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(GitHubApiError::Unavailable)
        };
        let seconds = |key: &str| {
            value[key]
                .as_u64()
                .filter(|v| (1..=3600).contains(v))
                .ok_or(GitHubApiError::Unavailable)
        };
        Ok(DeviceGrant {
            device_code: code("device_code")?,
            user_code: code("user_code")?,
            expires_in: seconds("expires_in")?,
            interval: seconds("interval")?,
        })
    }

    pub(super) async fn exchange_device_code(
        &self,
        code: &str,
    ) -> Result<Exchange, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/oauth/access_token",
                &[
                    ("client_id", &self.client_id),
                    ("device_code", code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )
            .await?;
        match value["error"].as_str() {
            Some("authorization_pending") => Ok(Exchange::Pending),
            Some("slow_down") => Ok(Exchange::SlowDown),
            Some(_) => Ok(Exchange::Denied),
            None => {
                let token = value["access_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(GitHubApiError::Unavailable)?;
                Ok(Exchange::Approved(self.profile(token).await?))
            }
        }
    }
}

fn unavailable(error: GitHubApiError) -> DomainError {
    DomainError::ServiceUnavailable(error.to_string())
}

impl<R: AccountAdminRepository> GitHubWebService<R> {
    pub(super) async fn begin_device(
        &self,
        roles: Vec<String>,
        now: f64,
    ) -> Result<Value, DomainError> {
        if roles.is_empty()
            || roles.len() > 3
            || roles.iter().collect::<BTreeSet<_>>().len() != roles.len()
            || roles.iter().any(|r| {
                !matches!(
                    r.as_str(),
                    "prover" | "planner" | "draft_verifier" | "trusted_verifier"
                )
            })
            || roles.iter().filter(|r| r.ends_with("_verifier")).count() > 1
        {
            return Err(DomainError::BadRequest(
                "invalid device roles; update the installer from /join".into(),
            ));
        }
        let handle = SystemSecretGenerator.token_urlsafe(32)?;
        let grant = self.api.device_code().await.map_err(unavailable)?;
        let mut entries = self.devices.0.lock().unwrap();
        entries.retain(|_, request| request.expires > now);
        if entries.len() >= 1024 {
            return Err(DomainError::ServiceUnavailable(
                "too many pending devices".into(),
            ));
        }
        entries.insert(
            handle.clone(),
            Request {
                code: grant.device_code,
                roles,
                expires: now + grant.expires_in as f64,
                next: now + grant.interval as f64,
                interval: grant.interval,
            },
        );
        Ok(
            json!({"device_code":handle,"user_code":grant.user_code,"interval":grant.interval,"expires_in":grant.expires_in}),
        )
    }

    pub(super) async fn poll_device(&self, key: String, now: f64) -> Result<Value, DomainError> {
        // Remove before awaiting GitHub so concurrent or replayed polls cannot mint twice.
        let mut entry = self
            .devices
            .0
            .lock()
            .unwrap()
            .remove(&key)
            .filter(|entry| entry.expires > now)
            .ok_or_else(|| DomainError::BadRequest("expired or unknown device code".into()))?;
        let exchange = if entry.next > now {
            Exchange::SlowDown
        } else {
            self.api
                .exchange_device(&entry.code)
                .await
                .map_err(unavailable)?
        };
        match exchange {
            Exchange::Pending | Exchange::SlowDown => {
                let status = if matches!(exchange, Exchange::SlowDown) {
                    entry.interval += 5;
                    "slow_down"
                } else {
                    "authorization_pending"
                };
                entry.next = now + entry.interval as f64;
                self.devices.0.lock().unwrap().insert(key, entry);
                Ok(json!({"status":status}))
            }
            Exchange::Denied => Err(DomainError::Forbidden(
                "GitHub authorization denied or expired".into(),
            )),
            Exchange::Approved(profile) => self.issue_device_pats(profile, entry.roles, now).await,
        }
    }

    async fn issue_device_pats(
        &self,
        profile: GitHubProfile,
        roles: Vec<String>,
        now: f64,
    ) -> Result<Value, DomainError> {
        let repo = &self.account.repo;
        let Some((member, grants)) = repo
            .provision_device_member(
                profile.id,
                &profile.login,
                &self.reserved_members,
                self.open_registration,
                now,
            )
            .await
            .map_err(DataError::into_domain)?
        else {
            return Err(DomainError::Forbidden(
                if self.open_registration {
                    "GitHub account is not bound"
                } else {
                    "open registration is disabled"
                }
                .into(),
            ));
        };
        let allowed = grants.iter().cloned().collect();
        let mut issued = serde_json::Map::new();
        let mut batch = Vec::new();
        for role in roles {
            if !caller_allows_role(&allowed, &role) {
                continue;
            }
            let input = CreatePatInput {
                label: format!("ProofMesh CLI · {role}"),
                roles: Some(vec![role.clone()]),
                expires_hours: None,
            };
            let (params, token) = PatTokenService::<R>::prepare_pat(
                &*self.account.secrets,
                &member,
                &allowed,
                input,
                now,
            )?;
            issued.insert(
                role.clone(),
                json!({"role":role,"member_id":member,"token_id":params.token_id,"token":token}),
            );
            batch.push(params);
        }
        if batch.is_empty() {
            return Err(DomainError::Forbidden("no requested role granted".into()));
        }
        repo.create_device_tokens(profile.id, &grants, &batch, PAT_MAX_ACTIVE_PER_MEMBER)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"status":"approved","member_id":member,"issued":issued}))
    }
}
