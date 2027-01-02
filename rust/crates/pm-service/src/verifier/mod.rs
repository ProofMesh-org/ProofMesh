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
    Committed {
        outcome: Box<CommitDecompositionOutcome>,
        /// True only when this call won the authoritative settlement CAS
        /// (owning the single confirmed-lease quote lock for `kept_claim`).
        did_commit: bool,
    },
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

/// Each probe is a separate Lean file with its own signed request identity.
/// A passing automatic proof is positive evidence of automatic solvability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionProbe {
    WellFormed,
    Automatic,
}

/// Outcome of polling an MCP verification job via
/// [`ExternalVerifierRuntime::poll_mcp_job_with_status`].
#[derive(Debug, Clone)]
pub struct PolledMcpJob {
    pub record: PublicVerificationJobRecord,
    /// True only when this poll won the authoritative decomposition settlement CAS.
    pub did_commit: bool,
    /// True when the bridge already executed confirmed-lease quote locking on CAS win.
    pub kept_quote_checked: bool,
    /// Confirmed personal quote and quote timestamp obtained on CAS win, if any.
    pub confirmed_kept_quote: Option<(Value, f64)>,
}

/// Dyn-compatible runtime bridge injected into `McpConfig` when external
/// `ProofMesh-Verifier` integration is configured.
#[async_trait]
pub trait ExternalVerifierRuntime: Send + Sync {
    /// True means the selected probe compiled. False requires a signed
    /// rejection. Transport and capacity errors must never be treated as false.
    async fn verify_task_admission(
        &self,
        _task: &pm_domain::CreateTaskDbParams,
        _creator: Option<&str>,
        _probe: AdmissionProbe,
        _budget: std::time::Duration,
    ) -> Result<bool, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "trusted task admission verifier unavailable".into(),
        ))
    }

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

    async fn poll_mcp_job_with_status(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PolledMcpJob>, DomainError> {
        Ok(self
            .poll_mcp_job(job_id, now)
            .await?
            .map(|record| PolledMcpJob {
                record,
                did_commit: false,
                kept_quote_checked: false,
                confirmed_kept_quote: None,
            }))
    }
}
