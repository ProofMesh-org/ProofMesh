//! Phase 4 Slice 2 domain models and contract validators for PG 16 `runtime_settings`
//! and Planner control-plane write operations.
//!
//! Strictly I/O-free and framework-free.

mod node;
mod replan;
mod task;
#[cfg(test)]
mod tests;
mod validation;

pub use node::*;
pub use replan::*;
pub use task::*;
pub use validation::*;

use crate::DomainError;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// PG 16 runtime_settings (#336 — proofmesh/schema/metadata.py & goldbach_policy.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSettingRecord {
    pub name: String,
    pub value_json: String,
    pub version: i64,
}

/// An operator-owned boolean setting, including its durable edit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSetting {
    pub value: bool,
    pub startup: bool,
    pub overridden: bool,
    pub version: i64,
}

// ---------------------------------------------------------------------------
// Planner identity & task ownership (service.py::assert_can_manage_task)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannerActor {
    pub role: String,
    pub member_id: Option<String>,
}

impl PlannerActor {
    /// The Host token can manage tasks, but its MCP proposals are attributed to
    /// "anonymous". Review decisions require an identifiable member.
    pub fn review_member_id(&self) -> Result<&str, DomainError> {
        self.member_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| DomainError::Forbidden("named_member_required".into()))
    }

    /// Proposals are attributed to members, not to individual MCP connections.
    pub fn check_independent_review(&self, proposer: &str) -> Result<(), DomainError> {
        let member = self.review_member_id()?;
        if member.trim().eq_ignore_ascii_case(proposer.trim()) {
            return Err(DomainError::Forbidden("self_review_forbidden".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOwnershipRecord {
    pub task_id: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeOwnershipRecord {
    pub node_id: String,
    pub task_id: String,
    pub status: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
}

/// Mirror `service.py::assert_can_manage_task`: admins and unnamed Host tokens
/// may manage any task; named planners may manage unowned tasks or tasks they
/// own/co-plan, and only the owner (or admin/Host token) may change membership
/// (`owner_planner` / `co_planners`).
pub fn check_can_manage_task(
    actor: &PlannerActor,
    owner_planner: Option<&str>,
    co_planners: &[String],
    change_members: bool,
) -> Result<(), DomainError> {
    if !matches!(actor.role.as_str(), "admin" | "planner") {
        return Err(DomainError::Forbidden("planner role required".into()));
    }
    if actor.role == "admin" || actor.member_id.is_none() {
        return Ok(());
    }
    let Some(owner) = owner_planner else {
        // Unowned legacy/host task: any named planner may manage (matches Web UI canManageTask).
        return Ok(());
    };
    let member = actor.member_id.as_deref().unwrap_or_default();
    if member == owner {
        return Ok(());
    }
    if !change_members && co_planners.iter().any(|co| co == member) {
        return Ok(());
    }
    Err(DomainError::Forbidden(if change_members {
        "only the task owner_planner or admin may change task membership".into()
    } else {
        "task belongs to another planner".into()
    }))
}
