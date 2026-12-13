//! Session-scoped account mutations and the separate administrator workflow.
use super::{sha256_hex, GitHubDeviceFlowService};
use crate::account::InviteTokenService;
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::{
    validate_member_roles, DomainError, GitHubAccountRead, GitHubManagement, LegacyMembers,
};
use serde_json::Value;

fn account_error(error: DataError) -> DomainError {
    match error {
        DataError::InvalidGitHubSession => DomainError::Forbidden("GitHub session expired".into()),
        DataError::NotFound(msg) if msg != "not found" => DomainError::Forbidden(msg),
        DataError::Conflict(msg) => DomainError::BadRequest(msg),
        other => other.into_domain(),
    }
}

impl<R: AccountAdminRepository + AuthRepository + Clone> GitHubDeviceFlowService<R> {
    pub fn with_account_config(mut self, members: LegacyMembers, stale: f64) -> Self {
        self.members = members;
        self.stale = stale;
        self
    }

    pub async fn account(
        &self,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        let data = body
            .as_object()
            .ok_or_else(|| DomainError::BadRequest("expected JSON object".into()))?;
        if data.is_empty() {
            return self.account_read(bearer, now).await;
        }
        let session = sha256_hex(bearer);
        let row = self
            .repo
            .github_session(&session, now)
            .await
            .map_err(account_error)?
            .ok_or_else(|| DomainError::Forbidden("GitHub session expired".into()))?;
        let invalid = || DomainError::BadRequest("expected named token or invitation".into());
        if let Some(member) = row.member {
            if member.roles.is_empty() {
                return Err(DomainError::Forbidden("team membership was removed".into()));
            }
            if !bearer.starts_with("pm_web_")
                || data.len() != 1
                || !data.contains_key("revoke_device")
            {
                return Err(DomainError::BadRequest(
                    "GitHub account already bound".into(),
                ));
            }
            let id = data["revoke_device"]
                .as_i64()
                .ok_or_else(|| DomainError::BadRequest("invalid device ID".into()))?;
            self.repo
                .revoke_github_device(
                    Some(&session),
                    row.github_id,
                    id,
                    &member.member_id,
                    &member.member_id,
                    now,
                )
                .await
                .map_err(|e| match e {
                    DataError::NotFound(_) => DomainError::NotFound("not found".into()),
                    e => account_error(e),
                })?;
        } else if data.len() == 1 && data.contains_key("token") {
            let token = data["token"]
                .as_str()
                .filter(|s| (1..=4096).contains(&s.chars().count()))
                .ok_or_else(|| DomainError::BadRequest("invalid token".into()))?;
            self.repo
                .request_binding(
                    &session,
                    &sha256_hex(token),
                    &self.secrets.token_hex(16)?,
                    &self.members,
                    now,
                )
                .await
                .map_err(account_error)?;
        } else if data.len() == 3 && data.contains_key("code") {
            let mut body = body;
            if body.get("roles").is_some_and(Value::is_null) {
                // A null selection inherits the invitation's role.
                body["roles"] = serde_json::json!([]);
            } else if body["roles"].as_array().is_some_and(Vec::is_empty) {
                return Err(DomainError::BadRequest(
                    "roles must be a non-empty list of role names".into(),
                ));
            }
            let input: pm_domain::GitHubJoinInput =
                serde_json::from_value(body).map_err(|_| invalid())?;
            if input.code.trim().is_empty() {
                return Err(DomainError::BadRequest(
                    "a non-empty invite code is required".into(),
                ));
            }
            let reserved = self
                .members
                .values()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            InviteTokenService::new(self.repo.clone())
                .join(bearer, input, false, &reserved, now, true)
                .await
                .map_err(|e| match e {
                    DomainError::Conflict(msg) if msg != "member_id is already registered" => {
                        DomainError::BadRequest(msg)
                    }
                    other => other,
                })?;
        } else {
            return Err(invalid());
        }
        self.account_read(bearer, now).await
    }

    pub async fn manage(
        &self,
        actor: &str,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        let data = body
            .as_object()
            .ok_or_else(|| DomainError::BadRequest("expected JSON object".into()))?;
        let action = if data.is_empty() {
            GitHubManagement::List
        } else if data.len() == 1 && body["action"] == "start_migration" {
            if !bearer.starts_with("pm_web_") {
                return Err(DomainError::Forbidden(
                    "sign in with an approved GitHub admin first".into(),
                ));
            }
            GitHubManagement::Start {
                session_hash: sha256_hex(bearer),
            }
        } else {
            let uid = body["github_id"]
                .as_i64()
                .filter(|i| *i > 0)
                .ok_or_else(|| DomainError::BadRequest("invalid GitHub ID".into()))?;
            match body["action"].as_str() {
                Some("approve" | "reject") => GitHubManagement::Review {
                    uid,
                    request_id: body["request_id"].as_str().unwrap_or_default().into(),
                    approve: body["action"] == "approve",
                },
                Some("remove") => GitHubManagement::Membership { uid, roles: None },
                Some("roles") => {
                    let roles: Vec<String> = serde_json::from_value(body["roles"].clone())
                        .map_err(|_| DomainError::BadRequest("invalid member roles".into()))?;
                    GitHubManagement::Membership {
                        uid,
                        roles: Some(validate_member_roles(&roles, None)?.1),
                    }
                }
                _ => return Err(DomainError::BadRequest("unknown migration action".into())),
            }
        };
        self.repo
            .manage_github(actor, action, &self.members, now)
            .await
            .map_err(account_error)
    }
}
