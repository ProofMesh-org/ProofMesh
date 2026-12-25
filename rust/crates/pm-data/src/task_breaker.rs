//! #726 slice 3: task breaker for poison tasks and the catalogue-paused
//! population view.
//!
//! Two concerns, one pass:
//! - **Breaker**: per-task `STATEMENT_FALSE` failure counts from
//!   `negative_cache` (joined through `nodes`, which carries no task-side
//!   timestamp or failure column of its own) plus the active lease backlog.
//!   Only the current version of non-pruned nodes counts. A resume starts a
//!   new window of evidence, independent of snapshot retention and cache eviction.
//!   A task at or past the false-count threshold (default 10, the issue
//!   口径) trips; `LOCAL_STUCK` is a secondary signal recorded but never
//!   trips alone. Alerting dedupes against the snapshot's trip state: a
//!   tripped task alerts once, then only when its false count grows.
//! - **Paused population**: `ACTIVE` tasks carrying the catalogue pause tag
//!   versus the truly running population, computed live so the read route
//!   answers even while the breaker loop is switched off.
//!
//! The optional auto-pause action reuses the domain tag normalization
//! (`compute_updated_task_tags` / `is_goldbach_gap_id`) so only Goldbach gap
//! tasks ever receive the pause tag; it is idempotent and never removes a
//! tag — resuming a paused task stays a manual planner action. Issue #642
//! red line respected: failure counts are alert/trip signals, never
//! attribution or patrol input.

use crate::DataError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const SNAPSHOT_KEY: &str = "task_breaker_snapshot";
pub const ENABLED_KEY: &str = "task_breaker_enabled";
pub const AUTO_PAUSE_KEY: &str = "task_breaker_auto_pause";
pub const FALSE_THRESHOLD_KEY: &str = "task_breaker_false_threshold";
pub const LEASE_THRESHOLD_KEY: &str = "task_breaker_lease_threshold";
pub const DEFAULT_FALSE_THRESHOLD: i64 = 10;
pub const DEFAULT_LEASE_THRESHOLD: i64 = 5;
pub const FALSE_CLASS: &str = "STATEMENT_FALSE";
pub const STUCK_CLASS: &str = "LOCAL_STUCK";
const SNAPSHOT_SCHEMA_VERSION: u64 = 1;
const EVIDENCE_PREFIX: &str = "task_breaker_evidence:";

/// Per-task facts one pass aggregates: failure classes from `negative_cache`
/// (via `nodes.task_id`) plus currently active leases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskFailureFacts {
    pub task_id: String,
    pub false_count: i64,
    pub stuck_count: i64,
    pub active_leases: i64,
    #[serde(default)]
    pub reset_through: i64,
}

/// A tripped task: current facts plus the lease-backlog flag and the human
/// action hint. This module never dispatches or releases anything.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakerRecord {
    pub task_id: String,
    pub false_count: i64,
    pub stuck_count: i64,
    pub active_leases: i64,
    pub lease_backlog: bool,
    /// Operator hint only; resuming or pruning stays a planner decision.
    pub recommended_action: String,
}

/// Snapshot-owned dedup memory for one tripped task. `tripped_at` stays the
/// first trip; `false_count_at_trip` tracks the count at the last alert so
/// only further growth re-alerts; `paused_by_breaker` is sticky once the
/// auto-pause action tagged the task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripState {
    pub tripped_at: f64,
    pub false_count_at_trip: i64,
    pub paused_by_breaker: bool,
    /// Negative-cache ID through which the planner acknowledged failures.
    #[serde(default)]
    pub reset_through: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakerSnapshot {
    pub schema_version: u64,
    pub scanned_at: f64,
    pub false_threshold: i64,
    pub lease_threshold: i64,
    /// Tripped tasks with their current facts (sorted by task id).
    pub records: Vec<BreakerRecord>,
    /// task_id -> dedup state; carried across passes, dropped when the task
    /// stops tripping.
    pub trip_state: BTreeMap<String, TripState>,
}

impl BreakerSnapshot {
    pub fn empty() -> Self {
        Self {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            scanned_at: 0.,
            false_threshold: DEFAULT_FALSE_THRESHOLD,
            lease_threshold: DEFAULT_LEASE_THRESHOLD,
            records: Vec::new(),
            trip_state: BTreeMap::new(),
        }
    }

    pub fn read(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).ok().unwrap_or(Value::Null)
    }
}

/// What one pass produced: the persisted snapshot, the tasks that newly
/// alerted, and the tasks the auto-pause action just tagged.
#[derive(Debug)]
pub struct BreakerPassOutcome {
    pub snapshot: BreakerSnapshot,
    pub alerts: Vec<String>,
    pub paused_now: Vec<String>,
}

/// Pure trip gate: a task trips once its current `STATEMENT_FALSE` count
/// reaches the threshold. `LOCAL_STUCK` never trips alone (secondary signal).
pub fn facts_trip(facts: &TaskFailureFacts, false_threshold: i64) -> bool {
    facts.false_count >= false_threshold
}

/// Alert on a fresh trip or on a growing count in the same evidence window.
pub fn should_alert(previous: Option<&TripState>, facts: &TaskFailureFacts) -> bool {
    match previous {
        None => true,
        Some(prev) => {
            facts.reset_through != prev.reset_through
                || facts.false_count > prev.false_count_at_trip
        }
    }
}

/// Deduplicate only within a single evidence window. A resume and a fresh
/// trip can both occur between ticks, even with an unchanged cache count.
pub fn advance_trip_state(
    previous: &BTreeMap<String, TripState>,
    tripped: &[TaskFailureFacts],
    now: f64,
) -> BTreeMap<String, TripState> {
    tripped
        .iter()
        .map(|facts| {
            let prior = previous
                .get(&facts.task_id)
                .filter(|entry| entry.reset_through == facts.reset_through);
            let state = TripState {
                tripped_at: prior.map_or(now, |entry| entry.tripped_at),
                false_count_at_trip: facts.false_count,
                paused_by_breaker: prior.is_some_and(|entry| entry.paused_by_breaker),
                reset_through: facts.reset_through,
            };
            (facts.task_id.clone(), state)
        })
        .collect()
}

fn breaker_record(facts: &TaskFailureFacts, lease_threshold: i64) -> BreakerRecord {
    BreakerRecord {
        task_id: facts.task_id.clone(),
        false_count: facts.false_count,
        stuck_count: facts.stuck_count,
        active_leases: facts.active_leases,
        lease_backlog: facts.active_leases >= lease_threshold,
        recommended_action: "planner-audit".to_string(),
    }
}

/// Parse a switch document (`{"enabled": true}`); missing or malformed stays
/// off. Mirrors the reflux slice's switch convention.
pub fn parse_breaker_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

async fn read_switch(pool: &crate::PgPoolHandle, key: &str) -> Result<Option<String>, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(key)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row)
}

pub async fn task_breaker_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    Ok(read_switch(pool, ENABLED_KEY)
        .await?
        .as_deref()
        .map(parse_breaker_switch)
        .unwrap_or(false))
}

pub async fn auto_pause_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    Ok(read_switch(pool, AUTO_PAUSE_KEY)
        .await?
        .as_deref()
        .map(parse_breaker_switch)
        .unwrap_or(false))
}

async fn read_count_setting(
    pool: &crate::PgPoolHandle,
    key: &str,
    default: i64,
) -> Result<i64, DataError> {
    let row = read_switch(pool, key).await?;
    Ok(row
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|doc| doc.get("count").and_then(Value::as_i64))
        .filter(|v| *v >= 1)
        .unwrap_or(default))
}

/// Operator-configurable false-count trip threshold; malformed or absent
/// stays default (10, the issue 口径).
pub async fn false_threshold(pool: &crate::PgPoolHandle) -> Result<i64, DataError> {
    read_count_setting(pool, FALSE_THRESHOLD_KEY, DEFAULT_FALSE_THRESHOLD).await
}

/// Operator-configurable active-lease backlog threshold; malformed or absent
/// stays default (5).
pub async fn lease_threshold(pool: &crate::PgPoolHandle) -> Result<i64, DataError> {
    read_count_setting(pool, LEASE_THRESHOLD_KEY, DEFAULT_LEASE_THRESHOLD).await
}

pub async fn load_breaker_snapshot_versioned(
    pool: &crate::PgPoolHandle,
) -> Result<(BreakerSnapshot, i64), DataError> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1")
            .bind(SNAPSHOT_KEY)
            .fetch_optional(pool.pool())
            .await?;
    let Some((raw, version)) = row else {
        return Ok((BreakerSnapshot::empty(), 0));
    };
    let snapshot = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|doc| BreakerSnapshot::read(&doc))
        .unwrap_or_else(BreakerSnapshot::empty);
    Ok((snapshot, version))
}

pub async fn load_breaker_snapshot(
    pool: &crate::PgPoolHandle,
) -> Result<BreakerSnapshot, DataError> {
    Ok(load_breaker_snapshot_versioned(pool).await?.0)
}

/// Persist the breaker snapshot with optimistic CAS on `runtime_settings.version`.
/// Returns `DataError::Conflict` if another replica updated the snapshot first.
pub async fn save_breaker_snapshot_cas(
    pool: &crate::PgPoolHandle,
    expected_version: i64,
    snapshot: &BreakerSnapshot,
) -> Result<i64, DataError> {
    let payload = serde_json::to_string(snapshot)
        .map_err(|_| DataError::Decode("invalid task breaker snapshot".into()))?;
    let mut tx = pool.begin_read_write().await?;
    let changed = if expected_version == 0 {
        sqlx::query(
            "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(SNAPSHOT_KEY)
        .bind(payload)
        .execute(&mut *tx)
        .await?
    } else {
        sqlx::query(
            "UPDATE runtime_settings
             SET value = $2, version = version + 1
             WHERE name = $1 AND version = $3",
        )
        .bind(SNAPSHOT_KEY)
        .bind(payload)
        .bind(expected_version)
        .execute(&mut *tx)
        .await?
    };
    if changed.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "task breaker snapshot changed concurrently".into(),
        ));
    }
    tx.commit().await?;
    Ok(expected_version + 1)
}

pub async fn save_breaker_snapshot(
    pool: &crate::PgPoolHandle,
    snapshot: &BreakerSnapshot,
) -> Result<(), DataError> {
    let payload = serde_json::to_string(snapshot)
        .map_err(|_| DataError::Decode("invalid task breaker snapshot".into()))?;
    let mut tx = pool.begin_read_write().await?;
    sqlx::query(
        "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, version = runtime_settings.version + 1",
    )
    .bind(SNAPSHOT_KEY)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// Keep the fence separate from the periodically replaced alert snapshot.
// A pause records the last observed ID atomically with the tag. While the tag
// remains, show the original trip. Clearing it acknowledges at least that ID,
// even for an older planner which only clears the tag. The planner also
// includes reports that arrived between pause and resume.
async fn save_evidence_window(
    conn: &mut sqlx::PgConnection,
    task_id: &str,
    reset_through: i64,
    paused_through: i64,
) -> Result<(), DataError> {
    sqlx::query(
        "INSERT INTO runtime_settings(name, value, version)
         VALUES ($1, jsonb_build_object('reset_through', $2::bigint, 'paused_through', $3::bigint)::text, 1)
         ON CONFLICT (name) DO UPDATE SET
             value = jsonb_build_object(
                 'reset_through',
                 GREATEST(
                     COALESCE((pm_json_extract_jsonb(runtime_settings.value, '$')->>'reset_through')::bigint, 0),
                     $2::bigint
                 ),
                 'paused_through',
                 GREATEST(
                     COALESCE((pm_json_extract_jsonb(runtime_settings.value, '$')->>'paused_through')::bigint, 0),
                     $3::bigint
                 )
             )::text,
             version = runtime_settings.version + 1",
    )
    .bind(format!("{EVIDENCE_PREFIX}{task_id}"))
    .bind(reset_through)
    .bind(paused_through)
    .execute(conn)
    .await?;
    Ok(())
}

/// Caller holds the task row lock and clears the tag in this transaction.
pub(crate) async fn acknowledge_task_failures(
    conn: &mut sqlx::PgConnection,
    task_id: &str,
) -> Result<(), DataError> {
    let through: i64 = sqlx::query_scalar(
        "SELECT GREATEST(
             (SELECT MAX(nc.id) FROM negative_cache nc JOIN nodes n USING (node_id)
               WHERE n.task_id=$1),
             (SELECT (pm_json_extract_jsonb(value, '$')->>'paused_through')::bigint
                FROM runtime_settings WHERE name=$2),
             0::bigint)",
    )
    .bind(task_id)
    .bind(format!("{EVIDENCE_PREFIX}{task_id}"))
    .fetch_one(&mut *conn)
    .await?;
    save_evidence_window(conn, task_id, through, through).await
}

struct FailureEvidence {
    facts: TaskFailureFacts,
    latest_id: i64,
}

// Use the same projection for the batch scan and the fresh read after
// acquiring FOR UPDATE. Never use a count as an ID: each node retains only
// its last 32 reports. Guard the JSON cast so malformed tags reach the
// strict decoder in the write path instead of aborting the aggregate.
async fn failure_evidence(
    conn: &mut sqlx::PgConnection,
    task_id: Option<&str>,
) -> Result<Vec<FailureEvidence>, DataError> {
    let rows = sqlx::query_as::<_, (String, i64, i64, i64, i64)>(
        "WITH windows AS (
             SELECT t.task_id,
                    CASE WHEN r.name IS NULL THEN 0
                         WHEN COALESCE(pm_json_extract_jsonb(t.tags, '$'), '[]'::jsonb) ? $3
                         THEN COALESCE((pm_json_extract_jsonb(r.value, '$')->>'reset_through')::bigint, 0)
                         ELSE COALESCE((pm_json_extract_jsonb(r.value, '$')->>'paused_through')::bigint, 0) END AS cutoff
               FROM tasks t LEFT JOIN runtime_settings r ON r.name=$4 || t.task_id
              WHERE ($5::text IS NULL OR t.task_id=$5)
         )
         SELECT n.task_id, COUNT(*) FILTER (WHERE nc.failure_class=$1),
                COUNT(*) FILTER (WHERE nc.failure_class=$2), w.cutoff, MAX(nc.id)
           FROM negative_cache nc JOIN nodes n USING (node_id)
           JOIN windows w ON w.task_id=n.task_id
          WHERE n.status <> 'PRUNED' AND nc.version=n.version AND nc.id > w.cutoff
          GROUP BY n.task_id, w.cutoff",
    )
    .bind(FALSE_CLASS)
    .bind(STUCK_CLASS)
    .bind(pm_domain::CATALOGUE_PAUSE_TAG)
    .bind(EVIDENCE_PREFIX)
    .bind(task_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(task_id, false_count, stuck_count, reset_through, latest_id)| FailureEvidence {
                facts: TaskFailureFacts {
                    task_id,
                    false_count,
                    stuck_count,
                    active_leases: 0,
                    reset_through,
                },
                latest_id,
            },
        )
        .collect())
}

fn decode_task_tags(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str(raw)
        .map_err(|error| DataError::Decode(format!("invalid task tags: {error}")))
}

/// Idempotent system pause. Only active Goldbach gaps with enough current
/// evidence are eligible. A stale scan cannot override a concurrent resume.
pub async fn apply_catalogue_pause_tag(
    pool: &crate::PgPoolHandle,
    task_id: &str,
) -> Result<bool, DataError> {
    if !pm_domain::is_goldbach_gap_id(task_id) {
        return Ok(false);
    }
    pause_if_tripped(pool, task_id, false_threshold(pool).await?).await
}

async fn pause_if_tripped(
    pool: &crate::PgPoolHandle,
    task_id: &str,
    threshold: i64,
) -> Result<bool, DataError> {
    let mut tx = pool.begin_read_write().await?;
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT tags FROM tasks WHERE task_id=$1 AND status='ACTIVE' FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let current = decode_task_tags(&raw)?;
    if current
        .iter()
        .any(|tag| tag == pm_domain::CATALOGUE_PAUSE_TAG)
    {
        return Ok(false);
    }
    let Some(evidence) = failure_evidence(&mut tx, Some(task_id)).await?.pop() else {
        return Ok(false);
    };
    if !facts_trip(&evidence.facts, threshold) {
        return Ok(false);
    }
    let updated =
        pm_domain::compute_updated_task_tags("admin", task_id, &current, None, Some(true))
            .map_err(|error| DataError::Query(format!("breaker pause-tag normalize: {error}")))?;
    let payload = serde_json::to_string(&updated)
        .map_err(|error| DataError::Decode(format!("serialize pause tags: {error}")))?;
    sqlx::query("UPDATE tasks SET tags=$1 WHERE task_id=$2")
        .bind(payload)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    save_evidence_window(
        &mut tx,
        task_id,
        evidence.facts.reset_through,
        evidence.latest_id,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// One breaker pass: aggregate per-task failure counts and active leases in
/// a single read-only transaction, evaluate the pure trip/alert rules, apply
/// the optional auto-pause action (tolerated per task), and persist the
/// snapshot with carried trip history.
pub async fn run_task_breaker_pass(
    pool: &crate::PgPoolHandle,
    now: f64,
    false_threshold: i64,
    lease_threshold: i64,
    auto_pause: bool,
) -> Result<BreakerPassOutcome, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid breaker time".into()));
    }
    if false_threshold < 1 || lease_threshold < 1 {
        return Err(DataError::Query("invalid breaker thresholds".into()));
    }
    let mut tx = pool.begin_read_only().await?;
    let prev_row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1")
            .bind(SNAPSHOT_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let (previous, expected_version) = match prev_row {
        Some((raw, version)) => {
            let snap = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|doc| BreakerSnapshot::read(&doc))
                .unwrap_or_else(BreakerSnapshot::empty);
            (snap, version)
        }
        None => (BreakerSnapshot::empty(), 0),
    };
    let failures = failure_evidence(&mut tx, None).await?;
    let leases: Vec<(String, i64)> = sqlx::query_as(
        "SELECT task_id, COUNT(*)
           FROM nodes
          WHERE status = 'LEASED'
            AND lease_expires_at IS NOT NULL
            AND lease_expires_at > $1
          GROUP BY task_id",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    if previous.scanned_at > now {
        return Err(DataError::Conflict(
            "task breaker snapshot has newer scanned_at".into(),
        ));
    }

    let lease_map: BTreeMap<String, i64> = leases.into_iter().collect();
    let mut tripped: Vec<TaskFailureFacts> = failures
        .into_iter()
        .map(|failure| failure.facts)
        .filter(|facts| facts_trip(facts, false_threshold))
        .collect();
    for facts in &mut tripped {
        facts.active_leases = *lease_map.get(&facts.task_id).unwrap_or(&0);
    }
    tripped.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    let records: Vec<BreakerRecord> = tripped
        .iter()
        .map(|facts| breaker_record(facts, lease_threshold))
        .collect();
    let alerts: Vec<String> = tripped
        .iter()
        .filter(|facts| should_alert(previous.trip_state.get(&facts.task_id), facts))
        .map(|facts| facts.task_id.clone())
        .collect();
    let mut trip_state = advance_trip_state(&previous.trip_state, &tripped, now);
    let mut paused_now: Vec<String> = Vec::new();
    let mut decode_error = None;
    if auto_pause {
        for (task_id, entry) in &mut trip_state {
            if !pm_domain::is_goldbach_gap_id(task_id) {
                continue;
            }
            match pause_if_tripped(pool, task_id, false_threshold).await {
                Ok(true) => {
                    paused_now.push(task_id.clone());
                    entry.paused_by_breaker = true;
                }
                Ok(false) => {}
                Err(error) => {
                    // One unpausable task must not blind the whole pass; the
                    // snapshot still persists and the next pass retries.
                    tracing::warn!(
                        task_id,
                        error = %error,
                        "task breaker auto-pause failed for task"
                    );
                    if matches!(error, DataError::Decode(_)) {
                        decode_error = Some(error);
                    }
                }
            }
        }
    }

    let snapshot = BreakerSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        scanned_at: now,
        false_threshold,
        lease_threshold,
        records,
        trip_state,
    };
    save_breaker_snapshot_cas(pool, expected_version, &snapshot).await?;
    if let Some(error) = decode_error {
        return Err(error);
    }
    Ok(BreakerPassOutcome {
        snapshot,
        alerts,
        paused_now,
    })
}

/// Repository boundary for `GET /api/goldbach/task-breaker` and its
/// background sweep (`C-055`).
#[async_trait::async_trait]
pub trait TaskBreakerRepository: Send + Sync {
    async fn task_breaker(&self, now: f64) -> Result<Value, DataError>;
    async fn task_breaker_enabled(&self) -> Result<bool, DataError>;
    async fn false_threshold(&self) -> Result<i64, DataError>;
    async fn lease_threshold(&self) -> Result<i64, DataError>;
    async fn auto_pause_enabled(&self) -> Result<bool, DataError>;
    async fn run_task_breaker_pass(
        &self,
        now: f64,
        false_threshold: i64,
        lease_threshold: i64,
        auto_pause: bool,
    ) -> Result<BreakerPassOutcome, DataError>;
}

#[async_trait::async_trait]
impl TaskBreakerRepository for crate::repo::PgRepositories {
    async fn task_breaker(&self, now: f64) -> Result<Value, DataError> {
        if !now.is_finite() || now < 0. {
            return Err(DataError::Query("invalid breaker read time".into()));
        }
        let snapshot = load_breaker_snapshot(&self.pool).await?;
        let mut tx = self.pool.begin_read_only().await?;
        let (active_total, paused_total): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE status = 'ACTIVE'),
                    COUNT(*) FILTER (WHERE status = 'ACTIVE' AND COALESCE(pm_json_extract_jsonb(tags, '$'), '[]'::jsonb) ? $1)
               FROM tasks",
        )
        .bind(pm_domain::CATALOGUE_PAUSE_TAG)
        .fetch_one(&mut *tx)
        .await?;
        let paused_tasks: Vec<String> = sqlx::query_scalar(
            "SELECT task_id FROM tasks
              WHERE status = 'ACTIVE' AND COALESCE(pm_json_extract_jsonb(tags, '$'), '[]'::jsonb) ? $1
              ORDER BY task_id",
        )
        .bind(pm_domain::CATALOGUE_PAUSE_TAG)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let payload = serde_json::json!({
            "schema_version": snapshot.schema_version,
            "scanned_at": snapshot.scanned_at,
            "false_threshold": snapshot.false_threshold,
            "lease_threshold": snapshot.lease_threshold,
            "records": serde_json::to_value(&snapshot.records).unwrap_or(Value::Null),
            "tripped_tasks": serde_json::to_value(&snapshot.trip_state).unwrap_or(Value::Null),
            "paused_population": {
                "active_total": active_total,
                "paused_total": paused_total,
                "truly_running_total": active_total.saturating_sub(paused_total),
                "paused_task_ids": paused_tasks,
            },
            "scanned_age_seconds": serde_json::json!((if snapshot.scanned_at > 0. {
                now - snapshot.scanned_at
            } else {
                -1.
            })
            .max(-1.)),
        });
        Ok(payload)
    }

    async fn task_breaker_enabled(&self) -> Result<bool, DataError> {
        task_breaker_enabled(&self.pool).await
    }

    async fn false_threshold(&self) -> Result<i64, DataError> {
        false_threshold(&self.pool).await
    }

    async fn lease_threshold(&self) -> Result<i64, DataError> {
        lease_threshold(&self.pool).await
    }

    async fn auto_pause_enabled(&self) -> Result<bool, DataError> {
        auto_pause_enabled(&self.pool).await
    }

    async fn run_task_breaker_pass(
        &self,
        now: f64,
        false_threshold: i64,
        lease_threshold: i64,
        auto_pause: bool,
    ) -> Result<BreakerPassOutcome, DataError> {
        run_task_breaker_pass(
            &self.pool,
            now,
            false_threshold,
            lease_threshold,
            auto_pause,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(task_id: &str, false_count: i64, stuck_count: i64, leases: i64) -> TaskFailureFacts {
        TaskFailureFacts {
            task_id: task_id.to_string(),
            false_count,
            stuck_count,
            active_leases: leases,
            reset_through: 0,
        }
    }

    #[test]
    fn trip_threshold_boundary() {
        let threshold = DEFAULT_FALSE_THRESHOLD;
        assert!(!facts_trip(&facts("t", 9, 0, 0), threshold));
        assert!(facts_trip(&facts("t", 10, 0, 0), threshold));
        assert!(facts_trip(&facts("t", 11, 0, 0), threshold));
    }

    #[test]
    fn stuck_only_never_trips() {
        // LOCAL_STUCK is a secondary signal: high counts never trip alone.
        assert!(!facts_trip(&facts("t", 0, 38, 0), DEFAULT_FALSE_THRESHOLD));
        assert!(!facts_trip(&facts("t", 9, 64, 17), DEFAULT_FALSE_THRESHOLD));
    }

    #[test]
    fn alert_dedup_only_on_growth() {
        let case = facts("t", 10, 0, 0);
        // First trip always alerts.
        assert!(should_alert(None, &case));
        // Same count after the first trip does not re-alert.
        let state = TripState {
            tripped_at: 100.,
            false_count_at_trip: 10,
            paused_by_breaker: false,
            reset_through: 0,
        };
        assert!(!should_alert(Some(&state), &case));
        // Further growth re-alerts.
        assert!(should_alert(Some(&state), &facts("t", 11, 0, 0)));
    }

    #[test]
    fn malformed_tags_are_decode_errors_never_empty_defaults() {
        for raw in ["not json", "null", "{}", r#"["keep", 42]"#] {
            assert!(matches!(decode_task_tags(raw), Err(DataError::Decode(_))));
        }
        assert_eq!(decode_task_tags(r#"["keep"]"#).unwrap(), ["keep"]);
    }

    #[test]
    fn fresh_window_retrips_even_when_cache_count_did_not_grow() {
        let mut first = facts("L-test", 2, 0, 0);
        let mut previous = advance_trip_state(&BTreeMap::new(), &[first.clone()], 100.);
        previous.get_mut("L-test").unwrap().paused_by_breaker = true;
        assert!(!should_alert(previous.get("L-test"), &first));
        first.reset_through = 104;
        first.false_count = 0;
        assert!(!facts_trip(&first, 2));
        first.false_count = 2;
        assert!(facts_trip(&first, 2));
        assert!(should_alert(previous.get("L-test"), &first));
        let next = advance_trip_state(&previous, &[first], 400.);
        assert_eq!(next["L-test"].tripped_at, 400.);
        assert!(!next["L-test"].paused_by_breaker);
    }

    #[test]
    fn trip_state_carries_and_drops() {
        let previous: BTreeMap<String, TripState> = [(
            "old".to_string(),
            TripState {
                tripped_at: 100.,
                false_count_at_trip: 10,
                paused_by_breaker: true,
                reset_through: 0,
            },
        )]
        .into_iter()
        .collect();
        let next = advance_trip_state(
            &previous,
            &[facts("old", 12, 0, 0), facts("new", 10, 0, 0)],
            500.,
        );
        // Still-tripped task keeps its first-trip stamp, refreshes the count,
        // and stays sticky-paused.
        let old = next.get("old").unwrap();
        assert_eq!(old.tripped_at, 100.);
        assert_eq!(old.false_count_at_trip, 12);
        assert!(old.paused_by_breaker);
        // Newly tripped task stamps now, unpaused.
        let new = next.get("new").unwrap();
        assert_eq!(new.tripped_at, 500.);
        assert!(!new.paused_by_breaker);
        // A task that stopped tripping drops out.
        assert_eq!(next.len(), 2);
        let next = advance_trip_state(&previous, &[], 500.);
        assert!(next.is_empty());
    }

    #[test]
    fn record_flags_lease_backlog_and_action() {
        let record = breaker_record(&facts("t", 12, 3, 5), DEFAULT_LEASE_THRESHOLD);
        assert!(record.lease_backlog);
        assert_eq!(record.recommended_action, "planner-audit");
        let record = breaker_record(&facts("t", 12, 3, 4), DEFAULT_LEASE_THRESHOLD);
        assert!(!record.lease_backlog);
    }

    #[test]
    fn switch_and_snapshot_round_trip() {
        assert!(!parse_breaker_switch(""));
        assert!(parse_breaker_switch(r#"{"enabled":true}"#));
        let snapshot = BreakerSnapshot {
            schema_version: 1,
            scanned_at: 10.,
            false_threshold: 10,
            lease_threshold: 5,
            records: vec![breaker_record(&facts("t", 10, 0, 6), 5)],
            trip_state: [(
                "t".to_string(),
                TripState {
                    tripped_at: 5.,
                    false_count_at_trip: 10,
                    paused_by_breaker: true,
                    reset_through: 0,
                },
            )]
            .into_iter()
            .collect(),
        };
        let doc = snapshot.to_value();
        let back = BreakerSnapshot::read(&doc).unwrap();
        assert_eq!(back.scanned_at, 10.);
        assert_eq!(back.records.len(), 1);
        assert!(back.trip_state.get("t").unwrap().paused_by_breaker);
        assert!(BreakerSnapshot::read(&serde_json::json!({"schema_version": 99})).is_none());
    }
}
