//! External `ProofMesh-Verifier` bridge (`pm-service::verifier`, #985).
//!
//! Keeps HTTP transport (`reqwest`), HMAC-SHA256 receipt validation, Lean leaf
//! source assembly, and reconciliation strictly decoupled from `pm-router` and
//! `sqlx`. When unconfigured, Host submission endpoints preserve fail-closed
//! migration 0026 behavior.

pub mod assembly;
pub mod client;
pub(crate) mod import_hints;
pub mod lanes;
pub mod multi_merge;
pub mod reconciler;

use async_trait::async_trait;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionOutcome, CommitDecompositionRequest, DomainError,
    PublicVerificationJobRecord,
};
use serde_json::Value;

pub use client::{
    verify_signed_status_with_pmev_keys, ExternalVerifierApi, ExternalVerifierConfig,
    HttpExternalVerifier, SameHostPlanConfig, TrustedJobStatus, TrustedVerifierConfig,
    VerifierDagPayload, VerifierLeanPayload, VerifierRequestEnvelope, VerifierRunnerPayload,
};
pub use multi_merge::{
    sign_multi_merge_receipt, verify_multi_merge_receipt, MultiMergeConfig, MultiMergeService,
};
pub use reconciler::ExternalVerifierBridge;

/// Canonical Lean 4 workbench identifier (`C-032`), matching
/// `ProofMesh-Bench-Lean4/bench.json` and `deploy/lean4-delivery.example.json`.
pub(crate) const LEAN4_BENCH_ID: &str = "lean4-proof";

pub(crate) fn is_lean_l1_capability(capability: &str) -> bool {
    matches!(capability, "lean4:l1" | "lean4:l1-glue")
}

pub(crate) fn is_lean_verified_proof_capability(capability: &str) -> bool {
    is_lean_l1_capability(capability) || capability == pm_domain::PMEV_DAG_L2_CAPABILITY
}

pub(crate) fn verification_error_code(execution_class: Option<&str>) -> &'static str {
    match execution_class {
        Some("ENV_FAULT") => "WORKER_ENV_FAULT",
        Some("RESOURCE_LIMIT") => "RESOURCE_LIMIT",
        Some("TRANSPORT") => "TRANSPORT_TIMEOUT",
        Some("LEASE_CONFLICT") => "LEASE_CONFLICT",
        _ => "COMPILE_ERROR",
    }
}

/// Normalized input handed from `McpService::deliver_proof` into the external
/// verifier runtime.
#[derive(Debug, Clone)]
pub struct McpProofDispatchInput {
    pub operation: String,
    pub node_id: String,
    pub proof_body: String,
    pub helpers: String,
    pub imports: Option<Vec<String>>,
    pub verifier_channel: pm_domain::VerifierChannel,
    pub modules: Option<Vec<pm_domain::PmevRawModuleInput>>,
    pub agent_id: String,
    pub member_id: String,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    pub primary_role: Option<String>,
    pub lease_epoch: Option<i32>,
    pub submission_id: Option<String>,
    pub explicit_submission: bool,
    pub request_digest: String,
    pub payload_json: String,
    pub lease_ttl_seconds: f64,
    pub now: f64,
}

/// Normalized input handed from `McpService` (`submit_skeleton` /
/// `submit_refinement`) into the external verifier runtime.
#[derive(Debug, Clone)]
pub struct McpDecompositionDispatchInput {
    pub commit_req: CommitDecompositionRequest,
    pub submitted_imports: Option<Vec<String>>,
    pub authenticated_member: Option<String>,
    pub instance_session: Option<String>,
    pub primary_role: Option<String>,
    pub explicit_submission: bool,
    pub request_digest: String,
    pub auth: crate::auth::AuthContext,
    pub model_tiers: crate::live::ModelTierCatalog,
}

/// Outcome of dispatching and waiting on an MCP decomposition glue check.
#[derive(Debug, Clone, PartialEq)]
pub enum McpDecompositionOutcome {
    /// Trusted glue verification passed and the decomposition committed.
    Committed(Box<CommitDecompositionOutcome>),
    /// Trusted glue verification rejected the Lean glue proof; payload has
    /// `"ok": false` so MCP surfaces structured Lean diagnostics with
    /// `isError: true` while preserving the caller's lease.
    Rejected(Value),
}

/// Lease-free Lean glue verification input for replan workflows
/// (`propose_replan`, `approve_replan_proposal`, and `replan_node`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReplanGlueVerifyInput {
    pub operation: String,
    /// Bound to the reservation separately. Never accept identity from tool arguments.
    #[serde(skip)]
    pub actor: pm_domain::PlannerActor,
    #[serde(skip)]
    pub agent_id: Option<String>,
    #[serde(skip)]
    pub instance_session: Option<String>,
    #[serde(skip)]
    pub now: f64,
    /// An explicitly new execution can make a new pruning decision.
    #[serde(skip)]
    pub operation_id: Option<String>,
    /// Only approvals have a persisted proposal to retry across requests.
    pub proposal_id: Option<String>,
    /// Approval rechecks the stored author's work, independently of the reviewer.
    #[serde(skip)]
    pub proposal_proposer: Option<String>,
    pub target_node_id: String,
    pub expected_version: Option<i32>,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub children: Vec<ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
}

/// Result of running a trusted Lean glue check for a replan operation.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplanGlueVerifyOutcome {
    Passed {
        effective_imports: Vec<String>,
        task_id: String,
        target_version: i32,
        context_digest: String,
        job_id: Option<String>,
    },
    /// Verification is still running. No approval or graph mutation has committed.
    Pending(Value),
    /// Target node moved past `expected_version` or was pruned before Lean check.
    Stale {
        target_status: String,
        current_version: i32,
    },
    Rejected(Value),
}

/// Dyn-compatible runtime bridge injected into `McpConfig` when external
/// `ProofMesh-Verifier` integration is configured.
#[async_trait]
pub trait ExternalVerifierRuntime: Send + Sync {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError>;

    /// Preserve the existing dispatch interface for runtimes without import analysis.
    async fn dispatch_mcp_proof_with_hints(
        &self,
        input: McpProofDispatchInput,
        auto_narrow_init: bool,
    ) -> Result<(PublicVerificationJobRecord, Option<Value>), DomainError> {
        if auto_narrow_init {
            return Err(DomainError::ServiceUnavailable(
                "draft import analysis unavailable".into(),
            ));
        }
        Ok((self.dispatch_mcp_proof(input).await?, None))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError>;

    async fn verify_replan_glue(
        &self,
        input: ReplanGlueVerifyInput,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        Err(DomainError::ServiceUnavailable(format!(
            "trusted external verifier is not configured for {}",
            input.operation
        )))
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError>;
}
