use super::Exchange;
use crate::account::web::{GitHubApiError, GitHubProfile, GitHubWebService};
use crate::account::{
    caller_allows_role, sha256_hex, PatTokenService, SecretGenerator, SystemSecretGenerator,
};
use pm_data::{AccountAdminRepository, DataError};
use pm_domain::{CreatePatInput, DomainError, PendingDeviceFlowRecord, PAT_MAX_ACTIVE_PER_MEMBER};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn unavailable(error: GitHubApiError) -> DomainError {
    DomainError::ServiceUnavailable(error.to_string())
}

impl<R: AccountAdminRepository> GitHubWebService<R> {
    pub(in crate::account::web) async fn begin_device(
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
        let handle_hash = sha256_hex(&handle);
        let record = PendingDeviceFlowRecord {
            device_code: grant.device_code,
            roles,
            expires_at: now + grant.expires_in as f64,
            next_poll_at: now + grant.interval as f64,
            poll_interval: grant.interval,
        };
        self.account
            .repo
            .create_github_device_flow(&handle_hash, &record, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(
            json!({"device_code":handle,"user_code":grant.user_code,"interval":grant.interval,"expires_in":grant.expires_in}),
        )
    }

    pub(in crate::account::web) async fn poll_device(
        &self,
        key: String,
        now: f64,
    ) -> Result<Value, DomainError> {
        // Atomically consume before awaiting GitHub so concurrent or replayed
        // polls across replicas cannot mint PATs twice.
        let handle_hash = sha256_hex(&key);
        let mut entry = self
            .account
            .repo
            .take_github_device_flow(&handle_hash, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::BadRequest("expired or unknown device code".into()))?;
        let exchange = if entry.next_poll_at > now {
            Exchange::SlowDown
        } else {
            match self.api.exchange_device(&entry.device_code).await {
                Ok(exchange) => exchange,
                Err(err) => {
                    // Restore on transient GitHub API blips so a network error
                    // never destroys an in-flight device login.
                    let _ = self
                        .account
                        .repo
                        .restore_github_device_flow(&handle_hash, &entry)
                        .await;
                    return Err(unavailable(err));
                }
            }
        };
        match exchange {
            Exchange::Pending | Exchange::SlowDown => {
                let status = if matches!(exchange, Exchange::SlowDown) {
                    entry.poll_interval += 5;
                    "slow_down"
                } else {
                    "authorization_pending"
                };
                entry.next_poll_at = now + entry.poll_interval as f64;
                self.account
                    .repo
                    .restore_github_device_flow(&handle_hash, &entry)
                    .await
                    .map_err(DataError::into_domain)?;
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
