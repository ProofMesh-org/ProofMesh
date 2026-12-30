//! Prover instances (/api/me/agents/*).

use crate::DomainError;
use serde::{Deserialize, Serialize};

pub const PROVER_MAX_INSTANCES: i32 = 32;
pub const PROVER_HEARTBEAT_TTL_SECS: f64 = 60.0;
pub const PROVER_HANDOFF_COOLDOWN_SECS: f64 = 60.0;
pub const PROVER_SESSION_PREFIX: &str = "pm_agent_";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverInstanceRow {
    pub member_id: String,
    pub slot: i32,
    pub agent_id: String,
    pub enabled: bool,
    pub session_hash: Option<String>,
    pub issuer_hash: Option<String>,
    pub last_seen_at: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProofQuota {
    pub job_id: String,
    pub node_id: String,
    pub agent_id: String,
    pub acknowledged: bool,
    pub locked: bool,
    pub released: bool,
    pub owner: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverVerificationEntry {
    pub claimed_by: String,
    pub node_id: String,
    pub quota_occupied: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverLeaseEntry {
    pub claimed_by: String,
    pub node_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProverSnapshotRaw {
    pub instances: Vec<ProverInstanceRow>,
    pub active_leases: Vec<ProverLeaseEntry>,
    pub verifying: Vec<ProverVerificationEntry>,
    pub solved_last_hour: std::collections::BTreeMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverAgentView {
    pub slot: i32,
    pub agent_id: String,
    pub enabled: bool,
    pub status: String,
    pub node_id: Option<String>,
    pub last_seen_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solved_hour: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverInstancesSnapshot {
    pub desired_count: usize,
    pub max_instances: i32,
    pub lease_limit: i64,
    pub active_leases: usize,
    pub solving_count: usize,
    pub verifying_count: usize,
    pub remaining_leases: usize,
    pub verifying: Vec<ProverVerificationEntry>,
    pub agents: Vec<ProverAgentView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solved_hour: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProverConfigureCommand {
    Count(i32),
    Stop(Vec<i32>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProverAttachResult {
    pub agent_id: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProverPulseResult {
    #[serde(skip)]
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcasts: Option<serde_json::Value>,
    pub stop: bool,
    pub enabled: bool,
    pub node_id: Option<String>,
}

/// Validate a Prover slot number (`1..=32`).
pub fn validate_prover_slot(slot: i32) -> Result<i32, DomainError> {
    if !(1..=PROVER_MAX_INSTANCES).contains(&slot) {
        return Err(DomainError::BadRequest(format!(
            "slot must be an integer from 1 to {PROVER_MAX_INSTANCES}"
        )));
    }
    Ok(slot)
}
