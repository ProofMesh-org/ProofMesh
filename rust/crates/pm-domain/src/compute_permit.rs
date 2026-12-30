//! Restricted PMEV computation. A permit confers no receipt signing authority.

use serde::{Deserialize, Serialize};

/// The service injects the configured center and the hash of the presented
/// member PAT. Neither can be supplied by a JSON client.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalPermitRequest {
    #[serde(skip)]
    pub center_id: String,
    #[serde(skip)]
    pub token_hash: String,
    pub worker_id: String,
    pub member_id: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalPermit {
    pub permit_id: String,
    pub worker_id: String,
    pub member_id: String,
    pub scope: String,
    pub generation: i64,
    /// Unix seconds, evaluated using the database clock.
    pub expires_at: i64,
}

/// A decision binds the original Host request to one Edge execution. The
/// Edge lease epoch is independent of the proof submitter's Host node epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalDecisionRequest {
    #[serde(skip_deserializing)]
    pub center_id: String,
    /// Current executor policy, checked only after exact replay. A change in
    /// the designated rerun device must not invalidate a committed decision.
    #[serde(skip)]
    pub executor_allowed: bool,
    pub request_id: String,
    pub request_sha256: String,
    pub worker_id: String,
    pub member_id: String,
    pub scope: String,
    pub permit_id: Option<String>,
    pub generation: i64,
    pub lease_id: String,
    pub lease_epoch: i64,
    pub attempt: i64,
    pub certificate_sha256: Option<String>,
    pub passed: bool,
}

/// Only a persisted, non-terminal denial authorizes a fresh center execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalDecision {
    pub decision_id: String,
    pub approved: bool,
    /// A terminal denial. Neither the original lease nor a rerun may sign.
    pub retired: bool,
}
