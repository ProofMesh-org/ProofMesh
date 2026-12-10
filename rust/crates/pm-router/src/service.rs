//! Service boundary consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route is expressed here as an object-safe trait implemented in
//! the composition root (`pm-host`).

use async_trait::async_trait;
use pm_domain::{
    AdminMemberTokenRecord, CreateInviteInput, CreatedInvite, DomainError, InviteRecord,
    MaintenanceState, ProverAttachResult, ProverConfigureCommand, ProverInstancesSnapshot,
    ProverPulseResult, PublishNoticeInput, RedeemInviteInput, RedeemedToken, RuntimeInfo,
    SiteNoticeRecord, TaskQuery,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use serde_json::Value;

/// Read-only service surface behind the Phase 1 routes.
#[async_trait]
pub trait ReadService: Send + Sync {
    /// Runtime metadata, used by `GET /api/runtime`.
    fn runtime(&self) -> Result<RuntimeInfo, DomainError>;

    /// Resolves credentials and enforces the route's access policy.
    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    /// Authenticated health payload for `GET /api/health`.
    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError>;

    /// Model tier catalogue for `GET /api/models/tiers`.
    fn model_tiers(&self, auth: &AuthContext, model_id: Option<&str>)
        -> Result<Value, DomainError>;

    /// Dashboard snapshot for `GET /api/cluster/live`.
    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError>;

    /// Broadcast feed for `GET /api/site-notices`.
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;
}

/// Phase 4 account, Prover instance, invite/token, and admin control service boundary.
///
/// Implemented in the composition root (`pm-host`) so `pm-router` stays free of `pm-data`/`sqlx`.
#[async_trait]
pub trait AccountControlService: Send + Sync {
    async fn redeem_invite(
        &self,
        input: RedeemInviteInput,
        now: f64,
    ) -> Result<RedeemedToken, DomainError>;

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
    ) -> Result<(), DomainError>;

    async fn prover_pulse(
        &self,
        session_token: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError>;

    async fn list_invites(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<Vec<InviteRecord>, DomainError>;

    async fn create_invite(
        &self,
        auth: &AuthContext,
        input: CreateInviteInput,
        now: f64,
    ) -> Result<CreatedInvite, DomainError>;

    async fn revoke_invite(
        &self,
        auth: &AuthContext,
        invite_id: &str,
        now: f64,
    ) -> Result<InviteRecord, DomainError>;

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
}

/// Fail-closed default used when Phase 4 services are not wired.
pub struct UnwiredAccountControlService;

fn account_unwired() -> DomainError {
    DomainError::ServiceUnavailable("Phase 4 account/admin service is not wired".into())
}

#[async_trait]
impl AccountControlService for UnwiredAccountControlService {
    async fn redeem_invite(
        &self,
        _input: RedeemInviteInput,
        _now: f64,
    ) -> Result<RedeemedToken, DomainError> {
        Err(account_unwired())
    }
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
    ) -> Result<(), DomainError> {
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
    async fn list_invites(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<InviteRecord>, DomainError> {
        Err(account_unwired())
    }
    async fn create_invite(
        &self,
        _auth: &AuthContext,
        _input: CreateInviteInput,
        _now: f64,
    ) -> Result<CreatedInvite, DomainError> {
        Err(account_unwired())
    }
    async fn revoke_invite(
        &self,
        _auth: &AuthContext,
        _invite_id: &str,
        _now: f64,
    ) -> Result<InviteRecord, DomainError> {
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
