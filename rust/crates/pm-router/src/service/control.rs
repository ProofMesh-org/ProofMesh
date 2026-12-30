use async_trait::async_trait;
use pm_domain::{
    AdminSetting, CreateTaskInput, DomainError, ForceReleaseNodeResult, PlannerActor,
    RejectReplanProposalInput, RejectReplanProposalResult, ReplanProposalDetail,
    ReviewCountCounterexampleRequest, ReviewCountCounterexampleResult, SetNodeGuidanceResult,
    SetNodeRoutingInput, SetNodeRoutingResult, TaskPolicyMetadata, UpdateTaskPolicyInput,
};
use pm_service::auth::{AuthContext, Credentials};
use pm_service::mcp::{McpOutcome, McpSession};
use serde_json::Value;
use std::collections::BTreeMap;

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
