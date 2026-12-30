use async_trait::async_trait;
use pm_domain::{
    AdminMemberTokenRecord, CreatePatInput, CreatedPat, DomainError, GitHubAccountRead,
    MaintenanceState, MemberPatRecord, ProverAttachResult, ProverConfigureCommand,
    ProverInstancesSnapshot, ProverPulseResult, PublishNoticeInput, SiteNoticeRecord,
};
use pm_service::auth::AuthContext;
use serde_json::Value;

/// Account, Prover instance, Personal Access Token (`pmt_`), GitHub account, and admin control boundary.
///
/// Implemented in the composition root (`pm-host`) so `pm-router` stays free of `pm-data`/`sqlx`.
#[async_trait]
pub trait AccountControlService: Send + Sync {
    async fn prover_snapshot(
        &self,
        auth: &AuthContext,
        activity: bool,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError>;

    async fn prover_configure(
        &self,
        auth: &AuthContext,
        cmd: ProverConfigureCommand,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError>;

    async fn prover_attach(
        &self,
        auth: &AuthContext,
        issuer_token: &str,
        slot: i32,
        now: f64,
    ) -> Result<ProverAttachResult, DomainError>;

    async fn prover_revoke(
        &self,
        auth: &AuthContext,
        agent_id: &str,
        access_id: &str,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError>;

    async fn prover_pulse(
        &self,
        session_token: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError>;

    async fn list_own_pats(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<MemberPatRecord>, DomainError> {
        Err(account_unwired())
    }

    async fn create_pat(
        &self,
        _auth: &AuthContext,
        _input: CreatePatInput,
        _now: f64,
    ) -> Result<CreatedPat, DomainError> {
        Err(account_unwired())
    }

    async fn revoke_own_pat(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _now: f64,
    ) -> Result<MemberPatRecord, DomainError> {
        Err(account_unwired())
    }

    async fn github_account(
        &self,
        _bearer: &str,
        _body: Value,
        _now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        Err(account_unwired())
    }

    async fn manage_github(
        &self,
        _auth: &AuthContext,
        _body: Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(account_unwired())
    }

    async fn list_member_tokens(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError>;

    async fn revoke_member_token(
        &self,
        auth: &AuthContext,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError>;

    async fn set_member_token_trusted(
        &self,
        auth: &AuthContext,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError>;

    async fn publish_notice(
        &self,
        auth: &AuthContext,
        input: PublishNoticeInput,
        now: f64,
    ) -> Result<SiteNoticeRecord, DomainError>;

    async fn revoke_notice(
        &self,
        auth: &AuthContext,
        notice_id: i64,
        now: f64,
    ) -> Result<i64, DomainError>;

    async fn set_maintenance(
        &self,
        auth: &AuthContext,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DomainError>;

    /// Read-only probe of the emergency `host_maintenance` switch used by the
    /// router gate. Unwired account services have no storage to be in
    /// maintenance, so the default answers `false` (#806).
    async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        Ok(false)
    }

    async fn admin_node(
        &self,
        _auth: &AuthContext,
        _node_id: &str,
    ) -> Result<pm_domain::AdminNodeDetail, DomainError> {
        Err(account_unwired())
    }

    async fn correct_contributor(
        &self,
        _auth: &AuthContext,
        _node_id: &str,
        _input: pm_domain::ContributorCorrection,
    ) -> Result<pm_domain::ContributorCorrectionResult, DomainError> {
        Err(account_unwired())
    }

    /// Aggregated admin console overview for `GET /api/admin/overview` (#1003).
    async fn admin_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        Err(account_unwired())
    }

    /// Reloads only model-tier override rules. This deliberately does not
    /// claim support for general deployment configuration reloads.
    async fn reload_model_tiers(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(account_unwired())
    }

    /// Internal callback invoked by `pm-verifier-server` when a participant
    /// worker fails a negative canary check and must immediately lose
    /// `trusted_verifier` authority in PostgreSQL.
    async fn quarantine_verifier_worker(
        &self,
        _worker_id: &str,
        _member_id: Option<&str>,
        _reason: &str,
        _now: f64,
    ) -> Result<usize, DomainError> {
        Err(account_unwired())
    }
}

/// Fail-closed default used when Phase 4 services are not wired.
pub struct UnwiredAccountControlService;

fn account_unwired() -> DomainError {
    DomainError::ServiceUnavailable("Phase 4 account/admin service is not wired".into())
}

#[async_trait]
impl AccountControlService for UnwiredAccountControlService {
    async fn prover_snapshot(
        &self,
        _auth: &AuthContext,
        _activity: bool,
        _now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        Err(account_unwired())
    }
    async fn prover_configure(
        &self,
        _auth: &AuthContext,
        _cmd: ProverConfigureCommand,
        _now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        Err(account_unwired())
    }
    async fn prover_attach(
        &self,
        _auth: &AuthContext,
        _issuer_token: &str,
        _slot: i32,
        _now: f64,
    ) -> Result<ProverAttachResult, DomainError> {
        Err(account_unwired())
    }
    async fn prover_revoke(
        &self,
        _auth: &AuthContext,
        _agent_id: &str,
        _access_id: &str,
        _now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        Err(account_unwired())
    }
    async fn prover_pulse(
        &self,
        _session_token: &str,
        _disconnect: bool,
        _now: f64,
    ) -> Result<ProverPulseResult, DomainError> {
        Err(account_unwired())
    }
    async fn list_member_tokens(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError> {
        Err(account_unwired())
    }
    async fn revoke_member_token(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        Err(account_unwired())
    }
    async fn set_member_token_trusted(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _trusted: bool,
        _now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        Err(account_unwired())
    }
    async fn publish_notice(
        &self,
        _auth: &AuthContext,
        _input: PublishNoticeInput,
        _now: f64,
    ) -> Result<SiteNoticeRecord, DomainError> {
        Err(account_unwired())
    }
    async fn revoke_notice(
        &self,
        _auth: &AuthContext,
        _notice_id: i64,
        _now: f64,
    ) -> Result<i64, DomainError> {
        Err(account_unwired())
    }
    async fn set_maintenance(
        &self,
        _auth: &AuthContext,
        _enabled: bool,
        _now: f64,
    ) -> Result<MaintenanceState, DomainError> {
        Err(account_unwired())
    }
}
