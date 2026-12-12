//! Read models shared by the catalogue and live dashboard.
use crate::{DomainError, TaskSummaryRecord};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModuleSolvability {
    pub name: String,
    pub mounted: bool,
    pub signature_index_ready: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MissingPrerequisite {
    pub failure_class: String,
    pub count: i64,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SolvabilityFailureHistory {
    pub total: i64,
    pub by_class: BTreeMap<String, i64>,
    pub latest_failure_class: Option<String>,
    pub latest_failure_id: Option<i64>,
    pub same_cause_failure_count: i64,
    pub known_missing_prerequisites: Vec<MissingPrerequisite>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskSolvability {
    pub ready: bool,
    pub open_nodes: i64,
    pub ready_open_nodes: i64,
    pub dependencies_ready: bool,
    pub environment_ready: bool,
    pub signature_index_ready: bool,
    #[serde(default)]
    pub signature_index_revision: Option<String>,
    #[serde(default)]
    pub modules: Vec<ModuleSolvability>,
    #[serde(default)]
    pub missing_modules: Vec<String>,
    #[serde(default)]
    pub missing_signature_indexes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blockers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_history: Option<SolvabilityFailureHistory>,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskCatalogueEntry {
    #[serde(flatten)]
    pub task: TaskSummaryRecord,
    pub catalogue_paused: bool,
    pub solvability: TaskSolvability,
    pub solvability_tags: Vec<String>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct TaskQuery {
    pub ready_only: bool,
    pub managed_only: bool,
}

impl TaskQuery {
    pub fn parse<'a>(
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, DomainError> {
        let mut result = Self::default();
        let mut seen = HashSet::new();
        for (key, raw) in pairs {
            let flag = match key {
                "ready_only" => &mut result.ready_only,
                "managed_only" => &mut result.managed_only,
                _ => {
                    return Err(DomainError::BadRequest(
                        "invalid task catalogue query".into(),
                    ))
                }
            };
            if !seen.insert(key)
                || !(raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false"))
            {
                return Err(DomainError::BadRequest(format!(
                    "{key} must be true or false"
                )));
            }
            *flag = raw.eq_ignore_ascii_case("true");
        }
        Ok(result)
    }
}

/// Retired `db.NOTE_KINDS`, verbatim.
pub const NOTE_KINDS: [&str; 5] = [
    "mathlib_tip",
    "proof_idea",
    "blocker",
    "question",
    "planner_broadcast",
];

/// Query of `GET /api/tasks/<id>/notes`, with the retired `service.list_notes`
/// bounds: `limit` 1..=50 (default 20), non-negative `since_id`, known `kind`,
/// optional `node_id` scope filter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskNoteQuery {
    pub limit: i64,
    pub since_id: Option<i64>,
    pub kind: Option<String>,
    pub node_id: Option<String>,
}

impl TaskNoteQuery {
    pub fn parse<'a>(
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, DomainError> {
        let mut result = Self {
            limit: 20,
            ..Self::default()
        };
        let mut seen = HashSet::new();
        for (key, raw) in pairs {
            if !seen.insert(key) {
                return Err(DomainError::BadRequest("invalid notes query".into()));
            }
            match key {
                "limit" => {
                    result.limit = raw.parse().map_err(|_| {
                        DomainError::BadRequest("limit must be an integer from 1 to 50".into())
                    })?;
                }
                "since_id" => {
                    let value: i64 = raw.parse().map_err(|_| {
                        DomainError::BadRequest("since_id must be a non-negative integer".into())
                    })?;
                    if value < 0 {
                        return Err(DomainError::BadRequest(
                            "since_id must be a non-negative integer".into(),
                        ));
                    }
                    result.since_id = Some(value);
                }
                "kind" => {
                    if !NOTE_KINDS.contains(&raw) {
                        return Err(DomainError::BadRequest("unknown note kind".into()));
                    }
                    result.kind = Some(raw.to_string());
                }
                "node_id" => result.node_id = Some(raw.to_string()),
                _ => return Err(DomainError::BadRequest("invalid notes query".into())),
            }
        }
        if !(1..=50).contains(&result.limit) {
            return Err(DomainError::BadRequest(
                "limit must be an integer from 1 to 50".into(),
            ));
        }
        Ok(result)
    }
}
