//! #642: result patrol persistence — candidate upsert with dedupe, status
//! upgrade history, and review-conclusion recording. The patrol never
//! stores member identity (issue #642 item 6).

use super::*;
use async_trait::async_trait;
use pm_domain::patrol::{
    PatrolCandidateRecord, PatrolNodeRow, PatrolReviewState, PatrolSnapshotInput,
    PatrolStatusChange, PatrolTaskRow, PatrolUpsertOutcome,
};
use sqlx::Row;

#[async_trait]
pub trait PatrolRepository: Send + Sync {
    /// Full scan input: every task's frozen proposition and every node's
    /// statement/status/dependencies (issue #642 item 1).
    async fn patrol_snapshot(&self) -> Result<PatrolSnapshotInput, DataError>;

    /// Upsert one candidate. A re-seen candidate updates `last_seen_at` and
    /// bumps `seen_count` instead of duplicating the row (issue #642
    /// acceptance: re-running the patrol produces no duplicate candidates);
    /// a status-class change appends to `status_history` (issue #642
    /// acceptance: an upgraded record keeps its change history). Review
    /// fields are never touched here.
    async fn upsert_patrol_candidate(
        &self,
        candidate: &PatrolCandidateRecord,
        now: f64,
    ) -> Result<PatrolUpsertOutcome, DataError>;

    /// Batch upsert: folds every scanned candidate into one write
    /// transaction so a patrol run costs one round-trip instead of one
    /// transaction per candidate (issue #660 review). Same per-candidate
    /// semantics as [`PatrolRepository::upsert_patrol_candidate`], in input
    /// order.
    async fn upsert_patrol_candidates(
        &self,
        candidates: &[PatrolCandidateRecord],
        now: f64,
    ) -> Result<Vec<PatrolUpsertOutcome>, DataError>;

    /// Persisted candidates ordered by status class then ids (queue slice).
    async fn list_patrol_candidates(&self) -> Result<Vec<PatrolCandidateRecord>, DataError>;

    /// Record a human review conclusion on one candidate (issue #642 item 5).
    async fn record_patrol_review(
        &self,
        task_id: &str,
        node_id: &str,
        state: PatrolReviewState,
        note: &str,
        now: f64,
    ) -> Result<(), DataError>;
}

// Only completed statuses can produce patrol candidates, so merged_source
// (potentially megabytes of Lean source) is fetched for those alone;
// in-flight tasks keep the column NULL (issue #660 review: no bulk loads
// of unfinished sources).
const PATROL_TASKS: &str = "SELECT task_id, frozen_statement, status, \
     CASE WHEN status IN ('MERGED', 'PREFLIGHT_PASSED', 'GOLDBACH_PROVED') \
          THEN merged_source END AS merged_source, \
     merge_version FROM tasks ORDER BY task_id";
const PATROL_NODES: &str = "SELECT n.node_id, n.task_id, n.statement, n.status, n.depends_on, \
     (n.verified_body IS NOT NULL AND btrim(n.verified_body) <> '') AS has_verified_body, \
     COALESCE((SELECT json_agg(e.child_id ORDER BY e.child_id)::text FROM node_edges e \
          WHERE e.task_id = n.task_id AND e.parent_id = n.node_id), '[]') AS children \
     FROM nodes n ORDER BY n.seq";
// FOR UPDATE serializes concurrent upserts of the same candidate so two
// patrol runs cannot append conflicting status_history entries (issue #660
// review: lost-write race on the history trail).
const PATROL_SELECT_ONE: &str = "SELECT task_id, node_id, status_class, statement, merged_source, \
     merge_version, depends_on, first_seen_at, last_seen_at, seen_count, status_history, \
     review_state, review_note, reviewed_at \
     FROM patrol_candidates WHERE task_id = $1 AND node_id = $2 FOR UPDATE";
const PATROL_SELECT_ALL: &str = "SELECT task_id, node_id, status_class, statement, merged_source, \
     merge_version, depends_on, first_seen_at, last_seen_at, seen_count, status_history, \
     review_state, review_note, reviewed_at \
     FROM patrol_candidates ORDER BY status_class, task_id, node_id";
// ON CONFLICT DO NOTHING turns the insert into a safe probe: concurrent
// scans of the same new candidate cannot collide on the primary key
// (issue #660 review: 23505 race). A zero-row result means another run got
// there first and the caller falls through to the locked update path.
const PATROL_INSERT: &str = "INSERT INTO patrol_candidates \
     (task_id, node_id, status_class, statement, merged_source, merge_version, depends_on, \
      first_seen_at, last_seen_at, seen_count, status_history, review_state, review_note, reviewed_at) \
     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) \
     ON CONFLICT (task_id, node_id) DO NOTHING";
const PATROL_UPDATE: &str = "UPDATE patrol_candidates SET status_class = $3, statement = $4, \
     merged_source = $5, merge_version = $6, depends_on = $7, last_seen_at = $8, \
     seen_count = seen_count + 1, status_history = $9 \
     WHERE task_id = $1 AND node_id = $2";
const PATROL_REVIEW: &str = "UPDATE patrol_candidates SET review_state = $3, review_note = $4, \
     reviewed_at = $5 WHERE task_id = $1 AND node_id = $2";

fn parse_string_array(raw: &str) -> Result<Vec<String>, DataError> {
    let value: Vec<String> = serde_json::from_str(raw)
        .map_err(|e| DataError::Decode(format!("patrol string array: {e}")))?;
    Ok(value)
}

fn parse_status_history(raw: &str) -> Result<Vec<PatrolStatusChange>, DataError> {
    let value: Vec<PatrolStatusChange> = serde_json::from_str(raw)
        .map_err(|e| DataError::Decode(format!("patrol status_history: {e}")))?;
    Ok(value)
}

impl DecodeRow for PatrolCandidateRecord {
    fn decode(row: &sqlx::postgres::PgRow) -> Result<Self, DataError> {
        let depends_on: String = row.try_get("depends_on")?;
        let status_history: String = row.try_get("status_history")?;
        let review_state: String = row.try_get("review_state")?;
        Ok(Self {
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            status_class: row.try_get("status_class")?,
            statement: row.try_get("statement")?,
            merged_source: row.try_get("merged_source")?,
            merge_version: row.try_get("merge_version")?,
            depends_on: parse_string_array(&depends_on)?,
            first_seen_at: row.try_get("first_seen_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
            seen_count: row.try_get("seen_count")?,
            status_history: parse_status_history(&status_history)?,
            review_state: PatrolReviewState::parse(&review_state).ok_or_else(|| {
                DataError::Decode(format!("unknown patrol review state {review_state}"))
            })?,
            review_note: row.try_get("review_note")?,
            reviewed_at: row.try_get("reviewed_at")?,
        })
    }
}

#[async_trait]
impl PatrolRepository for PgRepositories {
    async fn patrol_snapshot(&self) -> Result<PatrolSnapshotInput, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let task_rows = sqlx::query(PATROL_TASKS).fetch_all(&mut *tx).await?;
        let tasks = task_rows
            .iter()
            .map(|row| -> Result<PatrolTaskRow, DataError> {
                Ok(PatrolTaskRow {
                    task_id: row.try_get("task_id")?,
                    frozen_statement: row.try_get("frozen_statement")?,
                    status: row.try_get("status")?,
                    merged_source: row.try_get("merged_source")?,
                    merge_version: row.try_get("merge_version")?,
                })
            })
            .collect::<Result<Vec<_>, DataError>>()?;
        let node_rows = sqlx::query(PATROL_NODES).fetch_all(&mut *tx).await?;
        let nodes = node_rows
            .iter()
            .map(|row| -> Result<PatrolNodeRow, DataError> {
                let depends_on: String = row.try_get("depends_on")?;
                let children: String = row.try_get("children")?;
                Ok(PatrolNodeRow {
                    task_id: row.try_get("task_id")?,
                    node_id: row.try_get("node_id")?,
                    statement: row.try_get("statement")?,
                    status: row.try_get("status")?,
                    depends_on: parse_string_array(&depends_on)?,
                    children: parse_string_array(&children)?,
                    has_verified_body: row.try_get("has_verified_body")?,
                })
            })
            .collect::<Result<Vec<_>, DataError>>()?;
        tx.commit().await?;
        Ok(PatrolSnapshotInput { tasks, nodes })
    }

    async fn upsert_patrol_candidate(
        &self,
        candidate: &PatrolCandidateRecord,
        now: f64,
    ) -> Result<PatrolUpsertOutcome, DataError> {
        // One candidate is the batch case with a single element: same
        // transaction, same concurrency contract.
        let mut outcomes =
            self.upsert_patrol_candidates(std::slice::from_ref(candidate), now)
                .await?;
        Ok(outcomes.swap_remove(0))
    }

    async fn upsert_patrol_candidates(
        &self,
        candidates: &[PatrolCandidateRecord],
        now: f64,
    ) -> Result<Vec<PatrolUpsertOutcome>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let mut outcomes = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let depends_json = serde_json::to_string(&candidate.depends_on)
                .map_err(|e| DataError::Query(format!("patrol depends encode: {e}")))?;
            let history_json = serde_json::to_string(&candidate.status_history)
                .map_err(|e| DataError::Query(format!("patrol history encode: {e}")))?;
            // Probe insert: ON CONFLICT DO NOTHING keeps concurrent scans of
            // the same new candidate off the primary key (issue #660 review:
            // 23505 race). One affected row means this run created it.
            let inserted = sqlx::query(PATROL_INSERT)
                .bind(&candidate.task_id)
                .bind(&candidate.node_id)
                .bind(&candidate.status_class)
                .bind(&candidate.statement)
                .bind(&candidate.merged_source)
                .bind(candidate.merge_version)
                .bind(&depends_json)
                .bind(now)
                .bind(now)
                .bind(1_i32)
                .bind(&history_json)
                .bind(PatrolReviewState::Pending.as_str())
                .bind("")
                .bind(Option::<f64>::None)
                .execute(&mut *tx)
                .await?;
            if inserted.rows_affected() > 0 {
                outcomes.push(PatrolUpsertOutcome {
                    is_new: true,
                    status_changed: false,
                    previous_status: None,
                });
                continue;
            }
            // The row already exists (previous run, or a concurrent scan won
            // the probe): lock it with FOR UPDATE so the history append below
            // reads the latest committed state and concurrent upserts
            // serialize without lost status transitions (issue #660 review).
            let current: Option<PatrolCandidateRecord> = optional(
                &mut tx,
                sqlx::query(PATROL_SELECT_ONE)
                    .bind(&candidate.task_id)
                    .bind(&candidate.node_id),
            )
            .await?;
            let Some(current) = current else {
                // Unreachable in practice: the conflicting insert committed a
                // row this transaction can see. Stay defensive rather than
                // guess.
                tx.rollback().await?;
                return Err(DataError::NotFound(format!(
                    "patrol candidate {}/{} vanished during upsert",
                    candidate.task_id, candidate.node_id
                )));
            };
            let status_changed = current.status_class != candidate.status_class;
            let previous_status = status_changed.then(|| current.status_class.clone());
            let mut history = current.status_history;
            if status_changed {
                history.push(PatrolStatusChange {
                    status: candidate.status_class.clone(),
                    at: now,
                });
            }
            let history_json = serde_json::to_string(&history)
                .map_err(|e| DataError::Query(format!("patrol history encode: {e}")))?;
            sqlx::query(PATROL_UPDATE)
                .bind(&candidate.task_id)
                .bind(&candidate.node_id)
                .bind(&candidate.status_class)
                .bind(&candidate.statement)
                .bind(&candidate.merged_source)
                .bind(candidate.merge_version)
                .bind(&depends_json)
                .bind(now)
                .bind(&history_json)
                .execute(&mut *tx)
                .await?;
            outcomes.push(PatrolUpsertOutcome {
                is_new: false,
                status_changed,
                previous_status,
            });
        }
        tx.commit().await?;
        Ok(outcomes)
    }

    async fn list_patrol_candidates(&self) -> Result<Vec<PatrolCandidateRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = list(&mut tx, sqlx::query(PATROL_SELECT_ALL)).await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn record_patrol_review(
        &self,
        task_id: &str,
        node_id: &str,
        state: PatrolReviewState,
        note: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let result = sqlx::query(PATROL_REVIEW)
            .bind(task_id)
            .bind(node_id)
            .bind(state.as_str())
            .bind(note)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            tx.rollback().await?;
            return Err(DataError::NotFound(format!(
                "patrol candidate {task_id}/{node_id}"
            )));
        }
        tx.commit().await?;
        Ok(())
    }
}
