//! Phase 4 Slice 2 PostgreSQL 16 repositories for `runtime_settings` (#336) and
//! Planner control-plane write operations.
//!
//! Uses only `sqlx = "0.8"` via `PgPoolHandle`, enforces task ownership & partial-field
//! merges atomically inside `FOR UPDATE` write transactions (zero TOCTOU / zero N+1),
//! and locks multi-node mutations in ascending `node_id` order (`ORDER BY node_id ASC FOR UPDATE`).

mod dispatch;
mod helpers;
mod node_settings;
mod proposal_review;
pub(crate) mod replanning;
mod runtime_settings;
mod task_policy;

use helpers::{authorize_locked_targets, decode_str_list, map_sqlx};
pub use runtime_settings::RuntimeSettingsRepository;

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use sqlx::Row;

/// Planner write control-plane repository.
///
/// Every mutating method verifies task ownership (`check_can_manage_task`) and merges partial
/// updates atomically inside the same `FOR UPDATE` write transaction, returning `DomainError`
/// directly so 403/400/404/409/503 semantics are preserved without cross-transaction TOCTOU.
#[async_trait]
pub trait PlannerWriteRepository: Send + Sync {
    /// Apply the planner-owned, version-fenced node replan transaction (`C-064`).
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
    ) -> Result<ResetNodeReplanResult, DomainError>;

    /// Replay a bare reset by planner, node and operation ID. Check the
    /// expected version only for a new operation. Older backends must never
    /// silently discard either guard.
    async fn replan_node_with_options(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
        operation_id: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        if operation_id.is_some() || expected_version.is_some() {
            return Err(DomainError::ServiceUnavailable(
                "guarded replan is not supported by this repository".into(),
            ));
        }
        self.replan_node(actor, req).await
    }

    /// Review a count counterexample attached to the current node version (`C-064`).
    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError>;

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError>;

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError>;

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError>;

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError>;

    async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError>;

    async fn node_task_id(&self, node_id: &str) -> Result<Option<String>, DomainError>;

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError>;

    async fn insert_replan_proposal(
        &self,
        req: &ProposeReplanRequest,
    ) -> Result<serde_json::Value, DomainError>;

    async fn get_replan_proposal(
        &self,
        proposal_id: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError>;

    async fn list_replan_proposals_detail(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError>;

    async fn authorize_task_management(
        &self,
        actor: &PlannerActor,
        task_id: &str,
    ) -> Result<(), DomainError>;

    /// Authorize against the current owner before returning a committed write.
    async fn replay_replan_decomposition(
        &self,
        _actor: &PlannerActor,
        _node_id: &str,
        _operation: &ReplanOperation,
    ) -> Result<Option<serde_json::Value>, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "structured replan receipts are not supported by this repository".into(),
        ))
    }

    async fn apply_replan_decomposition_with_operation(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
        operation: Option<&ReplanOperation>,
    ) -> Result<serde_json::Value, DomainError> {
        if operation.is_some() {
            return Err(DomainError::ServiceUnavailable(
                "structured replan receipts are not supported by this repository".into(),
            ));
        }
        self.apply_replan_decomposition(actor, req).await
    }

    async fn apply_replan_decomposition(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
    ) -> Result<serde_json::Value, DomainError>;

    async fn supersede_stale_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
    ) -> Result<bool, DomainError>;
}

// ---------------------------------------------------------------------------
// PlannerWriteRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl PlannerWriteRepository for PgRepositories {
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        replanning::replan_node(self, actor, req, None, None).await
    }

    async fn replan_node_with_options(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
        operation_id: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        replanning::replan_node(self, actor, req, operation_id, expected_version).await
    }

    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        replanning::review_count_counterexample(self, actor, req).await
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        task_policy::create_root_task(self, params).await
    }

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        task_policy::update_task_policy(self, params).await
    }

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        node_settings::set_node_guidance(self, actor, node_id, guidance, expected).await
    }

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        node_settings::set_node_routing(self, params).await
    }

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        dispatch::set_node_dispatch(self, params).await
    }

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        dispatch::force_release_node(self, actor, node_id, reason, expected_lease_epoch, now).await
    }

    async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        dispatch::resolve_failure_aggregate(self, actor, aggregate_id, reason, now).await
    }

    async fn node_task_id(&self, node_id: &str) -> Result<Option<String>, DomainError> {
        node_settings::node_task_id(self, node_id).await
    }

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        proposal_review::reject_replan_proposal(
            self,
            actor,
            proposal_id,
            reviewer,
            review_note,
            now,
        )
        .await
    }

    async fn insert_replan_proposal(
        &self,
        req: &ProposeReplanRequest,
    ) -> Result<serde_json::Value, DomainError> {
        replanning::proposals::insert_replan_proposal(self, req).await
    }

    async fn get_replan_proposal(
        &self,
        proposal_id: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError> {
        replanning::proposals::get_replan_proposal(self, proposal_id).await
    }

    async fn list_replan_proposals_detail(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        replanning::proposals::list_replan_proposals_detail(self, task_id, status).await
    }

    async fn authorize_task_management(
        &self,
        actor: &PlannerActor,
        task_id: &str,
    ) -> Result<(), DomainError> {
        replanning::proposals::authorize_task_management(self, actor, task_id).await
    }

    async fn apply_replan_decomposition(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
    ) -> Result<serde_json::Value, DomainError> {
        self.apply_replan_decomposition_with_operation(actor, req, None)
            .await
    }

    async fn replay_replan_decomposition(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        operation: &ReplanOperation,
    ) -> Result<Option<serde_json::Value>, DomainError> {
        replanning::apply::replay_replan_decomposition(self, actor, node_id, operation).await
    }

    async fn apply_replan_decomposition_with_operation(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
        operation: Option<&ReplanOperation>,
    ) -> Result<serde_json::Value, DomainError> {
        replanning::apply::apply_replan_decomposition(self, actor, req, operation).await
    }

    async fn supersede_stale_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
    ) -> Result<bool, DomainError> {
        replanning::dag::supersede_stale_replan_proposal(self, actor, proposal_id).await
    }
}

#[cfg(test)]
mod tests;
