//! Phase 3 lock-free-schema proof-graph repository (`pm-data::repo::nodes`).
//!
//! ## Global Acyclic Lock-Ordering Invariant
//!
//! All write transactions in this module abolish the legacy SQLite-inherited
//! schema-wide `pg_advisory_xact_lock(hashtext(current_schema()))` and enforce
//! a strict global lock hierarchy to prevent AB-BA deadlocks.
//!
//! Claims, extensions and final reservations take applicable claim gates
//! before graph locks (member advisory lock, then `prover_instances` row).
//! They retain those gates through commit. Decompositions and structured
//! replans reserve new child IDs in advisory key order after any gates and
//! before taking graph row locks. Graph locks follow this order.
//!
//! 1. **`nodes` rows in strictly ascending `node_id` order**
//!    (`ORDER BY node_id ASC FOR UPDATE`, or `FOR UPDATE OF n SKIP LOCKED` for
//!    `claim_next_node`).
//! 2. **Single `tasks` row second (`SELECT ... FROM tasks WHERE task_id = $1 FOR UPDATE` or `FOR SHARE`)**
//!    — acquired ONLY after the required `nodes` row locks when serializing
//!    task-scoped invariants:
//!    - `claim_node` / `claim_next_node`: `tasks FOR SHARE` re-verification of
//!      `status`, `dispatch_enabled`, and `tags` against concurrent pause/archive;
//!    - `commit_verified_proof`: terminal readiness & `tasks.merge_version` bump;
//!    - `commit_decomposition`: live dependency and child graph validation.
//!
//! No transaction in this repository ever locks `tasks` before `nodes`.
//! Ordinary lease mutations enforce optimistic CAS fencing on `claimed_by`,
//! `lease_epoch`, `version`, and `lease_expires_at > now`, backed by
//! `submission_receipts` disconnect replay and PostgreSQL `gen_random_uuid()`
//! cryptographically random job/submission IDs. A final proof instead owns
//! a VERIFYING lock through its job ID, original holder, epoch and version.

mod child_ids;
mod claim;
mod decomposition;
pub(super) mod member_quota;
mod overview;
mod postgres;
mod preemption;
mod proof_quota;
mod prover_rpc;
mod receipts;
mod repository;
mod verification;

pub(super) use child_ids::lock_new_child_ids;
pub(super) use decomposition::{
    effective_child_routing, execute_commit_decomposition_in_tx, has_single_unresolved_new_child,
};
pub use prover_rpc::McpProverRepository;
use receipts::{
    capped_expiry, current_schedule_policy, decode_claimed_lease, decode_json_vec,
    effective_total_tokens, insert_receipt_with_kept, schedule_permits_task, CAS_CLAIM_NODE,
    CLOSE_SESSION_ON_TERMINAL, INSERT_CONTRIBUTION_SESSION, TOUCH_SESSION_ACTIVITY,
};
pub(super) use receipts::{check_receipt_replay, insert_receipt, ReceiptKey};
pub use repository::{McpReadRepository, NodeWriteRepository};
pub(super) use verification::execute_commit_verified_proof_in_tx;
