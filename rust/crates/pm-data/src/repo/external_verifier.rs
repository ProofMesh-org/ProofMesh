//! PostgreSQL repository for external `ProofMesh-Verifier` dispatches (`migration 0028`, #985).

mod deliveries;
mod helpers;
mod mcp_jobs;
mod postgres;
mod repository;
mod retention;
mod settle;

const REPLAN_DISPATCH_TIMEOUT_SECS: f64 = 30.0;
const REPLAN_RECOVERY_SECS: f64 = 2.0 * REPLAN_DISPATCH_TIMEOUT_SECS;

pub(super) use helpers::load_decomposition_context_in_tx;
pub use repository::{ExternalVerifierFollowup, ExternalVerifierRepository};
pub use retention::ExternalJobRetention;
