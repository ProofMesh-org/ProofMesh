//! PostgreSQL repository for external `ProofMesh-Verifier` dispatches (`migration 0028`, #985).

mod deliveries;
mod helpers;
mod mcp_jobs;
mod postgres;
mod repository;
mod retention;
mod settle;

pub(super) use helpers::load_decomposition_context_in_tx;
pub use repository::ExternalVerifierRepository;
pub use retention::ExternalJobRetention;
