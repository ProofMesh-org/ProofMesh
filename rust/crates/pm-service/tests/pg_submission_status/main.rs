//! Issue #870: read-only submission-key status query on `get_verification_job`
//! (`submit_refinement` disconnect recovery). Runs against PostgreSQL 16 in a
//! disposable schema with the real `PgRepositories` commit/reservation paths and a
//! recording `ExternalVerifierRuntime` to prove zero verifier polling / dispatch.

use async_trait::async_trait;
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ChildNodeSpec, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DomainError, PublicVerificationJobRecord,
};
use pm_service::auth::AuthContext;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::verifier::{
    ExternalVerifierRuntime, McpDecompositionDispatchInput, McpDecompositionOutcome,
    McpProofDispatchInput,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

mod decomposition;

include!("fixtures.rs");
include!("mcp.rs");
include!("snapshot.rs");

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("lifecycle.rs");
include!("isolation.rs");
include!("receipts.rs");
include!("queries.rs");
