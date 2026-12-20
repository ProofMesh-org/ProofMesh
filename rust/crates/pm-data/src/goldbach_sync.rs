//! Read-only Goldbach sync-health repository backing `GET /api/goldbach/sync-health`.
//!
//! Writes belong to the standalone `ProofMesh-Adapter-Goldbach` service (#1017).
//! This module reads the persisted `goldbach_sync_health` and
//! `goldbach_auto_import_state` snapshots from `runtime_settings` and enriches
//! them with rolling 24-hour local `task_notes` counters without contacting any
//! upstream service.

use crate::{DataError, RuntimeSettingsRepository};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// `runtime_settings` key holding the health snapshot document.
pub const HEALTH_KEY: &str = "goldbach_sync_health";
/// `runtime_settings` key holding the optional auto-import status document.
pub const AUTO_IMPORT_STATE_KEY: &str = "goldbach_auto_import_state";
/// Snapshot document version; a future writer's version is rejected, not merged.
pub const SNAPSHOT_VERSION: u8 = 1;
/// "Today" counters use a rolling 24h window (no timezone assumption).
pub const DAY_SECONDS: f64 = 86_400.;

/// One discovered gap that is open upstream but absent locally.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredGap {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_sha256: Option<String>,
    pub stage: String,
    pub first_seen_at: f64,
    pub last_seen_at: f64,
}

/// Persisted health snapshot document (also the wire shape of the read route).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncHealthSnapshot {
    pub schema_version: u8,
    /// Unix seconds of the last successful scan; 0 before the first success.
    pub scanned_at: f64,
    /// Unix seconds of the last scan attempt (success or failure).
    pub last_attempt_at: f64,
    /// Upstream catalogue revision reported by the CLI, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogue_revision: Option<String>,
    /// Open (not proved) gaps in the last successful catalogue.
    pub open_gaps: u64,
    /// Catalogue gaps (any state) that exist locally.
    pub imported_gaps: u64,
    /// Open upstream gaps with no local task.
    pub missing_total: u64,
    /// Discovered gaps matching the staging allow-list.
    pub candidates: u64,
    /// Gap ids skipped as malformed during the last parse.
    pub invalid_skipped: u64,
    /// True when `missing_total` exceeds the persisted item cap.
    pub truncated: bool,
    pub missing_items: Vec<DiscoveredGap>,
    /// Last failure detail; null after a successful scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Longest outstanding rate-limit deadline, 0 when clear.
    pub retry_after: f64,
    /// Shared cadence timestamp written by the external sync loop.
    #[serde(default)]
    pub next_scan_at: f64,
}

impl SyncHealthSnapshot {
    /// Parse a stored document. Unknown versions and malformed shapes are
    /// rejected so a future writer cannot be silently downgraded.
    pub fn read(raw: &Value) -> Option<Self> {
        if raw.get("schema_version").and_then(Value::as_u64)? != SNAPSHOT_VERSION as u64 {
            return None;
        }
        serde_json::from_value(raw.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    /// Empty document for a Host that has never received a sync snapshot.
    pub fn empty() -> Self {
        Self {
            schema_version: SNAPSHOT_VERSION,
            scanned_at: 0.,
            last_attempt_at: 0.,
            catalogue_revision: None,
            open_gaps: 0,
            imported_gaps: 0,
            missing_total: 0,
            candidates: 0,
            invalid_skipped: 0,
            truncated: false,
            missing_items: Vec::new(),
            last_error: None,
            retry_after: 0.,
            next_scan_at: 0.,
        }
    }
}

async fn load_snapshot_doc(
    repo: &impl RuntimeSettingsRepository,
) -> Result<SyncHealthSnapshot, DataError> {
    let Some(row) = repo.read_runtime_setting(HEALTH_KEY).await? else {
        return Ok(SyncHealthSnapshot::empty());
    };
    let value: Value = serde_json::from_str(&row.value_json)
        .map_err(|_| DataError::Decode("invalid sync health document".into()))?;
    SyncHealthSnapshot::read(&value)
        .ok_or_else(|| DataError::Decode("unknown sync health version".into()))
}

/// Read-side repository boundary for `GET /api/goldbach/sync-health`. The
/// snapshot is written by the standalone Goldbach adapter; this method only
/// reads it and adds rolling-window local counters. It never contacts upstream.
#[async_trait]
pub trait GoldbachSyncHealthRepository: Send + Sync {
    async fn goldbach_sync_health(&self, now: f64) -> Result<Value, DataError>;
}

#[async_trait]
impl GoldbachSyncHealthRepository for crate::repo::PgRepositories {
    async fn goldbach_sync_health(&self, now: f64) -> Result<Value, DataError> {
        if !now.is_finite() || now < 0. {
            return Err(DataError::Query("invalid health time".into()));
        }
        let snapshot = load_snapshot_doc(self).await?;
        let mut tx = self.pool.begin_read_only().await?;
        let (created, paused): (i64, i64) = sqlx::query_as(
            "SELECT
               (SELECT count(*) FROM task_notes WHERE kind='goldbach_created' AND created_at>$1),
               (SELECT count(*) FROM task_notes WHERE kind='goldbach_grace_period' AND created_at>$1)",
        )
        .bind(now - DAY_SECONDS)
        .fetch_one(&mut *tx)
        .await?;
        let auto_state: Option<String> =
            sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
                .bind(AUTO_IMPORT_STATE_KEY)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let mut payload = snapshot.to_value();
        payload["created_last_24h"] = json!(created);
        payload["paused_last_24h"] = json!(paused);
        payload["scanned_age_seconds"] = json!((if snapshot.scanned_at > 0. {
            now - snapshot.scanned_at
        } else {
            -1.
        })
        .max(-1.));
        // Explicit sync-lag minutes and catalogue coverage. Unknown values stay
        // null rather than zero so a stopped adapter is never reported as 0 lag.
        payload["sync_lag_minutes"] = if snapshot.scanned_at > 0. {
            json!(((now - snapshot.scanned_at).max(0.)) / 60.)
        } else {
            Value::Null
        };
        payload["coverage_ratio"] = if snapshot.open_gaps > 0 {
            json!(snapshot.imported_gaps as f64 / snapshot.open_gaps as f64)
        } else {
            Value::Null
        };
        payload["auto_import"] = auto_state
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrip_rejects_unknown_version() {
        let snapshot = SyncHealthSnapshot::empty();
        let value = snapshot.to_value();
        let mut legacy = value.clone();
        legacy.as_object_mut().unwrap().remove("next_scan_at");
        assert_eq!(SyncHealthSnapshot::read(&legacy), Some(snapshot.clone()));
        assert_eq!(SyncHealthSnapshot::read(&value), Some(snapshot));
        assert!(SyncHealthSnapshot::read(&json!({"schema_version": 2})).is_none());
        assert!(SyncHealthSnapshot::read(&json!({})).is_none());
    }
}
