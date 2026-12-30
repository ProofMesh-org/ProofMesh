//! Phase 4 Slice 2 services for PG 16 `runtime_settings` (#336) and Planner write operations.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits.

use pm_data::{DataError, PlannerWriteRepository, RuntimeSettingsRepository, TaskRepository};
use pm_domain::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod credits;
mod decomposition;
mod nodes;
mod proposals;
mod release;
mod tasks;

pub use credits::task_credits;
pub use release::expected_release_epoch;

// ---------------------------------------------------------------------------
// 1. Operator settings service (`runtime_settings`)
// ---------------------------------------------------------------------------

/// Operator controls in `runtime_settings`.
const PLANNER_CAN_CREATE_TASKS: &str = "planner_can_create_tasks";

pub struct AdminSettingsService<R> {
    repo: R,
    startup: bool,
}

impl<R: RuntimeSettingsRepository> AdminSettingsService<R> {
    pub fn new(repo: R, planner_can_create_tasks: bool) -> Self {
        Self {
            repo,
            startup: planner_can_create_tasks,
        }
    }

    pub async fn planner_permission(&self) -> Result<AdminSetting, DomainError> {
        planner_permission(&self.repo, self.startup).await
    }

    pub async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError> {
        Ok(BTreeMap::from([(
            PLANNER_CAN_CREATE_TASKS.into(),
            self.planner_permission().await?,
        )]))
    }

    pub async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &serde_json::Value,
    ) -> Result<AdminSetting, DomainError> {
        if name != PLANNER_CAN_CREATE_TASKS || expected < 0 {
            return Err(DomainError::BadRequest(
                "unknown operator setting or invalid version".into(),
            ));
        }
        let override_value: Option<bool> = match value {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Null => None,
            _ => {
                return Err(DomainError::BadRequest(
                    "planner_can_create_tasks requires a boolean".into(),
                ))
            }
        };
        if override_value.is_none() {
            let current = self.planner_permission().await?;
            if current.version == expected && !current.overridden {
                return Ok(current);
            }
        }
        // A JSON null restores the process startup value while retaining the CAS generation.
        let record = self
            .repo
            .save_runtime_setting_cas(name, expected, &value.to_string())
            .await
            .map_err(DataError::into_domain)?;
        Ok(AdminSetting {
            value: override_value.unwrap_or(self.startup),
            startup: self.startup,
            overridden: override_value.is_some(),
            version: record.version,
        })
    }
}

async fn planner_permission<R: RuntimeSettingsRepository>(
    repo: &R,
    startup: bool,
) -> Result<AdminSetting, DomainError> {
    let row = repo
        .read_runtime_setting(PLANNER_CAN_CREATE_TASKS)
        .await
        .map_err(DataError::into_domain)?;
    let (value, version) = match row {
        Some(row) => (
            serde_json::from_str::<Option<bool>>(&row.value_json).map_err(|_| {
                DomainError::Internal("invalid stored planner_can_create_tasks".into())
            })?,
            row.version,
        ),
        None => (None, 0),
    };
    Ok(AdminSetting {
        value: value.unwrap_or(startup),
        startup,
        overridden: value.is_some(),
        version,
    })
}

// ---------------------------------------------------------------------------
// 2. Planner write service (service.py Planner control-plane mutations)
// ---------------------------------------------------------------------------

/// Generate a CSPRNG-backed entity identifier (`"{prefix}_{32-hex}"`) matching
/// Python `f"{prefix}_{uuid.uuid4().hex}"`.
pub fn generate_entity_id(prefix: &str) -> Result<String, DomainError> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| DomainError::Internal(format!("random id generation failed: {e}")))?;
    Ok(format!("{prefix}_{}", hex::encode(bytes)))
}

#[derive(Clone)]
pub struct PlannerWriteService<R> {
    repo: R,
    planner_can_create_tasks: bool,
    external_verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
}

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            planner_can_create_tasks: true,
            external_verifier: None,
        }
    }

    pub fn with_planner_can_create_tasks(mut self, allowed: bool) -> Self {
        self.planner_can_create_tasks = allowed;
        self
    }

    pub async fn task_credits(&self, task_id: &str) -> Result<Value, DomainError>
    where
        R: TaskRepository,
    {
        task_credits(&self.repo, task_id).await
    }

    pub fn with_external_verifier(
        mut self,
        verifier: Arc<dyn crate::verifier::ExternalVerifierRuntime>,
    ) -> Self {
        self.external_verifier = Some(verifier);
        self
    }

    pub fn with_external_verifier_opt(
        mut self,
        verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
    ) -> Self {
        self.external_verifier = verifier;
        self
    }
}

#[cfg(test)]
mod tests;
