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
