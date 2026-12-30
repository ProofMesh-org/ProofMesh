//! MVCC-safe incremental cache and singleflight coalescer for
//! `contribution_sessions` history.
//!
//! Correctness invariants (zero DDL / zero triggers):
//! 1. **Exact snapshot fast-path**: Two `REPEATABLE READ READ ONLY` transactions
//!    on the same database, postmaster, recovery state, relation OID/filenode,
//!    and bit-for-bit identical `pg_current_snapshot()` observe the exact same
//!    `contribution_sessions` rows and reuse the published `Arc<SessionRollup>`
//!    without reading session rows.
//! 2. **Monotonic `age(xmin)` incremental delta**: When a newer snapshot
//!    strictly dominates the cached snapshot (`visible(old) ⊆ visible(new)`,
//!    bounded well inside the 32-bit XID wraparound half-space), every row
//!    inserted or updated since `old` — including in-progress writers and
//!    subtransactions — has `xmin >= old.xmin`. Only complete, bounded ID lists
//!    and row counts can be used for patching. Deletions are
//!    detected with zero false negatives via `deleted = old_len + new_ids - total_rows`:
//!    any deletion falls back to a full reload.
//! 3. **Singleflight serialization**: At most one scan/refresh of
//!    `contribution_sessions` runs at a time across concurrent `/api/cluster/live`,
//!    `/api/leaderboard`, `/api/admin/overview`, and MCP `get_leaderboard` callers.
//!    Waiters re-check the published snapshot after the leader completes and hit
//!    the exact-snapshot path instead of executing redundant parallel scans.
//! 4. **Older `REPEATABLE READ` safety**: If a concurrent transaction started
//!    earlier than the cached snapshot, it releases the refresh lock immediately
//!    and performs a standalone read without mutating or rolling back the cache.
//! 5. **Retention**: Only a bounded history gets a mutable row index. Larger
//!    snapshots and overflowing deltas stream into exact output groups. An
//!    immutable publication can therefore exist without a mutable store.
//! 6. **Async runtime hygiene**: Cold/fallback full scans yield cooperatively
//!    every `YIELD_EVERY_ROWS` rows, and synchronous folding/materialization of
//!    large histories runs inside `tokio::task::spawn_blocking`.

mod fold;
mod refresh;
mod store;

use super::*;
use fold::{Metrics, Totals};
use refresh::{refresh_plan, Refresh};
use sqlx::{postgres::PgRow, Row};
use std::future::poll_fn;
use std::sync::{Arc, RwLock};
use store::{fold_store, scan_full_store, SessionsStore};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Upper bound on `(next.xmax - old.xmin)` so 32-bit `age(xmin)` stays far
/// below the 2^31 signed wraparound boundary.
const MAX_DELTA_XID_AGE: i64 = 1_i64 << 30;
/// About 18 MiB of fixed row fields, plus bounded indices and interned keys.
/// Larger histories publish only the grouped result and the latest ten.
const MAX_RETAINED_CACHED_SESSIONS: usize = 131_072;
const MAX_DELTA_ROWS: usize = 4_096;
/// Cooperatively yield to Tokio while streaming large full scans so buffered
/// TCP reads cannot starve async worker threads.
const YIELD_EVERY_ROWS: usize = 1_024;

const FULL_SESSIONS: &str = "
SELECT session_id, task_id, node_id, node_version, member_key, model_id, harness,
       active_seconds, verify_calls, compile_ms, saved_checkpoint,
       reported_input_tokens::text, reported_output_tokens::text,
       reported_total_tokens::text, outcome,
       CASE WHEN outcome IN ('VERIFIED','DECOMPOSED') THEN ended_at END AS ended_at
FROM contribution_sessions ORDER BY session_id LIMIT $1";

const DELTA_ROWS: &str = "
SELECT session_id, task_id, node_id, node_version, member_key, model_id, harness,
       active_seconds, verify_calls, compile_ms, saved_checkpoint,
       reported_input_tokens::text, reported_output_tokens::text,
       reported_total_tokens::text, outcome,
       CASE WHEN outcome IN ('VERIFIED','DECOMPOSED') THEN ended_at END AS ended_at
FROM contribution_sessions
WHERE session_id = ANY($1::bigint[])
ORDER BY session_id";

pub(in crate::repo) struct SessionsLoaded {
    pub sessions: Vec<ContributionSession>,
    pub session_rollup: Option<Arc<SessionRollup>>,
    pub usage: LiveUsage,
    pub active_seconds: f64,
    pub recent: Vec<RecentCompletionRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionScope {
    source: String,
    filenode: i64,
    snapshot_text: String,
    xmin: i64,
    xmax: i64,
    xip: Vec<i64>,
}

#[derive(Debug, Default)]
pub(super) struct SessionsCache {
    published: RwLock<Option<Arc<PublishedSessions>>>,
    refresh: tokio::sync::Mutex<Option<SessionsStore>>,
    #[cfg(test)]
    stats: CacheStats,
    #[cfg(test)]
    row_limit: Option<usize>,
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct CacheStats {
    pub full_scans: AtomicUsize,
    pub grouped_scans: AtomicUsize,
    pub delta_scans: AtomicUsize,
    pub delta_patches: AtomicUsize,
    pub exact_hits: AtomicUsize,
}

#[derive(Debug, Clone)]
struct PublishedSessions {
    count: usize,
    scope: SessionScope,
    active_seconds: Result<f64, ()>,
    usage: Result<LiveUsage, &'static str>,
    recent: Vec<RecentCompletionRecord>,
    rollup: Arc<SessionRollup>,
}

impl PublishedSessions {
    fn to_loaded(
        &self,
        dashboard: bool,
        raw_sessions: Option<Vec<ContributionSession>>,
    ) -> Result<SessionsLoaded, DataError> {
        let active_seconds = self
            .active_seconds
            .map_err(|()| DataError::Query("query failed".into()))?;
        let (usage, recent) = if dashboard {
            let usage = self
                .usage
                .clone()
                .map_err(|name| DataError::Decode(format!("invalid token count in {name}")))?;
            (usage, self.recent.clone())
        } else {
            (LiveUsage::default(), Vec::new())
        };
        let (sessions, session_rollup) = match raw_sessions {
            Some(sessions) => (sessions, None),
            None => (Vec::new(), Some(Arc::clone(&self.rollup))),
        };
        Ok(SessionsLoaded {
            sessions,
            session_rollup,
            usage,
            active_seconds,
            recent,
        })
    }
}

struct DecodedRow {
    session_id: i64,
    task_id: String,
    node_id: String,
    node_version: i32,
    member_key: String,
    model_id: String,
    harness: String,
    metrics: Metrics,
    saved_checkpoint: bool,
    outcome: String,
    ended_at: Option<f64>,
}

impl DecodedRow {
    fn to_raw(&self) -> ContributionSession {
        ContributionSession {
            task_id: self.task_id.clone(),
            node_id: self.node_id.clone(),
            node_version: self.node_version,
            member_key: self.member_key.clone(),
            model_id: self.model_id.clone(),
            harness: self.harness.clone(),
            active_seconds: self.metrics.active_seconds,
            verify_calls: self.metrics.verify_calls,
            compile_ms: self.metrics.compile_ms,
            saved_checkpoint: self.saved_checkpoint,
            reported_input_tokens: self.metrics.reported_input_tokens,
            reported_output_tokens: self.metrics.reported_output_tokens,
            reported_total_tokens: self.metrics.reported_total_tokens,
            outcome: self.outcome.clone(),
        }
    }

    fn from_pg(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            session_id: row.try_get("session_id")?,
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            node_version: row.try_get("node_version")?,
            member_key: row.try_get("member_key")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            metrics: Metrics::from_pg(row)?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            outcome: row.try_get("outcome")?,
            ended_at: row.try_get("ended_at")?,
        })
    }
}

// Explicit legacy projections return all sessions to their caller. Never
// retain those rows in the published result, even when the index is absent.
async fn materialize_raw(
    db: &mut PgConnection,
    slot: &mut Option<SessionsStore>,
) -> Result<Vec<ContributionSession>, DataError> {
    if let Some(store) = slot.take() {
        let (store, raw) = tokio::task::spawn_blocking(move || {
            let raw = store.materialize_raw();
            (store, raw)
        })
        .await
        .map_err(|_| {
            DataError::Unavailable("contribution session materialization interrupted".into())
        })?;
        *slot = Some(store);
        return Ok(raw);
    }
    let mut raw = Vec::new();
    let mut rows = sqlx::query(FULL_SESSIONS).bind(None::<i64>).fetch(db);
    while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        raw.push(DecodedRow::from_pg(&row?)?.to_raw());
        if raw.len().is_multiple_of(YIELD_EVERY_ROWS) {
            tokio::task::yield_now().await;
        }
    }
    Ok(raw)
}

impl SessionsCache {
    fn current_published(&self) -> Option<Arc<PublishedSessions>> {
        self.published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_published(&self, next: Arc<PublishedSessions>) {
        *self.published.write().unwrap_or_else(|e| e.into_inner()) = Some(next);
    }

    fn limit(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = self.row_limit {
            return limit;
        }
        MAX_RETAINED_CACHED_SESSIONS
    }

    pub(in crate::repo) async fn load(
        &self,
        db: &mut PgConnection,
        dashboard: bool,
        include_raw_sessions: bool,
    ) -> Result<SessionsLoaded, DataError> {
        let current = SessionScope::read(db).await?;
        if !include_raw_sessions {
            if let Some(hit) = self
                .current_published()
                .filter(|p| p.scope.same_snapshot(&current))
            {
                #[cfg(test)]
                self.stats.exact_hits.fetch_add(1, Ordering::Relaxed);
                return hit.to_loaded(dashboard, None);
            }
        }

        // Recheck publication after waiting, including rollup-only snapshots.
        let mut guard = self.refresh.lock().await;
        let limit = self.limit();
        let mut plan = Refresh::Rebuild;
        if let Some(previous) = self.current_published() {
            if previous.scope.same_snapshot(&current) {
                #[cfg(test)]
                self.stats.exact_hits.fetch_add(1, Ordering::Relaxed);
                plan = Refresh::Unchanged;
            } else if previous.scope.can_delta_to(&current) {
                #[cfg(test)]
                self.stats.delta_scans.fetch_add(1, Ordering::Relaxed);
                plan = refresh_plan(db, &previous, &current, guard.as_ref(), limit).await?;
            } else if previous.scope.source == current.source
                && previous.scope.filenode == current.filenode
            {
                // Older or incomparable snapshot: never roll the cache back or
                // build a second indexed store beside the published one.
                drop(guard);
                let (published, raw) = fold::stream_grouped(db, include_raw_sessions).await?;
                return published.to_loaded(dashboard, raw);
            }

            if plan == Refresh::Unchanged {
                let published = if previous.scope.same_snapshot(&current) {
                    previous
                } else {
                    if let Some(store) = guard.as_mut() {
                        store.scope = current.clone();
                    }
                    let next = Arc::new(PublishedSessions {
                        scope: current,
                        ..(*previous).clone()
                    });
                    self.set_published(Arc::clone(&next));
                    next
                };
                let raw = if include_raw_sessions {
                    Some(materialize_raw(db, &mut guard).await?)
                } else {
                    None
                };
                return published.to_loaded(dashboard, raw);
            }
        }

        if let Refresh::Patch(ids) = plan {
            let rows = sqlx::query(DELTA_ROWS)
                .bind(&ids)
                .fetch_all(&mut *db)
                .await?;
            if rows.len() == ids.len() {
                let decoded = rows
                    .iter()
                    .map(DecodedRow::from_pg)
                    .collect::<Result<_, _>>()?;
                #[cfg(test)]
                self.stats.delta_patches.fetch_add(1, Ordering::Relaxed);
                let store = guard.take().expect("patch requires indexed store");
                let (updated, published, raw) =
                    fold_store(store, Some((decoded, current)), include_raw_sessions).await?;
                *guard = Some(updated);
                self.set_published(Arc::clone(&published));
                return published.to_loaded(dashboard, raw);
            }
            plan = Refresh::Rebuild;
        }

        // Release the old index before allocating any replacement. Only the
        // immutable result remains available to readers of its exact snapshot.
        *guard = None;
        #[cfg(test)]
        self.stats.full_scans.fetch_add(1, Ordering::Relaxed);
        if plan == Refresh::Rebuild {
            if let Some(fresh) = scan_full_store(db, limit).await? {
                let (fresh, published, raw) = fold_store(fresh, None, include_raw_sessions).await?;
                *guard = Some(fresh);
                self.set_published(Arc::clone(&published));
                return published.to_loaded(dashboard, raw);
            }
        }
        #[cfg(test)]
        self.stats.grouped_scans.fetch_add(1, Ordering::Relaxed);
        let (published, raw) = fold::stream_grouped(db, include_raw_sessions).await?;
        self.set_published(Arc::clone(&published));
        published.to_loaded(dashboard, raw)
    }
}

impl LiveCache {
    pub(in crate::repo) async fn sessions(
        &self,
        db: &mut PgConnection,
        dashboard: bool,
        include_raw_sessions: bool,
    ) -> Result<SessionsLoaded, DataError> {
        self.sessions
            .load(db, dashboard, include_raw_sessions)
            .await
    }
}

#[cfg(test)]
mod tests;
