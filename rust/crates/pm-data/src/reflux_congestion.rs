//! #726 slice 2: reflux congestion detection and the manual takeover list.
//!
//! Congestion has two stages: a task whose leaves are all `VERIFIED` but whose
//! status never reached a completed state (`awaiting_merge`), and a completed
//! task whose submission was never `REMOTE_ACCEPTED` by the main site
//! (`awaiting_pushback`). The stall clock is snapshot-owned history: business
//! tables carry no timestamps, so the loop persists `first_seen_congested_at`
//! per task and alerts only once `now - first_seen` exceeds the threshold.
//! Detection is read-only and never dispatches; the takeover list only points
//! operators at the standalone Goldbach adapter (`adapter-reconcile` /
//! `adapter-dispatch`; `--reconcile-upload` and `--dispatch-goldbach` on `pm-host`
//! are retired per #1017, see `docs/GOLDBACH_UPLOAD_RECOVERY.md`). Issue #642 red line respected: the
//! verified ratio is an alert signal, never an attribution or a patrol input.

use crate::DataError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const SNAPSHOT_KEY: &str = "reflux_congestion_snapshot";
pub const ENABLED_KEY: &str = "reflux_congestion_enabled";
pub const DEFAULT_THRESHOLD_SECONDS: f64 = 7200.;
const SNAPSHOT_SCHEMA_VERSION: u64 = 1;
const JOBS_KEY: &str = "goldbach_gateway_jobs";
const OUTBOX_KEY: &str = "goldbach_outbox";
const COMPLETED_STATUSES: [&str; 3] = ["MERGED", "PREFLIGHT_PASSED", "GOLDBACH_PROVED"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CongestionStage {
    /// Leaves all verified but the task never completed.
    AwaitingMerge,
    /// Completed locally but the main site never accepted the submission.
    AwaitingPushback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CongestionRecord {
    pub task_id: String,
    pub stage: CongestionStage,
    pub verified_ratio: f64,
    pub stalled_seconds: f64,
    /// Operator hint only; this module never dispatches anything.
    pub recommended_action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CongestionSnapshot {
    pub schema_version: u64,
    pub scanned_at: f64,
    pub threshold_seconds: f64,
    /// task_id -> first seen congested; carried across passes, dropped when the
    /// task stops being congested.
    pub first_seen: BTreeMap<String, f64>,
    pub records: Vec<CongestionRecord>,
}

impl CongestionSnapshot {
    pub fn empty() -> Self {
        Self {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            scanned_at: 0.,
            threshold_seconds: DEFAULT_THRESHOLD_SECONDS,
            first_seen: BTreeMap::new(),
            records: Vec::new(),
        }
    }

    pub fn read(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).ok().unwrap_or(Value::Null)
    }
}

/// Per-task facts the pure evaluation needs; assembled by the SQL reader.
#[derive(Debug, Clone)]
pub struct TaskCongestionInput {
    pub task_status: String,
    pub leaves_total: i64,
    pub leaves_verified: i64,
    /// Only Goldbach gap tasks (`L-<slug>`) participate in main-site pushback.
    pub is_goldbach_gap: bool,
    /// A gateway submission job or submit outbox entry exists for this task.
    pub pushback_started: bool,
    /// The main site accepted or registered the current submission.
    pub received: bool,
}

impl TaskCongestionInput {
    pub fn is_congested_condition(&self) -> bool {
        if self.task_status == "ARCHIVED" {
            return false;
        }
        let completed = COMPLETED_STATUSES.contains(&self.task_status.as_str());
        let all_verified = self.leaves_total > 0 && self.leaves_verified == self.leaves_total;
        if !completed {
            return all_verified;
        }
        self.is_goldbach_gap && !self.received
    }
}

/// Inspect `goldbach_gateway_jobs` and `goldbach_outbox` for one task and
/// return `(pushback_started, received)`.
///
/// Only `"submit"` outbox entries represent pushback progress; `"claim"` or
/// other actions are ignored so claiming a gap never masks missing pushback.
/// A `"RECONCILED"` submit entry counts as received while the gateway job is
/// in an active post-submit state (`submitted`, `checking`, `kernel_verified`,
/// `accepted`) with a matching `submission_id` (or when no gateway job entry
/// exists); a rejected, blocked, or re-submitting job never inherits receipt
/// from an older reconciled submission.
pub fn evaluate_pushback_state(task_id: &str, jobs: &Value, outbox: &Value) -> (bool, bool) {
    let job = jobs["jobs"].get(task_id);
    let job_state = job.and_then(|j| j["state"].as_str());
    let job_submission_id = job
        .and_then(|j| j["submission_id"].as_str())
        .filter(|s| !s.is_empty());

    let mut pushback_started = job_submission_id.is_some()
        || matches!(
            job_state,
            Some(
                "submitting"
                    | "submitted"
                    | "checking"
                    | "kernel_verified"
                    | "accepted"
                    | "rejected"
                    | "blocked"
                    | "error"
            )
        );
    let mut received = job_state == Some("accepted") && job_submission_id.is_some();

    if let Some(entries) = outbox["entries"].as_object() {
        for entry in entries.values() {
            if entry["task_id"].as_str() != Some(task_id) {
                continue;
            }
            if entry["action"].as_str() != Some("submit") {
                continue;
            }
            pushback_started = true;
            let remote_ref = entry["remote_ref"].as_str().filter(|s| !s.is_empty());
            match entry["state"].as_str() {
                Some("REMOTE_ACCEPTED") => {
                    let rejected_same = job_state == Some("rejected")
                        && (remote_ref.is_none() || remote_ref == job_submission_id);
                    if !rejected_same {
                        received = true;
                    }
                }
                Some("RECONCILED") => {
                    let active_job_matches = match job {
                        None => true,
                        Some(_) => {
                            matches!(
                                job_state,
                                Some("submitted" | "checking" | "kernel_verified" | "accepted")
                            ) && job_submission_id.is_some()
                                && (remote_ref.is_none() || remote_ref == job_submission_id)
                        }
                    };
                    if active_job_matches {
                        received = true;
                    }
                }
                _ => {}
            }
        }
    }

    (pushback_started, received)
}

/// Pure stall gate: alert only once a task has been congested past the
/// threshold. `first_seen` absent means first observation, no alert yet.
pub fn reflux_stalled(now: f64, first_seen: Option<f64>, threshold_seconds: f64) -> Option<f64> {
    let first = first_seen?;
    let stalled = now - first;
    (stalled.is_finite() && stalled > threshold_seconds).then_some(stalled)
}

/// Carry first-seen history forward: keep previous entries for tasks that are
/// still congested, stamp newly congested tasks with `now`, drop resolved ones.
pub fn advance_first_seen(
    previous: &BTreeMap<String, f64>,
    congested: &[String],
    now: f64,
) -> BTreeMap<String, f64> {
    congested
        .iter()
        .map(|task_id| {
            (
                task_id.clone(),
                previous.get(task_id).copied().unwrap_or(now),
            )
        })
        .collect()
}

pub fn congestion_record(
    task_id: &str,
    input: &TaskCongestionInput,
    stalled_seconds: f64,
) -> CongestionRecord {
    let completed = COMPLETED_STATUSES.contains(&input.task_status.as_str());
    let ratio = if input.leaves_total > 0 {
        input.leaves_verified as f64 / input.leaves_total as f64
    } else {
        0.
    };
    let (stage, recommended_action) = if completed && !input.received {
        (
            CongestionStage::AwaitingPushback,
            if input.pushback_started {
                "adapter-reconcile"
            } else {
                "adapter-dispatch"
            },
        )
    } else {
        (CongestionStage::AwaitingMerge, "planner-audit")
    };
    CongestionRecord {
        task_id: task_id.to_string(),
        stage,
        verified_ratio: ratio,
        stalled_seconds,
        recommended_action: recommended_action.to_string(),
    }
}

/// Parse the loop switch document; anything missing or malformed stays off.
pub fn parse_reflux_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub const THRESHOLD_KEY: &str = "reflux_congestion_threshold_seconds";

/// Operator-configurable stall threshold; malformed or absent stays default.
pub async fn threshold_seconds(pool: &crate::PgPoolHandle) -> Result<f64, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(THRESHOLD_KEY)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|doc| doc.get("seconds").and_then(Value::as_f64))
        .filter(|v| v.is_finite() && *v > 0.)
        .unwrap_or(DEFAULT_THRESHOLD_SECONDS))
}

pub async fn reflux_congestion_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(ENABLED_KEY)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row.as_deref().map(parse_reflux_switch).unwrap_or(false))
}

pub async fn load_reflux_snapshot_versioned(
    pool: &crate::PgPoolHandle,
) -> Result<(CongestionSnapshot, i64), DataError> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1")
            .bind(SNAPSHOT_KEY)
            .fetch_optional(pool.pool())
            .await?;
    let Some((raw, version)) = row else {
        return Ok((CongestionSnapshot::empty(), 0));
    };
    let snapshot = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|doc| CongestionSnapshot::read(&doc))
        .unwrap_or_else(CongestionSnapshot::empty);
    Ok((snapshot, version))
}

pub async fn load_reflux_snapshot(
    pool: &crate::PgPoolHandle,
) -> Result<CongestionSnapshot, DataError> {
    Ok(load_reflux_snapshot_versioned(pool).await?.0)
}

/// Persist the congestion snapshot with optimistic CAS on `runtime_settings.version`.
/// Returns `DataError::Conflict` if another replica updated the snapshot first.
pub async fn save_reflux_snapshot_cas(
    pool: &crate::PgPoolHandle,
    expected_version: i64,
    snapshot: &CongestionSnapshot,
) -> Result<i64, DataError> {
    let payload = serde_json::to_string(snapshot)
        .map_err(|_| DataError::Decode("invalid reflux congestion snapshot".into()))?;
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
            "reflux congestion snapshot changed concurrently".into(),
        ));
    }
    tx.commit().await?;
    Ok(expected_version + 1)
}

/// Repository boundary for `GET /api/goldbach/reflux-congestion` and its
/// background sweep (`C-055`).
#[async_trait::async_trait]
pub trait RefluxCongestionRepository: Send + Sync {
    async fn reflux_congestion(&self, now: f64) -> Result<Value, DataError>;
    async fn reflux_congestion_enabled(&self) -> Result<bool, DataError>;
    async fn threshold_seconds(&self) -> Result<f64, DataError>;
    async fn run_reflux_congestion_pass(
        &self,
        now: f64,
        threshold_seconds: f64,
    ) -> Result<CongestionSnapshot, DataError>;
}

#[async_trait::async_trait]
impl RefluxCongestionRepository for crate::repo::PgRepositories {
    async fn reflux_congestion(&self, now: f64) -> Result<Value, DataError> {
        if !now.is_finite() || now < 0. {
            return Err(DataError::Query("invalid congestion read time".into()));
        }
        let snapshot = load_reflux_snapshot(&self.pool).await?;
        let mut payload = snapshot.to_value();
        payload["scanned_age_seconds"] = serde_json::json!((if snapshot.scanned_at > 0. {
            now - snapshot.scanned_at
        } else {
            -1.
        })
        .max(-1.));
        Ok(payload)
    }

    async fn reflux_congestion_enabled(&self) -> Result<bool, DataError> {
        reflux_congestion_enabled(&self.pool).await
    }

    async fn threshold_seconds(&self) -> Result<f64, DataError> {
        threshold_seconds(&self.pool).await
    }

    async fn run_reflux_congestion_pass(
        &self,
        now: f64,
        threshold_seconds: f64,
    ) -> Result<CongestionSnapshot, DataError> {
        run_reflux_congestion_pass(&self.pool, now, threshold_seconds).await
    }
}

/// One congestion pass: read tasks/leaves, the previous snapshot (with version),
/// and the two legacy gateway documents in a single read-only transaction,
/// evaluate the pure rules, and persist the snapshot with CAS.
pub async fn run_reflux_congestion_pass(
    pool: &crate::PgPoolHandle,
    now: f64,
    threshold_seconds: f64,
) -> Result<CongestionSnapshot, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid congestion time".into()));
    }
    let mut tx = pool.begin_read_only().await?;
    // Match canonical leaf definition in `repo::tasks::SUMMARIES`: a leaf is
    // an active (`status <> 'PRUNED'`) node with no active children through
    // either `parent_node_id` or `node_edges`.
    let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "WITH active AS (
             SELECT task_id, node_id, parent_node_id, status
             FROM nodes
             WHERE status <> 'PRUNED'
         ), parents AS (
             SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
             UNION
             SELECT edge.task_id, edge.parent_id FROM node_edges edge
             JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
         )
         SELECT t.task_id, t.status,
                COUNT(n.node_id) FILTER (WHERE p.parent_node_id IS NULL),
                COUNT(n.node_id) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL)
         FROM tasks t
         LEFT JOIN active n ON n.task_id = t.task_id
         LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
         WHERE t.status <> 'ARCHIVED'
         GROUP BY t.task_id, t.status",
    )
    .fetch_all(&mut *tx)
    .await?;
    let docs: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT name, value, version FROM runtime_settings WHERE name = ANY($1)")
            .bind(
                &[
                    SNAPSHOT_KEY.to_string(),
                    JOBS_KEY.to_string(),
                    OUTBOX_KEY.to_string(),
                ][..],
            )
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;

    let (previous, expected_version) = match docs.iter().find(|(name, _, _)| name == SNAPSHOT_KEY) {
        Some((_, raw, version)) => {
            let snap = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|doc| CongestionSnapshot::read(&doc))
                .unwrap_or_else(CongestionSnapshot::empty);
            (snap, *version)
        }
        None => (CongestionSnapshot::empty(), 0),
    };
    if previous.scanned_at > now {
        return Err(DataError::Conflict(
            "stale reflux congestion scan time".into(),
        ));
    }

    let jobs: Value = docs
        .iter()
        .find(|(name, _, _)| name == JOBS_KEY)
        .and_then(|(_, raw, _)| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);
    let outbox: Value = docs
        .iter()
        .find(|(name, _, _)| name == OUTBOX_KEY)
        .and_then(|(_, raw, _)| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);

    let mut congested: Vec<String> = Vec::new();
    let mut inputs: Vec<(String, TaskCongestionInput)> = Vec::new();
    for (task_id, task_status, leaves_total, leaves_verified) in &rows {
        let input = build_task_congestion_input(
            task_id,
            task_status,
            *leaves_total,
            *leaves_verified,
            &jobs,
            &outbox,
        );
        if input.is_congested_condition() {
            congested.push(task_id.clone());
            inputs.push((task_id.clone(), input));
        }
    }

    let first_seen = advance_first_seen(&previous.first_seen, &congested, now);
    let records = inputs
        .iter()
        .filter_map(|(task_id, input)| {
            reflux_stalled(now, first_seen.get(task_id).copied(), threshold_seconds)
                .map(|stalled| congestion_record(task_id, input, stalled))
        })
        .collect();
    let snapshot = CongestionSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        scanned_at: now,
        threshold_seconds,
        first_seen,
        records,
    };
    save_reflux_snapshot_cas(pool, expected_version, &snapshot).await?;
    Ok(snapshot)
}

/// Build per-task congestion facts. Post-#1014 hosts no longer write
/// `goldbach_gateway_jobs` or `goldbach_outbox`, so when both legacy documents
/// are absent (`Value::Null`), suppress `AwaitingPushback` (`is_goldbach_gap =
/// false`) so only live `AwaitingMerge` over `tasks`/`nodes` fires (`C-045`).
pub fn build_task_congestion_input(
    task_id: &str,
    task_status: &str,
    leaves_total: i64,
    leaves_verified: i64,
    jobs: &Value,
    outbox: &Value,
) -> TaskCongestionInput {
    let has_legacy_pushback_state = !jobs.is_null() || !outbox.is_null();
    let is_goldbach_gap = has_legacy_pushback_state && pm_domain::is_goldbach_gap_id(task_id);
    let (pushback_started, received) = if is_goldbach_gap {
        evaluate_pushback_state(task_id, jobs, outbox)
    } else {
        (false, false)
    };
    TaskCongestionInput {
        task_status: task_status.to_string(),
        leaves_total,
        leaves_verified,
        is_goldbach_gap,
        pushback_started,
        received,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(status: &str, total: i64, verified: i64) -> TaskCongestionInput {
        TaskCongestionInput {
            task_status: status.to_string(),
            leaves_total: total,
            leaves_verified: verified,
            is_goldbach_gap: true,
            pushback_started: false,
            received: false,
        }
    }

    #[test]
    fn first_observation_never_alerts() {
        assert!(reflux_stalled(1000., None, 100.).is_none());
    }

    #[test]
    fn stall_alerts_only_past_threshold() {
        assert!(reflux_stalled(1000., Some(950.), 100.).is_none());
        assert_eq!(reflux_stalled(1000., Some(800.), 100.), Some(200.));
    }

    #[test]
    fn first_seen_history_carries_and_drops() {
        let previous: BTreeMap<String, f64> = [("old".to_string(), 100.)].into_iter().collect();
        let next = advance_first_seen(&previous, &["old".to_string(), "new".to_string()], 500.);
        assert_eq!(next.get("old").copied(), Some(100.));
        assert_eq!(next.get("new").copied(), Some(500.));
        assert_eq!(next.len(), 2);
    }

    #[test]
    fn all_verified_uncompleted_is_awaiting_merge() {
        let case = input("ACTIVE", 4, 4);
        assert!(case.is_congested_condition());
        let record = congestion_record("t1", &case, 300.);
        assert_eq!(record.stage, CongestionStage::AwaitingMerge);
        assert_eq!(record.recommended_action, "planner-audit");
        assert!((record.verified_ratio - 1.).abs() < f64::EPSILON);
    }

    #[test]
    fn partial_verification_is_not_congestion() {
        assert!(!input("ACTIVE", 4, 3).is_congested_condition());
        assert!(!input("ACTIVE", 0, 0).is_congested_condition());
    }

    #[test]
    fn completed_unreceived_is_awaiting_pushback() {
        let mut case = input("MERGED", 4, 4);
        assert!(case.is_congested_condition());
        let record = congestion_record("t2", &case, 300.);
        assert_eq!(record.stage, CongestionStage::AwaitingPushback);
        assert_eq!(record.recommended_action, "adapter-dispatch");
        case.pushback_started = true;
        assert_eq!(
            congestion_record("t2", &case, 300.).recommended_action,
            "adapter-reconcile"
        );
    }

    #[test]
    fn received_or_incomplete_status_is_not_congestion() {
        let mut case = input("GOLDBACH_PROVED", 4, 4);
        case.received = true;
        assert!(!case.is_congested_condition());
        assert!(input("PREFLIGHT_PASSED", 4, 4).is_congested_condition());
    }

    #[test]
    fn non_goldbach_and_archived_tasks_do_not_enter_pushback() {
        let mut custom = input("MERGED", 4, 4);
        custom.is_goldbach_gap = false;
        assert!(!custom.is_congested_condition());

        assert!(!input("ARCHIVED", 4, 4).is_congested_condition());
    }

    #[test]
    fn pushback_state_handles_claim_reconciled_and_rejected_entries() {
        let claim_only_outbox = serde_json::json!({
            "entries": {
                "claim:L-a:1": {
                    "task_id": "L-a",
                    "action": "claim",
                    "state": "REMOTE_ACCEPTED"
                }
            }
        });
        let claimed_jobs = serde_json::json!({
            "jobs": {
                "L-a": {"state": "claimed", "submission_id": ""}
            }
        });
        assert_eq!(
            evaluate_pushback_state("L-a", &claimed_jobs, &claim_only_outbox),
            (false, false)
        );

        let reconciled_outbox = serde_json::json!({
            "entries": {
                "submit:L-b:1": {
                    "task_id": "L-b",
                    "action": "submit",
                    "state": "RECONCILED",
                    "remote_ref": "sub-1"
                }
            }
        });
        let submitted_jobs = serde_json::json!({
            "jobs": {
                "L-b": {"state": "submitted", "submission_id": "sub-1"}
            }
        });
        assert_eq!(
            evaluate_pushback_state("L-b", &submitted_jobs, &reconciled_outbox),
            (true, true)
        );

        let rejected_jobs = serde_json::json!({
            "jobs": {
                "L-b": {"state": "rejected", "submission_id": "sub-1"}
            }
        });
        assert_eq!(
            evaluate_pushback_state("L-b", &rejected_jobs, &reconciled_outbox),
            (true, false)
        );

        let mismatched_jobs = serde_json::json!({
            "jobs": {
                "L-b": {"state": "submitted", "submission_id": "sub-2"}
            }
        });
        assert_eq!(
            evaluate_pushback_state("L-b", &mismatched_jobs, &reconciled_outbox),
            (true, false)
        );

        let legacy_jobs = serde_json::json!({
            "jobs": {
                "L-b": {"state": "submitted", "submission_id": "sub-1"}
            }
        });
        assert_eq!(
            evaluate_pushback_state("L-b", &legacy_jobs, &Value::Null),
            (true, false)
        );
    }

    #[test]
    fn switch_and_snapshot_round_trip() {
        assert!(!parse_reflux_switch(""));
        assert!(parse_reflux_switch(r#"{"enabled":true}"#));
        let snapshot = CongestionSnapshot {
            schema_version: 1,
            scanned_at: 10.,
            threshold_seconds: 100.,
            first_seen: [("t".to_string(), 5.)].into_iter().collect(),
            records: vec![congestion_record("t", &input("ACTIVE", 1, 1), 50.)],
        };
        let doc = snapshot.to_value();
        let back = CongestionSnapshot::read(&doc).unwrap();
        assert_eq!(back.scanned_at, 10.);
        assert_eq!(back.records.len(), 1);
        assert_eq!(back.first_seen.get("t").copied(), Some(5.));
    }

    #[test]
    fn post_1014_null_jobs_and_outbox_suppresses_false_awaiting_pushback() {
        let merged =
            build_task_congestion_input("L-demo-1", "MERGED", 4, 4, &Value::Null, &Value::Null);
        assert!(!merged.is_goldbach_gap);
        assert!(!merged.is_congested_condition());

        // Live `AwaitingMerge` over `tasks`/`nodes` still fires when legacy docs are null.
        let active =
            build_task_congestion_input("L-demo-1", "ACTIVE", 4, 4, &Value::Null, &Value::Null);
        assert!(active.is_congested_condition());
        assert_eq!(
            congestion_record("L-demo-1", &active, 300.).stage,
            CongestionStage::AwaitingMerge
        );

        // If legacy pushback docs ARE present, `AwaitingPushback` still functions.
        let legacy_jobs = serde_json::json!({"jobs": {}});
        let legacy_merged =
            build_task_congestion_input("L-demo-1", "MERGED", 4, 4, &legacy_jobs, &Value::Null);
        assert!(legacy_merged.is_goldbach_gap);
        assert!(legacy_merged.is_congested_condition());
    }
}
