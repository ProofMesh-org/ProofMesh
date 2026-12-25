//! Consolidated checkpoint, archive, and outbox-consumer environment parsing (`C-050`).

use std::path::PathBuf;

use pm_domain::checkpoint::{
    CHECKPOINT_ENABLED_ENV, CHECKPOINT_PATH_ENV, CHECKPOINT_SLOW_MS_ENV,
    DEFAULT_CHECKPOINT_SLOW_MS,
};

/// Normalized observability and local archive configuration parsed from env.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ObservabilityConfig {
    pub checkpoint_enabled: bool,
    pub checkpoint_path: Option<PathBuf>,
    pub checkpoint_slow_ms: f64,
    pub archive_dir: Option<PathBuf>,
    pub archive_budget_bytes: Option<u64>,
    pub event_consumer_enabled: bool,
}

fn nonempty(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl ObservabilityConfig {
    pub(crate) fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let checkpoint_enabled = lookup(CHECKPOINT_ENABLED_ENV)
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let checkpoint_path = nonempty(&lookup, CHECKPOINT_PATH_ENV).map(PathBuf::from);
        let checkpoint_slow_ms = lookup(CHECKPOINT_SLOW_MS_ENV)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_CHECKPOINT_SLOW_MS);
        let archive_dir = nonempty(&lookup, "PROOFMESH_ARCHIVE_DIR").map(PathBuf::from);
        let archive_budget_bytes = match nonempty(&lookup, "PROOFMESH_ARCHIVE_BUDGET_BYTES") {
            Some(raw) => Some(raw.parse::<u64>().map_err(|error| {
                format!("invalid PROOFMESH_ARCHIVE_BUDGET_BYTES {raw:?}: {error}")
            })?),
            None => None,
        };
        let event_consumer_enabled = match lookup("PROOFMESH_EVENT_CONSUMER") {
            None => false,
            Some(raw) => match raw.trim() {
                "" | "0" => false,
                "1" => {
                    if archive_dir.is_none() {
                        return Err("event consumer requires PROOFMESH_ARCHIVE_DIR".into());
                    }
                    true
                }
                _ => return Err("PROOFMESH_EVENT_CONSUMER must be 0 or 1".into()),
            },
        };
        Ok(Self {
            checkpoint_enabled,
            checkpoint_path,
            checkpoint_slow_ms,
            archive_dir,
            archive_budget_bytes,
            event_consumer_enabled,
        })
    }
}
