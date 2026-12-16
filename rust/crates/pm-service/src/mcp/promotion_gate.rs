//! Failure-ledger barrier radar and anti-hollow-reduction promotion gate
//! (#725 Slice 3).
//!
//! Implementation lives in the shared `pm-barrier-ledger` crate so that
//! `pm-service` (MCP tools) and `pm-parity-lab` (research loop) use a single
//! ledger snapshot, a single pinned digest, and a single exact-ID /
//! whole-token / parity-shift-scoped matcher.

pub use pm_barrier_ledger::*;
