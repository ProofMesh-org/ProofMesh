//! Service boundaries consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route, Phase 2 verifier/metrics route, Phase 3 MCP route, and
//! Phase 4 Planner control-plane route is expressed here as an object-safe
//! trait implemented in the composition root (`pm-host`).

use async_trait::async_trait;
use pm_domain::{
    AdminMemberTokenRecord, AdminSetting, ClaimBuildInput, ClaimCertificateInput, ClaimJobInput,
    ClaimedCertificateJob, ClaimedModuleBuildJob, ClaimedVerificationJob, ClassifiedOutcome,
    CompleteCertificateJobRequest, CompleteJobInput, CompleteModuleBuildJobRequest,
    CreateInviteInput, CreateTaskInput, CreatedInvite, DeviceActivateSpec, DevicePollOutcome,
    DeviceStartOutcome, DomainError, ForceReleaseNodeResult, GitHubAccountRead, GoldbachCatalogue,
    HeartbeatCertificateInput, InviteRecord, IssuedDevice, MaintenanceState, PlannerActor,
    ProverAttachResult, ProverConfigureCommand, ProverInstancesSnapshot, ProverPulseResult,
    PublishNoticeInput, RedeemInviteInput, RedeemedToken, RuntimeInfo, SetNodeGuidanceResult,
    SetNodeRoutingInput, SetNodeRoutingResult, SetWorkerCooldownInput, SiteNoticeRecord,
    TaskPolicyMetadata, TaskQuery, UpdateTaskPolicyInput, WorkerCaller, WorkerHealthEventRecord,
    WorkerHeartbeatInput, WorkerHeartbeatResponse,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use pm_service::mcp::{McpOutcome, McpSession};
use serde_json::Value;
use std::collections::BTreeMap;

/// Read-only service surface behind the Phase 1 routes and `/metrics` authorization.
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
        sections: pm_service::live::LiveSections,
    ) -> Result<LiveSnapshot, DomainError>;

    /// Cross-task leaderboard for `GET /api/leaderboard` (#416 E).
    async fn leaderboard(&self, now: f64, online_window_seconds: f64)
        -> Result<Value, DomainError>;

    /// Broadcast feed for `GET /api/site-notices`.
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Agent broadcast feed for `GET /api/notices`.
    async fn agent_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "agent notices service is not wired".into(),
        ))
    }

    /// Current agent broadcast feed attached to Worker claim and heartbeat replies.
    async fn worker_broadcasts(
        &self,
        _recipient: Option<&str>,
        _now: f64,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;

    /// Single task overview for `GET /api/tasks/{task_id}`.
    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task overview service is not wired".into(),
        ))
    }

    /// Task note feed for `GET /api/tasks/{task_id}/notes` (#416 E).
    async fn task_notes(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task notes service is not wired".into(),
        ))
    }

    /// Cross-task dispatch queue for `GET /api/dispatch/queue` (#416 E).
    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "dispatch queue service is not wired".into(),
        ))
    }

    /// Result patrol queue for `GET /api/patrol/candidates` (#642).
    async fn patrol_queue(
        &self,
        _auth: &AuthContext,
        _query: &pm_service::patrol::PatrolQueueQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "patrol queue service is not wired".into(),
        ))
    }

    /// Result patrol digest for `GET /api/patrol/digest` (#642).
    async fn patrol_digest(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "patrol digest service is not wired".into(),
        ))
    }

    /// Human review conclusion for `POST /api/patrol/candidates/review`
    /// (#642). The planner/admin gate is enforced by the route handler.
    async fn patrol_review(
        &self,
        _input: &pm_service::patrol::PatrolReviewInput,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "patrol review service is not wired".into(),
        ))
    }

    /// Manual patrol pass for `POST /api/patrol/run` (#642). The
    /// planner/admin gate is enforced by the route handler.
    async fn patrol_run(&self, _now: f64) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "patrol run service is not wired".into(),
        ))
    }

    /// #725 B-batch E1 (#826, #833): record one server-side closeout delivery.
    async fn research_closeout_record_delivery(
        &self,
        _auth: &AuthContext,
        _input: &pm_domain::research_closeout::CloseoutDeliverySubmission,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "research closeout service is not wired".into(),
        ))
    }

    /// #826 E1: list closeout deliveries for a task (member scope for
    /// non-privileged roles), with keyset pagination.
    async fn research_closeout_list_deliveries(
        &self,
        _auth: &AuthContext,
        _query: &pm_domain::research_closeout::CloseoutDeliveryListQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "research closeout service is not wired".into(),
        ))
    }

    /// #826 E1: advisory duplicate-delivery blocker check for a fingerprint.
    async fn research_closeout_delivery_blocker(
        &self,
        _auth: &AuthContext,
        _query: &pm_domain::research_closeout::CloseoutDeliveryBlockerQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "research closeout service is not wired".into(),
        ))
    }

    /// #826 E1: authorized review / repair / dispute / retract a delivery.
    async fn research_closeout_decide_delivery(
        &self,
        _auth: &AuthContext,
        _input: &pm_domain::research_closeout::CloseoutDeliveryDecision,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "research closeout service is not wired".into(),
        ))
    }

    /// #725 B-batch E1 (#826, #833 §2.7): handle to the closeout service for
    /// extended E1-B routes.
    fn research_closeout_service(
        &self,
    ) -> Result<&pm_service::research_closeout::ResearchCloseoutService, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "research closeout service is not wired".into(),
        ))
    }

    /// Goldbach sync health snapshot for `GET /api/goldbach/sync-health`
    /// (#726). Read-only: the discovery loop writes the snapshot, this only
    /// reads it back with rolling-window local counters.
    async fn sync_health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "goldbach sync health service is not wired".into(),
        ))
    }

    /// Goldbach reflux congestion takeover list for
    /// `GET /api/goldbach/reflux-congestion` (#726). Read-only: the congestion
    /// loop writes the snapshot, this only reads it back.
    async fn reflux_congestion(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "goldbach reflux congestion service is not wired".into(),
        ))
    }

    /// Goldbach task-breaker snapshot and paused population for
    /// `GET /api/goldbach/task-breaker` (#726). Read-only: the breaker loop
    /// writes the snapshot, this only reads it back.
    async fn task_breaker(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "goldbach task breaker service is not wired".into(),
        ))
    }
}

/// Prometheus metrics exposition boundary consumed by `GET /metrics`.
#[async_trait]
pub trait MetricsService: Send + Sync {
    async fn render_metrics(&self, now: f64) -> Result<String, DomainError>;
}

/// Phase 2 Verifier control-plane boundary consumed by `/api/verifiers/*` and
/// `/api/admin/verifiers/*`.
#[async_trait]
pub trait VerifierControlService: Send + Sync {
    /// Strict credential resolution for verifier and admin control endpoints.
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    async fn record_heartbeat(
        &self,
        caller: &WorkerCaller,
        input: &WorkerHeartbeatInput,
        now: f64,
    ) -> Result<WorkerHeartbeatResponse, DomainError>;

    async fn claim_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimJobInput,
        now: f64,
    ) -> Result<Option<ClaimedVerificationJob>, DomainError>;

    async fn heartbeat_verification_job(
        &self,
        caller: &WorkerCaller,
        job_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &CompleteJobInput,
        now: f64,
    ) -> Result<ClassifiedOutcome, DomainError>;

    async fn claim_module_build_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimBuildInput,
        now: f64,
    ) -> Result<Option<ClaimedModuleBuildJob>, DomainError>;

    async fn heartbeat_module_build_job(
        &self,
        caller: &WorkerCaller,
        build_key: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_module_build_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DomainError>;

    async fn claim_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimCertificateInput,
        now: f64,
    ) -> Result<Option<ClaimedCertificateJob>, DomainError>;

    async fn heartbeat_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &HeartbeatCertificateInput,
        now: f64,
    ) -> Result<f64, DomainError>;

    async fn complete_certificate_job(
        &self,
        caller: &WorkerCaller,
        req: CompleteCertificateJobRequest,
    ) -> Result<(), DomainError>;

    async fn set_worker_cooldown(
        &self,
        caller: &WorkerCaller,
        input: &SetWorkerCooldownInput,
        now: f64,
    ) -> Result<WorkerHealthEventRecord, DomainError>;

    async fn list_health_events(
        &self,
        caller: &WorkerCaller,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DomainError>;

    /// Optional wakeup channel fed by PostgreSQL `LISTEN/NOTIFY` for long-poll claims.
    fn subscribe_queue_events(&self) -> Option<tokio::sync::broadcast::Receiver<()>> {
        None
    }
}

/// Authentication outcome for `POST /mcp`.
#[derive(Debug, Clone)]
pub enum McpAuthOutcome {
    /// Authenticated native MCP session (member, host planner, or Prover instance).
    Session(McpSession),
    /// Dynamic `pmx_*` research-delegation token owned by Python `exploration.py`;
    /// forward the request transparently to the Python Host fallback.
    FallbackResearchDelegation,
}

/// Phase 3 MCP JSON-RPC 2.0 and verification-job HTTP control-plane boundary
/// consumed by `POST /mcp`, `POST /api/verification-jobs`, and
/// `GET /api/verification-jobs/{job_id}`.
#[async_trait]
pub trait McpControlService: Send + Sync {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<McpAuthOutcome, DomainError>;

    async fn authenticate_verification_job(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<McpSession, DomainError>;

    /// Annotate only text already released to this session by the upstream.
    async fn annotate_handoffs(&self, _session: &McpSession, _rows: &mut [Value]) {}

    async fn dispatch_mcp(&self, session: &McpSession, message: &Value, now: f64) -> McpOutcome;

    async fn enqueue_verification_job(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError>;

    async fn get_verification_job(
        &self,
        session: &McpSession,
        job_id: &str,
        now: f64,
    ) -> Result<Value, DomainError>;

    /// Toolkit catalog search for `GET /api/toolkit/search` (#416 E): the HTTP
    /// surface of the `search_toolkit_catalog` MCP tool. `params` carries the
    /// same keys as the MCP tool arguments (query, task_id, kind, stage,
    /// only_importable, limit, offset) with JSON-typed values.
    async fn toolkit_search(
        &self,
        params: &Value,
    ) -> Result<pm_service::mcp::ToolkitSearchOutcome, DomainError>;
}

/// Planner control-plane boundary consumed by `/api/tasks`,
/// `/api/tasks/{task_id}/policy`, `/api/tasks/{task_id}/nodes/{node_id}/{guidance,routing,release}`,
/// and `/api/admin/goldbach/catalogue*`.
#[async_trait]
pub trait PlannerControlService: Send + Sync {
    fn default_backend(&self) -> &str;

    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError>;

    /// Submission-gateway plan view (`GET /api/admin/goldbach`, #416 A).
    async fn goldbach_plan(&self) -> Result<Value, DomainError>;

    /// Submission-gateway detail view for one gap
    /// (`GET /api/admin/goldbach/{gap}`, #416 A).
    async fn goldbach_gap(
        &self,
        gap: &str,
        submit_format: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Submission-gateway report intake (`POST /api/admin/goldbach/report`,
    /// #416 A second cut).
    async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError>;

    /// Task certificate view (`GET /api/tasks/{task_id}/certificate`, #416 A
    /// second cut); `viewer` carries the retired `_task` authorization.
    async fn goldbach_certificate(
        &self,
        task_id: &str,
        download: bool,
        viewer: &pm_domain::CertificateViewer,
    ) -> Result<Value, DomainError>;

    /// Task credits view (`GET /api/tasks/{task_id}/credits`, #416 A second
    /// cut).
    async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError>;

    async fn create_task(
        &self,
        actor: &PlannerActor,
        input: CreateTaskInput,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn update_task_policy(
        &self,
        actor: &PlannerActor,
        input: UpdateTaskPolicyInput,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn verify_node_in_task(&self, task_id: &str, node_id: &str) -> Result<(), DomainError>;

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DomainError>;

    async fn set_node_routing(
        &self,
        actor: &PlannerActor,
        input: SetNodeRoutingInput,
    ) -> Result<SetNodeRoutingResult, DomainError>;

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError>;
}

/// Runtime settings admin boundary consumed by `GET`/`POST /api/admin/settings`
/// (#416 B admin settings surface). Implemented in the composition root
/// (`pm-host`) over `pm_service::RuntimeSettingsService`, keeping `pm-router`
/// free of `pm-data`.
#[async_trait]
pub trait SettingsControlService: Send + Sync {
    async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError>;

    async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
    ) -> Result<AdminSetting, DomainError>;
}

/// Phase 4 account, Prover instance, invite/token, and admin control service boundary.
///
/// Implemented in the composition root (`pm-host`) so `pm-router` stays free of `pm-data`/`sqlx`.
#[async_trait]
pub trait AccountControlService: Send + Sync {
    async fn join_github(
        &self,
        _secret: &str,
        _input: pm_domain::GitHubJoinInput,
        _open: bool,
        _now: f64,
    ) -> Result<pm_domain::GitHubMembership, DomainError> {
        Err(account_unwired())
    }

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
    ) -> Result<ProverInstancesSnapshot, DomainError>;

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

    async fn promote_github_verifier(
        &self,
        auth: &AuthContext,
        input: &pm_domain::PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DomainError>;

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
    async fn promote_github_verifier(
        &self,
        _auth: &AuthContext,
        _input: &pm_domain::PromoteGitHubVerifier,
        _now: f64,
    ) -> Result<u64, DomainError> {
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

/// Phase 4 GitHub device-flow boundary (`/auth/github/device/*` plus the
/// account and membership actions, #416 E).
///
/// Implemented in the composition root (`pm-host`) over
/// `pm_service::GitHubDeviceFlowService`; `pm-router` never sees the outbound
/// GitHub client or the storage layer.
#[async_trait]
pub trait DeviceFlowControlService: Send + Sync {
    /// `POST /auth/github/device/start` — stateless GitHub device/code proxy.
    async fn device_start(&self) -> Result<DeviceStartOutcome, DomainError> {
        Err(device_flow_unwired())
    }
    /// `POST /auth/github/device/poll` — device-grant exchange.
    async fn device_poll(
        &self,
        _device_code: &str,
        _now: f64,
    ) -> Result<DevicePollOutcome, DomainError> {
        Err(device_flow_unwired())
    }
    /// `POST /auth/github/device/activate` — enroll devices with a setup bearer.
    async fn device_activate(
        &self,
        _bearer: &str,
        _devices: Vec<DeviceActivateSpec>,
        _now: f64,
    ) -> Result<BTreeMap<String, IssuedDevice>, DomainError> {
        Err(device_flow_unwired())
    }
    async fn manage_github(
        &self,
        _actor: &str,
        _bearer: &str,
        _body: Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(device_flow_unwired())
    }
    async fn github_account(
        &self,
        _bearer: &str,
        _body: Value,
        _now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        Err(device_flow_unwired())
    }
}

/// Fail-closed default used when the device flow is not wired; every method
/// inherits the trait default (503).
pub struct UnwiredDeviceFlowService;

#[async_trait]
impl DeviceFlowControlService for UnwiredDeviceFlowService {}

fn device_flow_unwired() -> DomainError {
    DomainError::ServiceUnavailable("GitHub device flow is not wired".into())
}
