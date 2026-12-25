//! Phase 4 Slice 2 domain models and contract validators for PG 16 `runtime_settings`
//! and Planner control-plane write operations.
//!
//! Strictly I/O-free and framework-free; every rule mirrors `proofmesh/goldbach_policy.py`
//! (#336) and `proofmesh/service.py`.

use crate::DomainError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const CATALOGUE_PAUSE_TAG: &str = "goldbach:catalogue-paused";

/// Task-scoped viewer for the certificate queue read
/// (`GET /api/tasks/<id>/certificate`, #416 A), mirroring the retired
/// `certificates.py::_task` authorization: only `admin`/`planner` primary
/// roles pass, and a named planner must own or co-plan the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateViewer {
    /// True when the primary role may read certificates at all.
    pub role_allowed: bool,
    /// True for the `admin` primary role: the membership check is skipped.
    pub is_admin: bool,
    /// Named planner identity for the owner/co-planner membership check.
    pub member_id: Option<String>,
}

/// Gateway catalogue keyed by the Host task ID.
pub type GoldbachCatalogue = BTreeMap<String, GoldbachCatalogueEntry>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GoldbachCatalogueEntry {
    pub root: String,
    pub dispatch_enabled: bool,
    pub priority: i32,
    pub catalogue_paused: bool,
    pub tags: Vec<String>,
}

impl GoldbachCatalogueEntry {
    pub fn from_task(
        root: String,
        dispatch_enabled: bool,
        priority: i32,
        mut tags: Vec<String>,
    ) -> Self {
        let catalogue_paused = tags.iter().any(|tag| tag == CATALOGUE_PAUSE_TAG);
        tags.retain(|tag| tag != CATALOGUE_PAUSE_TAG);
        Self {
            root,
            dispatch_enabled,
            priority,
            catalogue_paused,
            tags,
        }
    }
}

pub const DISPATCH_PAUSE_CATEGORIES: &[&str] = &[
    "MANUAL",
    "HARD_WALL",
    "DUPLICATE_LEMMA",
    "COMPUTE_WALL",
    "MISSING_IMPORT",
];

pub const NODE_DIFFICULTIES: &[&str] = &["hard", "normal", "chore"];
pub const MODEL_TIERS: &[&str] = &["S", "A", "B", "C"];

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldbachPolicyValue {
    pub enabled: bool,
    pub focus_limit: i32,
    pub mode: String,
    pub task_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldbachPolicySnapshot {
    pub editable: bool,
    pub version: i64,
    pub pool_version: i64,
    pub registered: bool,
    pub candidates: Vec<String>,
    pub default: GoldbachPolicyValue,
    pub value: GoldbachPolicyValue,
    pub overridden: bool,
}

// ---------------------------------------------------------------------------
// Planner identity & task ownership (service.py::assert_can_manage_task)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannerActor {
    pub role: String,
    pub member_id: Option<String>,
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

// ---------------------------------------------------------------------------
// Planner write DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPolicyMetadata {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskInput {
    pub task_id: String,
    pub root_node_id: String,
    pub module_name: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub backend: String,
    pub allowed_imports: Option<Vec<String>>,
    pub shared_prelude: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
    pub catalogue_paused: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskDbParams {
    pub task_id: String,
    pub root_node_id: String,
    pub module_name: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub backend: String,
    pub allowed_imports: Vec<String>,
    pub shared_prelude: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTaskPolicyInput {
    pub task_id: String,
    pub priority: Option<i32>,
    pub tags: Option<Vec<String>>,
    pub expected_tags: Option<Vec<String>>,
    pub catalogue_paused: Option<bool>,
    pub co_planners: Option<Vec<String>>,
    pub dispatch_enabled: Option<bool>,
    /// `None` = unchanged, `Some(None)` = clear owner, `Some(Some(id))` = set owner.
    pub owner_planner: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTaskPolicyDbParams {
    pub actor: PlannerActor,
    pub task_id: String,
    pub priority: Option<i32>,
    pub tags: Option<Vec<String>>,
    pub expected_tags: Option<Vec<String>>,
    pub catalogue_paused: Option<bool>,
    pub co_planners: Option<Vec<String>>,
    pub dispatch_enabled: Option<bool>,
    pub owner_planner: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeGuidanceResult {
    pub node_id: String,
    pub planner_guidance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingInput {
    pub node_id: String,
    pub difficulty: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(t))` = set tier.
    pub min_tier: Option<Option<String>>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(t))` = set tier.
    pub preferred_tier: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingDbParams {
    pub actor: PlannerActor,
    pub node_id: String,
    pub difficulty: Option<String>,
    pub min_tier: Option<Option<String>>,
    pub preferred_tier: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeRoutingResult {
    pub node_id: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeDispatchInput {
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub reason: String,
    pub category: String,
    pub force_release: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetNodeDispatchDbParams {
    pub actor: PlannerActor,
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub reason: String,
    pub category: String,
    pub force_release: bool,
    pub actor_label: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeDispatchResult {
    pub node_ids: Vec<String>,
    pub paused: bool,
    pub force_released: bool,
    pub released_node_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForceReleaseNodeResult {
    pub node_id: String,
    pub status: String,
    pub released: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveFailureAggregateResult {
    pub aggregate_id: i64,
    pub status: String,
    pub reason: String,
    pub resumed_node_ids: Vec<String>,
    pub skipped_manual_pause_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectReplanProposalInput {
    pub proposal_id: String,
    pub review_note: String,
    pub small_case: String,
    pub counterexample: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RejectReplanProposalResult {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub status: String,
    pub reviewed_by: String,
    pub review_note: String,
    pub reviewed_at: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplanPreflightRequest {
    pub target_node_id: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub children: Vec<crate::ChildNodeSpec>,
    pub reject_verified_target: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposeReplanRequest {
    pub proposal_id: String,
    pub target_node_id: String,
    pub proposer_member: String,
    pub proposer_model_id: String,
    pub proposer_model_family: String,
    pub proposer_harness: String,
    pub proposer_tier: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub child_specs: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub rationale: String,
    pub expected_version: i32,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyReplanDecompositionRequest {
    pub target_node_id: String,
    pub expected_version: Option<i32>,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub children: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub parent_imports: Vec<String>,
    pub proposal_id: Option<String>,
    pub reviewer: Option<String>,
    pub review_note: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplanProposalDetail {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub proposer_member: String,
    pub proposer_model_id: String,
    pub proposer_model_family: String,
    pub proposer_harness: String,
    pub proposer_tier: String,
    pub status: String,
    pub keep_children: Vec<String>,
    pub shared_child_ids: Vec<String>,
    pub child_specs: Vec<crate::ChildNodeSpec>,
    pub glue_proof: String,
    pub glue_helpers: String,
    pub rationale: String,
    pub target_version: i32,
    pub reviewed_by: Option<String>,
    pub review_note: String,
    pub created_at: f64,
    pub reviewed_at: Option<f64>,
}

// ---------------------------------------------------------------------------
// Pure validators (MSRV 1.80 compatible)
// ---------------------------------------------------------------------------

pub fn validate_task_priority(priority: i32) -> Result<i32, DomainError> {
    if !(1..=100).contains(&priority) {
        return Err(DomainError::BadRequest(
            "priority must be an integer from 1 to 100".into(),
        ));
    }
    Ok(priority)
}

pub fn validate_node_difficulty(difficulty: &str) -> Result<String, DomainError> {
    if !NODE_DIFFICULTIES.contains(&difficulty) {
        return Err(DomainError::BadRequest("invalid difficulty".into()));
    }
    Ok(difficulty.to_string())
}

pub fn validate_model_tier(field: &str, tier: Option<&str>) -> Result<Option<String>, DomainError> {
    match tier {
        None | Some("") => Ok(None),
        Some(t) if MODEL_TIERS.contains(&t) => Ok(Some(t.to_string())),
        Some(_) => Err(DomainError::BadRequest(format!("invalid {field}"))),
    }
}

pub fn validate_pause_category(category: &str) -> Result<String, DomainError> {
    if !DISPATCH_PAUSE_CATEGORIES.contains(&category) {
        return Err(DomainError::BadRequest("unknown pause category".into()));
    }
    Ok(category.to_string())
}

/// Validate a Lean import module name (`Mathlib`, `Conjectures.Area.Name`, etc.).
pub fn validate_import_module(name: &str) -> Result<String, DomainError> {
    let parts: Vec<&str> = name.split('.').collect();
    let valid = !parts.is_empty()
        && name.len() <= 256
        && parts.iter().all(|seg| {
            let b = seg.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphabetic()
                && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        });
    if !valid {
        return Err(DomainError::BadRequest(format!(
            "invalid Lean module import: {name}"
        )));
    }
    Ok(name.to_string())
}

/// Validate supported verifier backend (`lean` or `mock`).
pub fn validate_task_backend(backend: &str) -> Result<String, DomainError> {
    let normalized = if backend.is_empty() { "lean" } else { backend };
    if !matches!(normalized, "lean" | "mock") {
        return Err(DomainError::BadRequest(format!(
            "unsupported backend: {normalized}"
        )));
    }
    Ok(normalized.to_string())
}

/// Validate a ProofMesh Lean module name (`Conjectures.Area.Name`).
pub fn validate_module_name(name: &str) -> Result<String, DomainError> {
    let parts: Vec<&str> = name.split('.').collect();
    let valid = parts.len() >= 2
        && parts.iter().all(|seg| {
            let b = seg.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphabetic()
                && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        });
    if !valid {
        return Err(DomainError::BadRequest(
            "expected Conjectures.Area.Name".into(),
        ));
    }
    Ok(name.to_string())
}

/// Validate an ASCII member/planner identifier (`1..=32` chars).
pub fn validate_planner_member_id(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    let valid = !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    if !valid {
        return Err(DomainError::BadRequest(
            "invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)"
                .into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validate a node/task identifier (non-empty ASCII `1..=128` chars, no whitespace/control).
pub fn validate_entity_id(field: &str, raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    let valid = !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':'));
    if !valid {
        return Err(DomainError::BadRequest(format!("invalid {field}")));
    }
    Ok(trimmed.to_string())
}

/// Strip Cc control characters (keeping newlines/tabs) plus invisible bidi/zero-width/tag format characters (#410).
pub fn clean_planner_text(value: &str) -> String {
    value
        .chars()
        .filter(|&c| {
            c == '\n' || c == '\t' || !c.is_control() && !crate::is_unsafe_invisible_char(c)
        })
        .collect()
}

/// Validate Goldbach gap task ID (`L-<slug>`), matching `GOLDBACH_GAP_ID` in `service.py`.
pub fn is_goldbach_gap_id(task_id: &str) -> bool {
    let Some(rest) = task_id.strip_prefix("L-") else {
        return false;
    };
    !rest.is_empty()
        && rest.split('-').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Deduplicate and normalize task tags, applying optional planner/admin `catalogue_paused`.
pub fn compute_updated_task_tags(
    actor_role: &str,
    task_id: &str,
    current_tags: &[String],
    new_tags: Option<&[String]>,
    catalogue_paused: Option<bool>,
) -> Result<Vec<String>, DomainError> {
    let mut paused = current_tags.iter().any(|t| t == CATALOGUE_PAUSE_TAG);
    if let Some(flag) = catalogue_paused {
        if !matches!(actor_role, "planner" | "admin") {
            return Err(DomainError::Forbidden(
                "catalogue policy requires a planner or admin".into(),
            ));
        }
        if !is_goldbach_gap_id(task_id) {
            return Err(DomainError::BadRequest(
                "catalogue_paused only applies to Goldbach gap tasks".into(),
            ));
        }
        paused = flag;
    }
    let source = new_tags.unwrap_or(current_tags);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in source {
        let tag = raw.trim();
        if tag.is_empty() || tag == CATALOGUE_PAUSE_TAG {
            continue;
        }
        if tag.len() > 64 {
            return Err(DomainError::BadRequest(
                "invalid tag (maximum 64 bytes)".into(),
            ));
        }
        if seen.insert(tag.to_string()) {
            out.push(tag.to_string());
        }
    }
    if out.len() > 16 {
        return Err(DomainError::BadRequest("at most 16 tags allowed".into()));
    }
    if paused {
        out.push(CATALOGUE_PAUSE_TAG.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_check_matches_assert_can_manage_task() {
        let admin = PlannerActor {
            role: "admin".into(),
            member_id: Some("root".into()),
        };
        assert!(check_can_manage_task(&admin, Some("alice"), &[], false).is_ok());
        assert!(check_can_manage_task(&admin, Some("alice"), &[], true).is_ok());

        let host_token = PlannerActor {
            role: "planner".into(),
            member_id: None,
        };
        assert!(check_can_manage_task(&host_token, Some("alice"), &[], false).is_ok());
        assert!(check_can_manage_task(&host_token, Some("alice"), &[], true).is_ok());

        let owner = PlannerActor {
            role: "planner".into(),
            member_id: Some("alice".into()),
        };
        assert!(check_can_manage_task(&owner, Some("alice"), &["bob".into()], false).is_ok());
        assert!(check_can_manage_task(&owner, Some("alice"), &["bob".into()], true).is_ok());

        let co = PlannerActor {
            role: "planner".into(),
            member_id: Some("bob".into()),
        };
        assert!(check_can_manage_task(&co, Some("alice"), &["bob".into()], false).is_ok());
        assert!(matches!(
            check_can_manage_task(&co, Some("alice"), &["bob".into()], true),
            Err(DomainError::Forbidden(_))
        ));

        let other_planner = PlannerActor {
            role: "planner".into(),
            member_id: Some("eve".into()),
        };
        assert!(matches!(
            check_can_manage_task(&other_planner, Some("alice"), &["bob".into()], false),
            Err(DomainError::Forbidden(_))
        ));
        assert!(matches!(
            check_can_manage_task(&other_planner, Some("alice"), &["bob".into()], true),
            Err(DomainError::Forbidden(_))
        ));
        assert!(check_can_manage_task(&other_planner, None, &[], false).is_ok());
        assert!(check_can_manage_task(&other_planner, None, &[], true).is_ok());

        let prover = PlannerActor {
            role: "prover".into(),
            member_id: Some("charlie".into()),
        };
        assert!(matches!(
            check_can_manage_task(&prover, Some("alice"), &["bob".into()], false),
            Err(DomainError::Forbidden(_))
        ));
    }

    #[test]
    fn routing_and_tag_validators_match_service_py() {
        assert_eq!(validate_node_difficulty("hard").unwrap(), "hard");
        assert!(validate_node_difficulty("extreme").is_err());
        assert_eq!(
            validate_model_tier("min_tier", Some("A")).unwrap(),
            Some("A".into())
        );
        assert_eq!(validate_model_tier("min_tier", Some("")).unwrap(), None);
        assert!(validate_model_tier("min_tier", Some("U")).is_err());

        assert!(is_goldbach_gap_id("L-goldbach-gap-1"));
        assert!(!is_goldbach_gap_id("task_123"));

        let tags = compute_updated_task_tags(
            "admin",
            "L-goldbach-1",
            &[],
            Some(&["number-theory".into()]),
            Some(true),
        )
        .unwrap();
        assert_eq!(tags, vec!["number-theory", CATALOGUE_PAUSE_TAG]);
    }
}
