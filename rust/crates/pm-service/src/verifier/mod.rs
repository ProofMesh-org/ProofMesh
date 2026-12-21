//! External `ProofMesh-Verifier` bridge (`pm-service::verifier`, #985).
//!
//! Keeps HTTP transport (`reqwest`), HMAC-SHA256 receipt validation, Lean leaf
//! source assembly, and reconciliation strictly decoupled from `pm-router` and
//! `sqlx`. When unconfigured, Host submission endpoints preserve fail-closed
//! migration 0026 behavior.

pub mod assembly;
pub mod client;
pub mod reconciler;

use async_trait::async_trait;
use pm_domain::{DomainError, PublicVerificationJobRecord};

pub use client::{
    DraftJobStatus, DraftVerifierConfig, ExternalVerifierApi, ExternalVerifierConfig,
    HttpExternalVerifier, SameHostPlanConfig, TrustedJobStatus, TrustedVerifierConfig,
    VerifierLeanPayload, VerifierRequestEnvelope,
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

/// Dyn-compatible runtime bridge injected into `McpConfig` when external
/// `ProofMesh-Verifier` integration is configured.
#[async_trait]
pub trait ExternalVerifierRuntime: Send + Sync {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError>;

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError>;
}
