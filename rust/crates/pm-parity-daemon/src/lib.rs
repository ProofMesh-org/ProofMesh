//! `pm-parity-daemon`: E5 unattended research campaign daemon v1.3 (#725).
//!
//! The daemon is a thin, deterministic scheduler on top of `pm-parity-lab` and
//! the shared `pm-barrier-ledger`:
//!
//! * every task is pre-flighted against the shared failure ledger
//!   (`check_route_barriers`); a `FALSE`/`BARRIER` hit skips the task forever
//!   and never runs its subtasks;
//! * every subtask maps one-to-one onto a public `pm-parity-lab` entry point
//!   (probe, frozen holdout, v1.1 inequality chain, dual-representation audit)
//!   and its raw output is stored verbatim;
//! * `checkpoint.json` is written atomically after every completed subtask
//!   (temporary sibling + fsync + rename) and is self-verifying (SHA-256 of
//!   the canonical payload), so `resume-campaign` never recomputes a completed
//!   item and refuses tampered state;
//! * wall-clock, cumulative candidate-count and memory-watermark circuit
//!   breakers stop the campaign gracefully with a durable checkpoint;
//! * completed tasks produce sign-off-only request packets compatible with
//!   `validate_parity_promotion` (`requires_reflector_signoff: true`,
//!   `promoted: false`); the daemon never promotes, approves or merges.
//!
//! This crate deliberately does not depend on `pm-service`, the network, a
//! database or Python.  It is a scheduling layer, not a research engine.

pub mod closeout_eval;
pub mod engine;
pub mod fsio;
pub mod gap_campaign;
pub mod memory;
pub mod report;
pub mod spec;
pub mod state;
pub mod usage;

use std::fmt;

pub use engine::{resume_campaign, run_campaign, RunOptions, RunOutcome};
pub use gap_campaign::{run_gap_campaign, GapRunOptions, GapRunOutcome, GapStage};
pub use spec::{CampaignSpec, SubtaskKind, SubtaskSpec, TargetSpec, TaskSpec};

/// Fatal daemon error (invalid spec, inconsistent state, I/O failure).  A
/// graceful circuit-breaker stop is *not* an error: it is reported through
/// [`RunOutcome::status`] and the durable checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonError {
    pub message: String,
}

impl DaemonError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DaemonError {}

impl From<String> for DaemonError {
    fn from(message: String) -> Self {
        Self { message }
    }
}

impl From<std::io::Error> for DaemonError {
    fn from(error: std::io::Error) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}
