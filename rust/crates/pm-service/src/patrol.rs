//! #642: result patrol run — scan the snapshot, persist candidates with
//! dedupe, and report what is new, re-seen, or upgraded. The digest slice
//! consumes `PatrolRunReport`; the patrol itself never announces novelty and
//! never attributes collective results to a single member (issue #642).

use pm_data::{DataError, PatrolRepository};
use pm_domain::patrol::{
    scan_patrol_candidates, PatrolCandidateRecord, PatrolReviewState, PatrolStatusChange,
    PatrolUpsertOutcome,
};
use pm_domain::DomainError;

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

/// Run one patrol pass: scan, then upsert every candidate in a single
/// repository transaction. Re-running does not duplicate rows (issue #642
/// acceptance); status upgrades are reported and recorded in the candidate
/// history.
pub async fn run_result_patrol(
    repo: &dyn PatrolRepository,
    now: f64,
) -> Result<PatrolRunReport, DomainError> {
    let snapshot = repo
        .patrol_snapshot()
        .await
        .map_err(DataError::into_domain)?;
    let scanned = scan_patrol_candidates(&snapshot.tasks, &snapshot.nodes);
    let records: Vec<PatrolCandidateRecord> = scanned
        .into_iter()
        .map(|candidate| {
            let status_class = candidate.status.as_str().to_string();
            PatrolCandidateRecord {
                task_id: candidate.task_id,
                node_id: candidate.node_id.unwrap_or_default(),
                status_class: status_class.clone(),
                statement: candidate.statement,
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
    let outcomes: Vec<PatrolUpsertOutcome> = repo
        .upsert_patrol_candidates(&records, now)
        .await
        .map_err(DataError::into_domain)?;
    let mut report = PatrolRunReport::default();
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
