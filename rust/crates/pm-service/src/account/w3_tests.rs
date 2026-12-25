//! Unit tests for `C-005` (`POST /auth/github/account` 401 vs 403) and
//! `C-007` (`POST /api/admin/github` `expected_roles` CAS normalization).

use super::*;
use async_trait::async_trait;
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::{
    AdminMemberTokenRecord, AdminNodeDetail, ContributorCorrection, ContributorCorrectionResult,
    GitHubMemberRecord, GitHubSessionRecord, InsertPatParams, MaintenanceState, MemberPatRecord,
    MemberTokenRecord, PendingDeviceFlowRecord, ProverConfigureCommand, ProverInstanceRecord,
    ProverPulseResult, ProverSnapshotRaw, PublishNoticeDbParams, SiteNoticeRecord,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct StubAccountRepo {
    session: Option<GitHubSessionRecord>,
    last_action: Arc<Mutex<Option<GitHubManagement>>>,
}

#[async_trait]
impl AuthRepository for StubAccountRepo {
    async fn member_token(&self, _: &str, _: f64) -> Result<Option<MemberTokenRecord>, DataError> {
        Ok(None)
    }
    async fn github_member(&self, _: &str) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }
    async fn github_session(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        Ok(self.session.clone())
    }
    async fn prover_instance(&self, _: &str) -> Result<Option<ProverInstanceRecord>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl AccountAdminRepository for StubAccountRepo {
    async fn admin_node(&self, _: &str) -> Result<AdminNodeDetail, DataError> {
        unimplemented!()
    }
    async fn correct_contributor(
        &self,
        _: &str,
        _: &str,
        _: ContributorCorrection,
    ) -> Result<ContributorCorrectionResult, DataError> {
        unimplemented!()
    }
    async fn set_maintenance(&self, _: bool, _: f64) -> Result<MaintenanceState, DataError> {
        unimplemented!()
    }
    async fn prover_snapshot_raw(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        unimplemented!()
    }
    async fn prover_configure(
        &self,
        _: &str,
        _: &ProverConfigureCommand,
        _: &str,
        _: &[String],
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn prover_attach(
        &self,
        _: &str,
        _: &str,
        _: i32,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<String, DataError> {
        unimplemented!()
    }
    async fn prover_session_hash(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        unimplemented!()
    }
    async fn prover_revoke(&self, _: &str, _: &str, _: &str, _: f64) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn prover_pulse(&self, _: &str, _: bool, _: f64) -> Result<ProverPulseResult, DataError> {
        unimplemented!()
    }
    async fn provision_device_member(
        &self,
        _: i64,
        _: &str,
        _: &[String],
        _: bool,
        _: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError> {
        unimplemented!()
    }
    async fn create_device_tokens(
        &self,
        _: i64,
        _: &[String],
        _: &[InsertPatParams],
        _: i64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn create_member_token(
        &self,
        _: &InsertPatParams,
        _: i64,
    ) -> Result<MemberPatRecord, DataError> {
        unimplemented!()
    }
    async fn list_member_tokens_for_member(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Vec<MemberPatRecord>, DataError> {
        unimplemented!()
    }
    async fn revoke_own_member_token(
        &self,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<MemberPatRecord, DataError> {
        unimplemented!()
    }
    async fn list_member_tokens(&self, _: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        unimplemented!()
    }
    async fn revoke_member_token(
        &self,
        _: &str,
        _: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        unimplemented!()
    }
    async fn get_member_token(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        unimplemented!()
    }
    async fn set_member_token_trusted(
        &self,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        unimplemented!()
    }
    async fn manage_github(&self, action: GitHubManagement, _: f64) -> Result<Value, DataError> {
        *self.last_action.lock().unwrap() = Some(action);
        Ok(json!({"members": [], "requests": [], "audit": [], "legacy": [], "deadline": null}))
    }
    async fn github_activity(&self, _: &str, _: f64) -> Result<(Value, Vec<Value>), DataError> {
        Ok((empty_github_work(), vec![]))
    }
    async fn create_github_flow(&self, _: &str, _: &str, _: f64, _: f64) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn consume_github_flow(&self, _: &str, _: f64) -> Result<Option<String>, DataError> {
        unimplemented!()
    }
    async fn create_github_device_flow(
        &self,
        _: &str,
        _: &PendingDeviceFlowRecord,
        _: f64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn take_github_device_flow(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
        unimplemented!()
    }
    async fn restore_github_device_flow(
        &self,
        _: &str,
        _: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn create_github_session(
        &self,
        _: &str,
        _: i64,
        _: &str,
        _: &[String],
        _: bool,
        _: f64,
        _: f64,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn delete_github_session(&self, _: &str) -> Result<bool, DataError> {
        unimplemented!()
    }
    async fn publish_global_notice(
        &self,
        _: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        unimplemented!()
    }
    async fn revoke_global_notice(&self, _: i64, _: &str, _: f64) -> Result<i64, DataError> {
        unimplemented!()
    }
}

#[tokio::test]
async fn account_read_returns_401_for_empty_or_expired_and_403_for_removed_member() {
    let svc_none = GitHubAccountService::new(StubAccountRepo::default());
    assert!(matches!(
        svc_none.account_read("", json!({}), 100.0).await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc_none
            .account_read("pm_web_expired_token", json!({}), 100.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    let svc_removed = GitHubAccountService::new(StubAccountRepo {
        session: Some(GitHubSessionRecord {
            github_id: 47,
            login: "removed-gh".into(),
            expires_at: 9999.0,
            member: Some(GitHubMemberRecord {
                github_id: 47,
                login: "removed-gh".into(),
                member_id: "removed".into(),
                roles: Vec::new(),
                joined_at: 10.0,
            }),
        }),
        ..Default::default()
    });
    assert!(matches!(
        svc_removed
            .account_read("pm_web_valid_but_removed", json!({}), 100.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));
}

#[tokio::test]
async fn manage_github_normalizes_and_validates_expected_roles_cas() {
    let last_action = Arc::new(Mutex::new(None));
    let svc = GitHubAccountService::new(StubAccountRepo {
        session: None,
        last_action: last_action.clone(),
    });

    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 42,
            "roles": ["maintainer"],
            "expected_roles": ["member", "draft_verifier"],
        }),
        100.0,
    )
    .await
    .unwrap();
    match last_action.lock().unwrap().take().unwrap() {
        GitHubManagement::Membership {
            uid,
            roles,
            expected_roles,
        } => {
            assert_eq!(uid, 42);
            assert_eq!(roles, Some(vec!["planner".to_string()]));
            assert_eq!(
                expected_roles,
                Some(vec!["draft_verifier".to_string(), "prover".to_string()])
            );
        }
        GitHubManagement::List | GitHubManagement::Search { .. } => {
            panic!("expected Membership")
        }
    }

    // Empty expected_roles (e.g. re-activating a removed member) is valid.
    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 42,
            "roles": ["member"],
            "expected_roles": [],
        }),
        100.0,
    )
    .await
    .unwrap();
    match last_action.lock().unwrap().take().unwrap() {
        GitHubManagement::Membership { expected_roles, .. } => {
            assert_eq!(expected_roles, Some(Vec::new()));
        }
        GitHubManagement::List | GitHubManagement::Search { .. } => {
            panic!("expected Membership")
        }
    }

    // Invalid expected_roles type or unknown role token -> 400 BadRequest.
    for bad in [
        json!({"action": "remove", "github_id": 42, "expected_roles": "prover"}),
        json!({"action": "remove", "github_id": 42, "expected_roles": ["bogus_role"]}),
    ] {
        assert!(matches!(
            svc.manage_github(bad, 100.0).await,
            Err(DomainError::BadRequest(_))
        ));
    }
}
