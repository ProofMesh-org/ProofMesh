//! Issue #1166: PostgreSQL 16 integration tests for `ExternalVerifierBridge`
//! (`pm-service/src/verifier/reconciler.rs`) and `deliver_proof` against real
//! `PgRepositories`, real `claim_node` leases, and a recording trusted API.

use async_trait::async_trait;
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ClaimNodeRequest, CommitVerifiedProofRequest, DomainError, ExternalVerificationJobRecord,
};
use pm_service::auth::AuthContext;
use pm_service::mcp::{submission_payload_digest, McpConfig, McpOutcome, McpService, McpSession};
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, ExternalVerifierRuntime, McpProofDispatchInput,
    TrustedJobStatus, VerifierDagPayload, VerifierLeanPayload, VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod formal_signature;
mod preemption;
mod quota;
mod reconciliation;
mod runner;
mod settlement;

include!("fixtures.rs");
include!("recording_api.rs");
include!("mcp_helpers.rs");

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("proof_leases.rs");
include!("submission_replay.rs");
include!("draft_verification.rs");
include!("pmev_grayscale.rs");
