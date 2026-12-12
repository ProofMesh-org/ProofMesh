//! #642: in-memory patrol repository for zero-DB tests. Mirrors the PG
//! upsert semantics (dedupe, seen_count bump, status-history append, review
//! fields untouched by re-runs).

use crate::{DataError, PatrolRepository};
use async_trait::async_trait;
use pm_domain::patrol::{
    PatrolCandidateRecord, PatrolReviewState, PatrolSnapshotInput, PatrolStatusChange,
    PatrolUpsertOutcome,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

#[derive(Default)]
pub struct MockPatrolState {
    /// Scan input the tests seed for `patrol_snapshot`.
    pub snapshot: PatrolSnapshotInput,
    candidates: BTreeMap<(String, String), PatrolCandidateRecord>,
}

/// In-memory `PatrolRepository` keyed by `(task_id, node_id)`.
#[derive(Clone)]
pub struct MockPatrolRepo {
    state: Arc<RwLock<MockPatrolState>>,
}

impl MockPatrolRepo {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(MockPatrolState::default())),
        }
    }

    pub fn with_snapshot(snapshot: PatrolSnapshotInput) -> Self {
        let repo = Self::new();
        repo.state.write().unwrap().snapshot = snapshot;
        repo
    }

    /// Swap the scan input mid-test (simulates task status progressing
    /// between patrol runs).
    pub fn set_snapshot(&self, snapshot: PatrolSnapshotInput) {
        self.state.write().unwrap().snapshot = snapshot;
    }

    /// Direct view of a persisted candidate for test assertions.
    pub fn get(&self, task_id: &str, node_id: &str) -> Option<PatrolCandidateRecord> {
        self.state
            .read()
            .unwrap()
            .candidates
            .get(&(task_id.to_string(), node_id.to_string()))
            .cloned()
    }

    pub fn len(&self) -> usize {
        self.state.read().unwrap().candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.read().unwrap().candidates.is_empty()
    }
}

impl Default for MockPatrolRepo {
    fn default() -> Self {
        Self::new()
    }
}

/// One upsert against the in-memory map: dedupe by `(task_id, node_id)`,
/// bump `seen_count` on re-scan, append the status-history trail on a
/// class change. Mirrors the PG `upsert_one_in_tx` contract.
fn upsert_one(
    state: &mut MockPatrolState,
    candidate: &PatrolCandidateRecord,
    now: f64,
) -> PatrolUpsertOutcome {
    let key = (candidate.task_id.clone(), candidate.node_id.clone());
    match state.candidates.get_mut(&key) {
        Some(current) => {
            let status_changed = current.status_class != candidate.status_class;
            let previous_status = status_changed.then(|| current.status_class.clone());
            if status_changed {
                current.status_history.push(PatrolStatusChange {
                    status: candidate.status_class.clone(),
                    at: now,
                });
            }
            current.status_class = candidate.status_class.clone();
            current.statement = candidate.statement.clone();
            current.merged_source = candidate.merged_source.clone();
            current.merge_version = candidate.merge_version;
            current.depends_on = candidate.depends_on.clone();
            current.last_seen_at = now;
            current.seen_count += 1;
            PatrolUpsertOutcome {
                is_new: false,
                status_changed,
                previous_status,
            }
        }
        None => {
            state.candidates.insert(key, candidate.clone());
            PatrolUpsertOutcome {
                is_new: true,
                status_changed: false,
                previous_status: None,
            }
        }
    }
}

#[async_trait]
impl PatrolRepository for MockPatrolRepo {
    async fn patrol_snapshot(&self) -> Result<PatrolSnapshotInput, DataError> {
        Ok(self.state.read().unwrap().snapshot.clone())
    }

    async fn upsert_patrol_candidate(
        &self,
        candidate: &PatrolCandidateRecord,
        now: f64,
    ) -> Result<PatrolUpsertOutcome, DataError> {
        let mut state = self.state.write().unwrap();
        Ok(upsert_one(&mut state, candidate, now))
    }

    async fn upsert_patrol_candidates(
        &self,
        candidates: &[PatrolCandidateRecord],
        now: f64,
    ) -> Result<Vec<PatrolUpsertOutcome>, DataError> {
        let mut state = self.state.write().unwrap();
        Ok(candidates
            .iter()
            .map(|candidate| upsert_one(&mut state, candidate, now))
            .collect())
    }

    async fn list_patrol_candidates(&self) -> Result<Vec<PatrolCandidateRecord>, DataError> {
        Ok(self
            .state
            .read()
            .unwrap()
            .candidates
            .values()
            .cloned()
            .collect())
    }

    async fn record_patrol_review(
        &self,
        task_id: &str,
        node_id: &str,
        state_value: PatrolReviewState,
        note: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().unwrap();
        let key = (task_id.to_string(), node_id.to_string());
        let current = state
            .candidates
            .get_mut(&key)
            .ok_or_else(|| DataError::NotFound(format!("patrol candidate {task_id}/{node_id}")))?;
        current.review_state = state_value;
        current.review_note = note.to_string();
        current.reviewed_at = Some(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::patrol::PatrolTaskRow;

    fn record(task_id: &str, status_class: &str) -> PatrolCandidateRecord {
        PatrolCandidateRecord {
            task_id: task_id.into(),
            node_id: String::new(),
            status_class: status_class.into(),
            statement: format!("stmt-{task_id}"),
            merged_source: None,
            merge_version: None,
            depends_on: Vec::new(),
            first_seen_at: 0.0,
            last_seen_at: 0.0,
            seen_count: 1,
            status_history: vec![PatrolStatusChange {
                status: status_class.into(),
                at: 0.0,
            }],
            review_state: PatrolReviewState::Pending,
            review_note: String::new(),
            reviewed_at: None,
        }
    }

    #[tokio::test]
    async fn upsert_dedupes_and_bumps_seen_count() {
        let repo = MockPatrolRepo::new();
        let first = repo
            .upsert_patrol_candidate(&record("L-a", "merged"), 10.0)
            .await
            .unwrap();
        assert!(first.is_new);
        let second = repo
            .upsert_patrol_candidate(&record("L-a", "merged"), 20.0)
            .await
            .unwrap();
        assert!(!second.is_new);
        assert!(!second.status_changed);
        let stored = repo.get("L-a", "").unwrap();
        assert_eq!(stored.seen_count, 2);
        assert_eq!(stored.last_seen_at, 20.0);
        assert_eq!(repo.len(), 1);
    }

    #[tokio::test]
    async fn status_upgrade_keeps_history() {
        let repo = MockPatrolRepo::new();
        repo.upsert_patrol_candidate(&record("L-a", "preflight_passed"), 10.0)
            .await
            .unwrap();
        let outcome = repo
            .upsert_patrol_candidate(&record("L-a", "merged"), 20.0)
            .await
            .unwrap();
        assert!(outcome.status_changed);
        assert_eq!(outcome.previous_status.as_deref(), Some("preflight_passed"));
        let stored = repo.get("L-a", "").unwrap();
        assert_eq!(stored.status_class, "merged");
        assert_eq!(stored.status_history.len(), 2);
        assert_eq!(stored.status_history[0].status, "preflight_passed");
        assert_eq!(stored.status_history[1].status, "merged");
    }

    #[tokio::test]
    async fn review_persists_and_survives_rerun() {
        let repo = MockPatrolRepo::new();
        repo.upsert_patrol_candidate(&record("L-a", "merged"), 10.0)
            .await
            .unwrap();
        repo.record_patrol_review(
            "L-a",
            "",
            PatrolReviewState::Reviewed,
            "scope confirmed",
            30.0,
        )
        .await
        .unwrap();
        // A re-run must not reset the review conclusion.
        repo.upsert_patrol_candidate(&record("L-a", "merged"), 40.0)
            .await
            .unwrap();
        let stored = repo.get("L-a", "").unwrap();
        assert_eq!(stored.review_state, PatrolReviewState::Reviewed);
        assert_eq!(stored.review_note, "scope confirmed");
        assert_eq!(stored.reviewed_at, Some(30.0));
    }

    #[tokio::test]
    async fn review_unknown_candidate_is_not_found() {
        let repo = MockPatrolRepo::new();
        let err = repo
            .record_patrol_review("L-missing", "", PatrolReviewState::Reviewed, "", 1.0)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::NotFound(_)));
    }

    #[tokio::test]
    async fn snapshot_round_trips() {
        let snapshot = PatrolSnapshotInput {
            tasks: vec![PatrolTaskRow {
                task_id: "L-a".into(),
                frozen_statement: "stmt".into(),
                status: "MERGED".into(),
                merged_source: None,
                merge_version: None,
            }],
            nodes: Vec::new(),
        };
        let repo = MockPatrolRepo::with_snapshot(snapshot.clone());
        assert_eq!(repo.patrol_snapshot().await.unwrap(), snapshot);
    }
}
