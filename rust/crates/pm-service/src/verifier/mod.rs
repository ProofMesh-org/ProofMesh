//! External `ProofMesh-Verifier` bridge (`pm-service::verifier`, #985).
//!
//! Keeps HTTP transport (`reqwest`), HMAC-SHA256 receipt validation, Lean leaf
//! source assembly, and reconciliation strictly decoupled from `pm-router` and
//! `sqlx`. When unconfigured, Host submission endpoints preserve fail-closed
//! migration 0026 behavior.

pub mod assembly;
pub mod client;
pub mod lanes;
pub mod reconciler;

use async_trait::async_trait;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, DomainError,
    PublicVerificationJobRecord,
};
use serde_json::Value;

pub use client::{
    ExternalVerifierApi, ExternalVerifierConfig, HttpExternalVerifier, SameHostPlanConfig,
    TrustedJobStatus, TrustedVerifierConfig, VerifierLeanPayload, VerifierRequestEnvelope,
};
pub use reconciler::ExternalVerifierBridge;

fn is_lean_l1_capability(capability: &str) -> bool {
    matches!(capability, "lean4:l1" | "lean4:l1-glue")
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

/// Input for a replan glue check (planner-review lane; no active lease required).
#[derive(Debug, Clone)]
pub struct ReplanGlueCheckInput {
    pub node_id: String,
    pub children: Vec<pm_domain::ChildNodeSpec>,
    pub shared_child_ids: Vec<String>,
    pub glue_proof: String,
    pub glue_helpers: String,
}

/// Outcome of a replan glue check against the trusted external verifier.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplanGlueCheckOutcome {
    Verified { node_version: i32 },
    Rejected(Value),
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

/// Dyn-compatible runtime bridge injected into `McpConfig` when external
/// `ProofMesh-Verifier` integration is configured.
#[async_trait]
pub trait ExternalVerifierRuntime: Send + Sync {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError>;

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError>;

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError>;

    async fn verify_replan_glue(
        &self,
        _input: ReplanGlueCheckInput,
    ) -> Result<ReplanGlueCheckOutcome, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "replan glue verification is not supported by this verifier".into(),
        ))
    }
}
