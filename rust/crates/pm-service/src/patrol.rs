//! #642: result patrol run — scan the snapshot, persist candidates with
//! dedupe, and report what is new, re-seen, or upgraded. The digest slice
//! consumes `PatrolRunReport`; the patrol itself never announces novelty and
//! never attributes collective results to a single member (issue #642).
//!
//! The queue/digest slice ([`PatrolService`]) answers the read routes
//! (`GET /api/patrol/candidates`, `GET /api/patrol/digest`) and the two
//! planner-gated writes (`POST /api/patrol/candidates/review`,
//! `POST /api/patrol/run`). Ordering is review urgency: status class weight
//! `goldbach_proved > merged > preflight_passed > closed_subtree`, pending
//! candidates first within a class, then most recently seen first.

use std::sync::Arc;

use pm_data::{DataError, PatrolRepository};
use pm_domain::patrol::{
    scan_patrol_candidates, PatrolCandidateRecord, PatrolReviewState, PatrolStatusChange,
};
use pm_domain::DomainError;
use serde_json::{json, Value};

use crate::auth::{AuthContext, ReadRoute};

/// Review status classes in descending review urgency (issue #642 item 2).
pub const PATROL_STATUS_CLASSES: [&str; 4] = [
    "goldbach_proved",
    "merged",
    "preflight_passed",
    "closed_subtree",
];

/// High-impact status classes the digest alerts on (issue #642 item 4:
/// newly important public results are reminded promptly).
const HIGH_IMPACT_CLASSES: [&str; 2] = ["goldbach_proved", "merged"];

/// Validated `GET /api/patrol/candidates` query inputs. The router layer
/// enforces the strict query-key whitelist; this parses the bound values.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PatrolQueueQuery {
    pub review_state: Option<PatrolReviewState>,
    pub status_class: Option<String>,
    pub limit: i64,
}

impl PatrolQueueQuery {
    /// Validates the patrol query surface: a known review state, a known
    /// status class, and a positive `limit` (default 50, mirroring the
    /// dispatch queue convention).
    pub fn parse(
        review_state: Option<&str>,
        status_class: Option<&str>,
        limit: Option<&str>,
    ) -> Result<Self, DomainError> {
        let review_state = match review_state {
            Some(value) => Some(
                PatrolReviewState::parse(value)
                    .ok_or_else(|| DomainError::BadRequest("invalid review_state".into()))?,
            ),
            None => None,
        };
        let status_class = match status_class {
            Some(value) if PATROL_STATUS_CLASSES.contains(&value) => Some(value.to_string()),
            Some(_) => {
                return Err(DomainError::BadRequest("invalid status_class".into()));
            }
            None => None,
        };
        let limit: i64 = limit
            .unwrap_or("50")
            .parse()
            .map_err(|_| DomainError::BadRequest("limit must be a positive integer".into()))?;
        if !(1..=200).contains(&limit) {
            return Err(DomainError::BadRequest("limit must be in 1..=200".into()));
        }
        Ok(Self {
            review_state,
            status_class,
            limit,
        })
    }
}

/// Validated `POST /api/patrol/candidates/review` body (issue #642 item 5).
/// `node_id` is the empty string for whole-task candidates.
#[derive(Debug, Clone, PartialEq)]
pub struct PatrolReviewInput {
    pub task_id: String,
    pub node_id: String,
    pub state: PatrolReviewState,
    pub note: String,
}

/// Review-urgency weight of one status class; unknown classes sort last.
fn status_weight(status_class: &str) -> u8 {
    match status_class {
        "goldbach_proved" => 0,
        "merged" => 1,
        "preflight_passed" => 2,
        "closed_subtree" => 3,
        _ => 4,
    }
}

/// Queue order: status class weight, pending before reviewed-in-place, then
/// `last_seen_at` descending, then ids ascending for determinism.
fn sort_patrol_queue(records: &mut [PatrolCandidateRecord]) {
    records.sort_by(|a, b| {
        status_weight(&a.status_class)
            .cmp(&status_weight(&b.status_class))
            .then_with(|| {
                (a.review_state != PatrolReviewState::Pending)
                    .cmp(&(b.review_state != PatrolReviewState::Pending))
            })
            .then_with(|| b.last_seen_at.total_cmp(&a.last_seen_at))
            .then_with(|| a.task_id.cmp(&b.task_id))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
}

/// Wire shape of one persisted candidate (snake_case, no member identity).
pub fn candidate_json(record: &PatrolCandidateRecord) -> Value {
    json!({
        "task_id": record.task_id,
        "node_id": record.node_id,
        "status_class": record.status_class,
        "statement": record.statement,
        "has_merged_source": record.has_merged_source,
        "merge_version": record.merge_version,
        "depends_on": record.depends_on,
        "first_seen_at": record.first_seen_at,
        "last_seen_at": record.last_seen_at,
        "seen_count": record.seen_count,
        "status_history": record.status_history.iter().map(|change| json!({
            "status": change.status,
            "at": change.at,
        })).collect::<Vec<_>>(),
        "review_state": record.review_state.as_str(),
        "review_note": record.review_note,
        "reviewed_at": record.reviewed_at,
    })
}

/// Issue #642 item 4: high impact = a formally important status class, or a
/// candidate seen for the first time.
fn is_high_impact(record: &PatrolCandidateRecord) -> bool {
    HIGH_IMPACT_CLASSES.contains(&record.status_class.as_str()) || record.seen_count == 1
}

/// Issue #642 item 5: repeated verification without a status upgrade must
/// not remind again (`seen_count > 1` and no history change).
fn repeat_without_upgrade(record: &PatrolCandidateRecord) -> bool {
    record.seen_count > 1 && record.status_history.len() <= 1
}

/// The digest `upgrades` entry of one candidate whose status history grew
/// (issue #642 item 3: the change trail is listed separately).
fn patrol_upgrade_json(record: &PatrolCandidateRecord) -> Value {
    let history = &record.status_history;
    let from = history
        .get(history.len().saturating_sub(2))
        .map(|change| change.status.as_str())
        .unwrap_or_default();
    let to = history
        .last()
        .map(|change| change.status.as_str())
        .unwrap_or(record.status_class.as_str());
    let at = history
        .last()
        .map(|change| change.at)
        .unwrap_or(record.last_seen_at);
    json!({
        "task_id": record.task_id,
        "node_id": record.node_id,
        "from": from,
        "to": to,
        "at": at,
    })
}

/// Read/write service behind the four `/api/patrol/*` routes. Holds the
/// repository as a trait object so hosts without a patrol repository simply
/// leave it unwired (`ServiceRegistry::patrol` stays `None`).
#[derive(Clone)]
pub struct PatrolService {
    repo: Arc<dyn PatrolRepository>,
}

impl PatrolService {
    pub fn new(repo: Arc<dyn PatrolRepository>) -> Self {
        Self { repo }
    }

    /// `GET /api/patrol/candidates`: filter + urgency order + `limit`.
    pub async fn patrol_queue(
        &self,
        auth: &AuthContext,
        query: &PatrolQueueQuery,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::PatrolQueue)?;
        let records = self
            .repo
            .list_patrol_candidates()
            .await
            .map_err(DataError::into_domain)?;
        let mut selected: Vec<PatrolCandidateRecord> = records
            .into_iter()
            .filter(|record| {
                query
                    .review_state
                    .is_none_or(|state| record.review_state == state)
                    && query
                        .status_class
                        .as_deref()
                        .is_none_or(|class| record.status_class == class)
            })
            .collect();
        sort_patrol_queue(&mut selected);
        selected.truncate(query.limit.max(0) as usize);
        Ok(Value::Array(selected.iter().map(candidate_json).collect()))
    }

    /// `GET /api/patrol/digest`: pending-only reminders. `alerts` carries
    /// every high-impact pending candidate and keeps a low-impact candidate
    /// only while it is not a repeat verification without a status upgrade,
    /// so periodic re-scans never suppress an unreviewed high-impact alert
    /// (#687 review); `upgrades` lists every pending candidate whose status
    /// history changed; `counts` groups all candidates by review state.
    /// The digest never announces novelty and never carries member identity
    /// (issue #642 items 4-6).
    pub async fn patrol_digest(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::PatrolQueue)?;
        let records = self
            .repo
            .list_patrol_candidates()
            .await
            .map_err(DataError::into_domain)?;
        let counts = [
            PatrolReviewState::Pending,
            PatrolReviewState::Reviewed,
            PatrolReviewState::LiteratureCovered,
            PatrolReviewState::NeedsRecheck,
            PatrolReviewState::HoldPublication,
        ]
        .into_iter()
        .map(|state| {
            (
                state.as_str().to_string(),
                json!(records
                    .iter()
                    .filter(|record| record.review_state == state)
                    .count()),
            )
        })
        .collect::<serde_json::Map<String, Value>>();
        let pending: Vec<PatrolCandidateRecord> = records
            .into_iter()
            .filter(|record| record.review_state == PatrolReviewState::Pending)
            .collect();
        let mut alerts: Vec<PatrolCandidateRecord> = pending
            .iter()
            // High-impact pending candidates keep alerting until a human
            // reviews them; the no-repeat-reminder rule only suppresses
            // low-impact re-seen records without a fresh upgrade (#687
            // review: a periodic re-scan must not hide an unreviewed
            // goldbach_proved/merged result).
            .filter(|record| is_high_impact(record) || !repeat_without_upgrade(record))
            .cloned()
            .collect();
        sort_patrol_queue(&mut alerts);
        let mut upgrades: Vec<(f64, Value)> = pending
            .iter()
            .filter(|record| record.status_history.len() > 1)
            .map(|record| {
                let at = record
                    .status_history
                    .last()
                    .map(|change| change.at)
                    .unwrap_or(record.last_seen_at);
                (at, patrol_upgrade_json(record))
            })
            .collect();
        upgrades.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| {
                    a.1["task_id"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b.1["task_id"].as_str().unwrap_or(""))
                })
                .then_with(|| {
                    a.1["node_id"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b.1["node_id"].as_str().unwrap_or(""))
                })
        });
        Ok(json!({
            "counts": counts,
            "alerts": alerts.iter().map(candidate_json).collect::<Vec<_>>(),
            "upgrades": upgrades.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        }))
    }

    /// `POST /api/patrol/candidates/review`: record one human review
    /// conclusion. The planner/admin gate lives in the router layer, matching
    /// the existing planner write routes.
    pub async fn patrol_review(
        &self,
        input: &PatrolReviewInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        self.repo
            .record_patrol_review(
                &input.task_id,
                &input.node_id,
                input.state,
                &input.note,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "ok": true,
            "task_id": input.task_id,
            "node_id": input.node_id,
            "review_state": input.state.as_str(),
            "reviewed_at": now,
        }))
    }

    /// `POST /api/patrol/run`: one manual patrol pass, reported as the run
    /// report JSON (`total` / `new_candidates` / `reappeared` /
    /// `status_upgrades`).
    pub async fn patrol_run(&self, now: f64) -> Result<Value, DomainError> {
        let report = run_result_patrol(&*self.repo, now).await?;
        Ok(json!({
            "total": report.total,
            "new_candidates": report
                .new_candidates
                .iter()
                .map(candidate_json)
                .collect::<Vec<_>>(),
            "reappeared": report.reappeared,
            "status_upgrades": report
                .status_upgrades
                .iter()
                .map(|upgrade| json!({
                    "task_id": upgrade.task_id,
                    "node_id": upgrade.node_id,
                    "from": upgrade.from,
                    "to": upgrade.to,
                }))
                .collect::<Vec<_>>(),
        }))
    }
}

/// One status upgrade observed during a run (issue #642 item 3: an upgraded
/// record keeps its change history).
#[derive(Debug, Clone, PartialEq)]
pub struct PatrolStatusUpgrade {
    pub task_id: String,
    pub node_id: String,
    pub from: String,
    pub to: String,
}

/// Summary of one patrol run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PatrolRunReport {
    pub total: usize,
    pub new_candidates: Vec<PatrolCandidateRecord>,
    pub reappeared: usize,
    pub status_upgrades: Vec<PatrolStatusUpgrade>,
}

/// Run one patrol pass: scan, then upsert every candidate. Re-running does
/// not duplicate rows (issue #642 acceptance); status upgrades are reported
/// and recorded in the candidate history.
pub async fn run_result_patrol(
    repo: &dyn PatrolRepository,
    now: f64,
) -> Result<PatrolRunReport, DomainError> {
    let snapshot = repo
        .patrol_snapshot()
        .await
        .map_err(DataError::into_domain)?;
    let scanned = scan_patrol_candidates(&snapshot.tasks, &snapshot.nodes);
    let mut report = PatrolRunReport::default();
    let records: Vec<_> = scanned
        .into_iter()
        .map(|candidate| {
            let status_class = candidate.status.as_str().to_string();
            PatrolCandidateRecord {
                task_id: candidate.task_id,
                node_id: candidate.node_id.unwrap_or_default(),
                status_class: status_class.clone(),
                statement: candidate.statement,
                has_merged_source: candidate
                    .merged_source
                    .as_deref()
                    .is_some_and(|source| !source.is_empty()),
                merged_source: candidate.merged_source,
                merge_version: candidate.merge_version,
                depends_on: candidate.depends_on,
                first_seen_at: now,
                last_seen_at: now,
                seen_count: 1,
                status_history: vec![PatrolStatusChange {
                    status: status_class,
                    at: now,
                }],
                review_state: PatrolReviewState::Pending,
                review_note: String::new(),
                reviewed_at: None,
            }
        })
        .collect();
    let outcomes = repo
        .upsert_patrol_batch(&records, now)
        .await
        .map_err(DataError::into_domain)?;
    for (record, outcome) in records.into_iter().zip(outcomes) {
        report.total += 1;
        if outcome.is_new {
            report.new_candidates.push(record);
        } else {
            report.reappeared += 1;
            if let Some(from) = outcome.previous_status {
                report.status_upgrades.push(PatrolStatusUpgrade {
                    task_id: record.task_id.clone(),
                    node_id: record.node_id.clone(),
                    from,
                    to: record.status_class.clone(),
                });
            }
        }
    }
    Ok(report)
}
