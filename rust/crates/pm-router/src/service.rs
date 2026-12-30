//! Service boundaries consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route, metrics route, Phase 3 MCP route, and
//! Phase 4 Planner control-plane route is expressed here as an object-safe
//! trait implemented in the composition root (`pm-host`).

use crate::LiveResponse;
use async_trait::async_trait;
use pm_domain::{
    AdminMemberTokenRecord, AdminSetting, CreatePatInput, CreateTaskInput, CreatedPat, DomainError,
    ForceReleaseNodeResult, GitHubAccountRead, MaintenanceState, MemberPatRecord, PlannerActor,
    ProverAttachResult, ProverConfigureCommand, ProverInstancesSnapshot, ProverPulseResult,
    PublishNoticeInput, RejectReplanProposalInput, RejectReplanProposalResult,
    ReplanProposalDetail, ReviewCountCounterexampleRequest, ReviewCountCounterexampleResult,
    RuntimeInfo, SetNodeGuidanceResult, SetNodeRoutingInput, SetNodeRoutingResult,
    SiteNoticeRecord, TaskPolicyMetadata, TaskQuery, UpdateTaskPolicyInput,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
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
    ) -> Result<LiveResponse, DomainError>;

    /// Cross-task leaderboard for `GET /api/leaderboard` (#416 E).
    async fn leaderboard(&self, now: f64, online_window_seconds: f64)
        -> Result<Value, DomainError>;

    /// Verifier pool health summary for `GET /api/verifiers` (#1003).
    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<LiveResponse, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "verifiers pool service is not wired".into(),
        ))
    }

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

    async fn task_switcher(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<Value>, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task switcher unavailable".into(),
        ))
    }

    async fn task_catalog(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: pm_domain::CatalogQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task catalog unavailable".into(),
        ))
    }

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;

    async fn task_tree(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskTreeQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task tree service is not wired".into(),
        ))
    }

    async fn node_detail(
        &self,
        _auth: &AuthContext,
        _task_id: &str,
        _node_id: &str,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "node detail service is not wired".into(),
        ))
    }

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

    /// Single task overview honoring `include_proofs` without serializing
    /// heavy proof/pruned-node payloads when `include_proofs` is false.
    async fn task_overview_with_options(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        include_proofs: bool,
    ) -> Result<Value, DomainError> {
        let mut payload = self.task_overview(auth, now, task_id).await?;
        if !include_proofs {
            if let Some(task) = payload.as_object_mut() {
                task.remove("merged_source");
                let pruned =
                    if let Some(nodes) = task.get_mut("nodes").and_then(Value::as_array_mut) {
                        let before = nodes.len();
                        nodes.retain(|n| n.get("status").and_then(Value::as_str) != Some("PRUNED"));
                        Some(before - nodes.len())
                    } else {
                        None
                    };
                if let Some(count) = pruned {
                    task.insert("pruned_nodes_count".into(), serde_json::json!(count));
                }
            }
        }
        Ok(payload)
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
}

/// Prometheus metrics exposition boundary consumed by `GET /metrics`.
#[async_trait]
pub trait MetricsService: Send + Sync {
    async fn render_metrics(&self, now: f64) -> Result<String, DomainError>;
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
    ) -> Result<McpSession, DomainError>;

    async fn authenticate_verification_job(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<McpSession, DomainError>;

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
}

/// Planner control-plane boundary consumed by `/api/tasks`,
/// `/api/tasks/{task_id}/policy`, `/api/tasks/{task_id}/credits`, and
/// `/api/tasks/{task_id}/nodes/{node_id}/{guidance,routing,release}`.
#[async_trait]
pub trait PlannerControlService: Send + Sync {
    fn default_backend(&self) -> &str;

    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    /// Task contributor credits view (`GET /api/tasks/{task_id}/credits`).
    async fn task_credits(&self, task_id: &str) -> Result<Value, DomainError>;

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
        expected: Option<&pm_domain::GuidanceBaseline>,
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
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError>;

    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError>;

    async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError>;

    async fn approve_replan_proposal(
        &self,
        actor: &PlannerActor,
        task_id: &str,
        proposal_id: &str,
        review_note: &str,
        now: f64,
    ) -> Result<Value, DomainError>;

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        task_id: &str,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError>;
}

/// Runtime settings admin boundary consumed by `GET`/`POST /api/admin/settings`
/// (#416 B admin settings surface). Implemented in the composition root
/// (`pm-host`) over `pm_service::AdminSettingsService`, keeping `pm-router`
/// free of `pm-data`.
#[async_trait]
pub trait SettingsControlService: Send + Sync {
    fn admin_model_tiers(&self) -> Value;

    async fn put_model_tier(
        &self,
        actor: &str,
        model_id: String,
        tier: String,
        aliases: Vec<String>,
        version: String,
    ) -> Result<Value, DomainError>;

    async fn delete_model_tier(
        &self,
        actor: &str,
        model_id: String,
        version: String,
    ) -> Result<(), DomainError>;

    async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError>;

    async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
    ) -> Result<AdminSetting, DomainError>;
}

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
