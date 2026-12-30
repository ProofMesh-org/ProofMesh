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
use super::*;
use fold::{Metrics, Totals};
use sqlx::{postgres::PgRow, Row};
use std::collections::HashMap;
use std::future::poll_fn;
use std::sync::{Arc, RwLock};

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
/// Offload numeric folding / raw materialization to `spawn_blocking` once the
/// history exceeds this row count.
const BLOCKING_FOLD_THRESHOLD: usize = 256;

const SESSION_SCOPE: &str = "
WITH snap AS MATERIALIZED (SELECT pg_current_snapshot() AS s)
SELECT concat_ws('/', current_database(), pg_postmaster_start_time(),
                 pg_is_in_recovery(), 'contribution_sessions'::regclass::oid,
                 pg_relation_filenode('contribution_sessions')),
       pg_relation_filenode('contribution_sessions')::bigint,
       s::text,
       pg_snapshot_xmin(s)::text::bigint,
       pg_snapshot_xmax(s)::text::bigint,
       coalesce(array(SELECT x::text::bigint FROM pg_snapshot_xip(s) AS x), '{}'::bigint[])
FROM snap";

// Scan the heap once. The narrow, spillable CTE has at most cap + 1 rows.
// Limit the array input itself: the extra ID signals an incomplete delta.
const DELTA_SCAN: &str = "
WITH cutoff AS MATERIALIZED (
    SELECT age($1::text::xid) AS max_age
), scanned AS MATERIALIZED (
    SELECT session_id, age(xmin) AS row_age
    FROM contribution_sessions LIMIT $3
)
SELECT cutoff.max_age,
       (SELECT count(*) FROM scanned),
       ARRAY(SELECT session_id FROM scanned WHERE row_age <= cutoff.max_age LIMIT $2),
       pg_relation_filenode('contribution_sessions')::bigint
FROM cutoff";

// A rollup without an ID index can still prove an unrelated database write
// left sessions untouched. Preserve the shared score cache's Arc in that case.
const ROLLUP_CHECK: &str = "
SELECT count(*), min(age(xmin)), age($1::text::xid),
       pg_relation_filenode('contribution_sessions')::bigint
FROM contribution_sessions";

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

impl SessionScope {
    async fn read(db: &mut PgConnection) -> Result<Self, DataError> {
        let (source, filenode, snapshot_text, xmin, xmax, mut xip): (
            String,
            i64,
            String,
            i64,
            i64,
            Vec<i64>,
        ) = sqlx::query_as(SESSION_SCOPE).fetch_one(db).await?;
        xip.sort_unstable();
        Ok(Self {
            source,
            filenode,
            snapshot_text,
            xmin,
            xmax,
            xip,
        })
    }

    fn same_snapshot(&self, other: &Self) -> bool {
        self.source == other.source
            && self.filenode == other.filenode
            && self.snapshot_text == other.snapshot_text
    }

    /// True iff `next` refers to the same physical relation and guarantees
    /// `visible_xids(self) ⊆ visible_xids(next)` with bounded XID distance so
    /// 32-bit `age(xmin) <= age(self.xmin)` catches every insert/update since `self`.
    fn can_delta_to(&self, next: &Self) -> bool {
        if self.source != next.source || self.filenode != next.filenode {
            return false;
        }
        if next.xmin < self.xmin || next.xmax < self.xmax {
            return false;
        }
        if next.xmax - self.xmin >= MAX_DELTA_XID_AGE {
            return false;
        }
        // Guard against special 32-bit XIDs (0=Invalid, 1=Bootstrap, 2=Frozen).
        if (self.xmin as u32) < 3 {
            return false;
        }
        // Every transaction still in-progress at `next` that started before
        // `self.xmax` must also have been in-progress at `self`.
        for &x in &next.xip {
            if x < self.xmax && self.xip.binary_search(&x).is_err() {
                return false;
            }
        }
        true
    }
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

#[derive(Debug, Default)]
struct StringInterner {
    values: Vec<String>,
    lookup: HashMap<String, u32>,
}

impl StringInterner {
    fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.lookup.get(value) {
            return id;
        }
        let id = u32::try_from(self.values.len()).expect("string interner overflow");
        let owned = value.to_owned();
        self.values.push(owned.clone());
        self.lookup.insert(owned, id);
        id
    }

    fn get(&self, id: u32) -> &str {
        &self.values[id as usize]
    }
}

#[derive(Debug, Clone)]
struct CompactSessionRow {
    session_id: i64,
    task_id: u32,
    node_id: u32,
    node_version: i32,
    member_key: u32,
    model_id: u32,
    harness: u32,
    outcome: u32,
    bucket_id: u32,
    metrics: Metrics,
    saved_checkpoint: bool,
    is_completion: bool,
    is_failed_false: bool,
    ended_at: Option<f64>,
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

#[derive(Debug)]
struct SessionsStore {
    replacements: usize,
    scope: SessionScope,
    strings: StringInterner,
    bucket_keys: Vec<(u32, u32, u32)>,
    bucket_index: HashMap<(u32, u32, u32), u32>,
    rows: Vec<CompactSessionRow>,
    row_index: HashMap<i64, usize>,
    checkpoint_refs: HashMap<(u32, u32, u32, i32), usize>,
    failed_false_refs: HashMap<(u32, u32, u32, i32), usize>,
}

impl SessionsStore {
    fn new(scope: SessionScope) -> Self {
        Self {
            scope,
            replacements: 0,
            strings: StringInterner::default(),
            bucket_keys: Vec::new(),
            bucket_index: HashMap::new(),
            rows: Vec::new(),
            row_index: HashMap::new(),
            checkpoint_refs: HashMap::new(),
            failed_false_refs: HashMap::new(),
        }
    }

    fn intern_bucket(&mut self, member: u32, model: u32, harness: u32) -> u32 {
        let key = (member, model, harness);
        if let Some(&id) = self.bucket_index.get(&key) {
            return id;
        }
        let id = u32::try_from(self.bucket_keys.len()).expect("bucket table overflow");
        self.bucket_keys.push(key);
        self.bucket_index.insert(key, id);
        id
    }

    fn adjust_refs(
        map: &mut HashMap<(u32, u32, u32, i32), usize>,
        key: (u32, u32, u32, i32),
        add: bool,
    ) {
        if add {
            *map.entry(key).or_insert(0) += 1;
        } else if let Some(count) = map.get_mut(&key) {
            if *count <= 1 {
                map.remove(&key);
            } else {
                *count -= 1;
            }
        }
    }

    fn encode_pg_row(&mut self, row: &PgRow) -> Result<CompactSessionRow, DataError> {
        let session_id: i64 = row.try_get("session_id")?;
        let task_id = self.strings.intern(row.try_get::<&str, _>("task_id")?);
        let node_id = self.strings.intern(row.try_get::<&str, _>("node_id")?);
        let node_version: i32 = row.try_get("node_version")?;
        let member_key = self.strings.intern(row.try_get::<&str, _>("member_key")?);
        let model_id = self.strings.intern(row.try_get::<&str, _>("model_id")?);
        let harness = self.strings.intern(row.try_get::<&str, _>("harness")?);
        let outcome_str = row.try_get::<&str, _>("outcome")?;
        let outcome = self.strings.intern(outcome_str);
        let is_completion = matches!(outcome_str, "VERIFIED" | "DECOMPOSED");
        let is_failed_false = outcome_str == "FAILED_FALSE";
        let bucket_id = self.intern_bucket(member_key, model_id, harness);
        Ok(CompactSessionRow {
            session_id,
            task_id,
            node_id,
            node_version,
            member_key,
            model_id,
            harness,
            outcome,
            bucket_id,
            metrics: Metrics::from_pg(row)?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            is_completion,
            is_failed_false,
            ended_at: row.try_get("ended_at")?,
        })
    }

    fn encode_decoded(&mut self, row: DecodedRow) -> CompactSessionRow {
        let task_id = self.strings.intern(&row.task_id);
        let node_id = self.strings.intern(&row.node_id);
        let member_key = self.strings.intern(&row.member_key);
        let model_id = self.strings.intern(&row.model_id);
        let harness = self.strings.intern(&row.harness);
        let is_completion = matches!(row.outcome.as_str(), "VERIFIED" | "DECOMPOSED");
        let is_failed_false = row.outcome == "FAILED_FALSE";
        let outcome = self.strings.intern(&row.outcome);
        let bucket_id = self.intern_bucket(member_key, model_id, harness);
        CompactSessionRow {
            session_id: row.session_id,
            task_id,
            node_id,
            node_version: row.node_version,
            member_key,
            model_id,
            harness,
            outcome,
            bucket_id,
            metrics: row.metrics,
            saved_checkpoint: row.saved_checkpoint,
            is_completion,
            is_failed_false,
            ended_at: row.ended_at,
        }
    }

    fn push_ordered(&mut self, compact: CompactSessionRow) {
        let ref_key = (
            compact.member_key,
            compact.task_id,
            compact.node_id,
            compact.node_version,
        );
        if compact.saved_checkpoint {
            Self::adjust_refs(&mut self.checkpoint_refs, ref_key, true);
        }
        if compact.is_failed_false {
            Self::adjust_refs(&mut self.failed_false_refs, ref_key, true);
        }
        let idx = self.rows.len();
        self.row_index.insert(compact.session_id, idx);
        self.rows.push(compact);
    }

    fn apply_delta(&mut self, rows: Vec<DecodedRow>, next_scope: SessionScope) {
        let mut needs_sort = false;
        for decoded in rows {
            let compact = self.encode_decoded(decoded);
            let new_ref = (
                compact.member_key,
                compact.task_id,
                compact.node_id,
                compact.node_version,
            );
            if let Some(&idx) = self.row_index.get(&compact.session_id) {
                self.replacements += 1;
                let old = &self.rows[idx];
                let old_ref = (old.member_key, old.task_id, old.node_id, old.node_version);
                if old.saved_checkpoint {
                    Self::adjust_refs(&mut self.checkpoint_refs, old_ref, false);
                }
                if old.is_failed_false {
                    Self::adjust_refs(&mut self.failed_false_refs, old_ref, false);
                }
                if compact.saved_checkpoint {
                    Self::adjust_refs(&mut self.checkpoint_refs, new_ref, true);
                }
                if compact.is_failed_false {
                    Self::adjust_refs(&mut self.failed_false_refs, new_ref, true);
                }
                self.rows[idx] = compact;
            } else {
                if self
                    .rows
                    .last()
                    .is_some_and(|last| compact.session_id < last.session_id)
                {
                    needs_sort = true;
                }
                self.push_ordered(compact);
            }
        }
        if needs_sort {
            self.rows.sort_by_key(|row| row.session_id);
            self.row_index.clear();
            for (idx, row) in self.rows.iter().enumerate() {
                self.row_index.insert(row.session_id, idx);
            }
        }
        self.scope = next_scope;
    }

    fn fold_published(&self) -> PublishedSessions {
        let mut totals = Totals::default();
        let mut recent = Vec::with_capacity(11);
        let mut bucket_stats = vec![SessionBucketRollup::default(); self.bucket_keys.len()];
        for (idx, row) in self.rows.iter().enumerate() {
            if row.is_completion {
                contribution::record_completion(&mut recent, row.ended_at, idx);
            }
            totals.add(&mut bucket_stats[row.bucket_id as usize], &row.metrics);
        }

        let recent_records: Vec<RecentCompletionRecord> = recent
            .into_iter()
            .map(|(ended_at, idx)| {
                let r = &self.rows[idx];
                RecentCompletionRecord {
                    node_id: self.strings.get(r.node_id).to_owned(),
                    task_id: self.strings.get(r.task_id).to_owned(),
                    member_key: self.strings.get(r.member_key).to_owned(),
                    model_id: self.strings.get(r.model_id).to_owned(),
                    harness: self.strings.get(r.harness).to_owned(),
                    outcome: self.strings.get(r.outcome).to_owned(),
                    ended_at: Some(ended_at),
                    active_seconds: r.metrics.active_seconds,
                    reported_total_tokens: r.metrics.reported_total_tokens,
                }
            })
            .collect();

        let mut buckets = Vec::with_capacity(bucket_stats.len());
        for (bucket_id, stats) in bucket_stats.into_iter().enumerate() {
            if stats.sessions == 0 {
                continue;
            }
            let (member_id, model_id, harness_id) = self.bucket_keys[bucket_id];
            buckets.push(SessionBucketRollup {
                member_key: self.strings.get(member_id).to_owned(),
                model_id: self.strings.get(model_id).to_owned(),
                harness: self.strings.get(harness_id).to_owned(),
                ..stats
            });
        }
        buckets.sort_by(|a, b| {
            a.member_key
                .cmp(&b.member_key)
                .then_with(|| a.model_id.cmp(&b.model_id))
                .then_with(|| a.harness.cmp(&b.harness))
        });

        let mut checkpoint_refs: Vec<SessionNodeRef> = self
            .checkpoint_refs
            .keys()
            .map(
                |&(member_id, task_id, node_id, node_version)| SessionNodeRef {
                    member_key: self.strings.get(member_id).to_owned(),
                    task_id: self.strings.get(task_id).to_owned(),
                    node_id: self.strings.get(node_id).to_owned(),
                    node_version,
                },
            )
            .collect();
        checkpoint_refs.sort();

        let mut failed_false_refs: Vec<SessionNodeRef> = self
            .failed_false_refs
            .keys()
            .map(
                |&(member_id, task_id, node_id, node_version)| SessionNodeRef {
                    member_key: self.strings.get(member_id).to_owned(),
                    task_id: self.strings.get(task_id).to_owned(),
                    node_id: self.strings.get(node_id).to_owned(),
                    node_version,
                },
            )
            .collect();
        failed_false_refs.sort();

        totals.publish(
            self.scope.clone(),
            buckets,
            checkpoint_refs,
            failed_false_refs,
            recent_records,
        )
    }

    fn materialize_raw(&self) -> Vec<ContributionSession> {
        self.rows
            .iter()
            .map(|r| ContributionSession {
                task_id: self.strings.get(r.task_id).to_owned(),
                node_id: self.strings.get(r.node_id).to_owned(),
                node_version: r.node_version,
                member_key: self.strings.get(r.member_key).to_owned(),
                model_id: self.strings.get(r.model_id).to_owned(),
                harness: self.strings.get(r.harness).to_owned(),
                active_seconds: r.metrics.active_seconds,
                verify_calls: r.metrics.verify_calls,
                compile_ms: r.metrics.compile_ms,
                saved_checkpoint: r.saved_checkpoint,
                reported_input_tokens: r.metrics.reported_input_tokens,
                reported_output_tokens: r.metrics.reported_output_tokens,
                reported_total_tokens: r.metrics.reported_total_tokens,
                outcome: self.strings.get(r.outcome).to_owned(),
            })
            .collect()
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

async fn scan_full_store(
    db: &mut PgConnection,
    limit: usize,
) -> Result<Option<SessionsStore>, DataError> {
    let mut store = SessionsStore::new(SessionScope {
        source: String::new(),
        filenode: 0,
        snapshot_text: String::new(),
        xmin: 0,
        xmax: 0,
        xip: Vec::new(),
    });
    let mut seen = 0usize;
    {
        let mut rows = sqlx::query(FULL_SESSIONS)
            .bind((limit + 1) as i64)
            .fetch(&mut *db);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            let row = row?;
            if seen == limit {
                return Ok(None);
            }
            let compact = store.encode_pg_row(&row)?;
            store.push_ordered(compact);
            seen += 1;
            if seen.is_multiple_of(YIELD_EVERY_ROWS) {
                tokio::task::yield_now().await;
            }
        }
    }
    // Read scope AFTER FULL_SESSIONS acquires AccessShareLock on contribution_sessions.
    store.scope = SessionScope::read(db).await?;
    Ok(Some(store))
}

async fn fold_store(
    mut store: SessionsStore,
    patch: Option<(Vec<DecodedRow>, SessionScope)>,
    include_raw_sessions: bool,
) -> Result<
    (
        SessionsStore,
        Arc<PublishedSessions>,
        Option<Vec<ContributionSession>>,
    ),
    DataError,
> {
    let work = store.rows.len() + patch.as_ref().map_or(0, |(rows, _)| rows.len());
    let fold = move || {
        if let Some((decoded, next_scope)) = patch {
            store.apply_delta(decoded, next_scope);
        }
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        (store, published, raw)
    };
    if work < BLOCKING_FOLD_THRESHOLD {
        return Ok(fold());
    }
    tokio::task::spawn_blocking(fold)
        .await
        .map_err(|_| DataError::Unavailable("contribution session fold interrupted".into()))
}

#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    Unchanged,
    Patch(Vec<i64>),
    Rebuild,
    Stream,
}

impl SessionsStore {
    fn plan(&self, limit: usize, total: i64, changed: Vec<i64>) -> Refresh {
        if changed.len() > MAX_DELTA_ROWS || total > limit as i64 {
            return Refresh::Stream;
        }
        // session_id is the PK, so every changed ID is distinct.
        let inserts = changed
            .iter()
            .filter(|id| !self.row_index.contains_key(id))
            .count();
        if self.rows.len() + inserts != total as usize {
            return Refresh::Rebuild;
        }
        if changed.is_empty() {
            return Refresh::Unchanged;
        }
        // Reclaim obsolete interned strings and bucket keys under repeated edits.
        if self.replacements + changed.len() - inserts > limit {
            return Refresh::Rebuild;
        }
        Refresh::Patch(changed)
    }
}

async fn refresh_plan(
    db: &mut PgConnection,
    previous: &PublishedSessions,
    current: &SessionScope,
    store: Option<&SessionsStore>,
    limit: usize,
) -> Result<Refresh, DataError> {
    let cutoff = (previous.scope.xmin as u32).to_string();
    let valid = |age: i32, file| {
        (0..MAX_DELTA_XID_AGE).contains(&i64::from(age)) && file == current.filenode
    };
    if let Some(store) = store {
        let (age, total, ids, file): (i32, i64, Vec<i64>, i64) = sqlx::query_as(DELTA_SCAN)
            .bind(cutoff)
            .bind((MAX_DELTA_ROWS + 1) as i64)
            .bind((limit + 1) as i64)
            .fetch_one(db)
            .await?;
        if valid(age, file) {
            return Ok(store.plan(limit, total, ids));
        }
        return Ok(Refresh::Stream);
    }

    let (total, youngest, age, file): (i64, Option<i32>, i32, i64) = sqlx::query_as(ROLLUP_CHECK)
        .bind(cutoff)
        .fetch_one(db)
        .await?;
    if valid(age, file) && total == previous.count as i64 && youngest.is_none_or(|a| a > age) {
        Ok(Refresh::Unchanged)
    } else if total > limit as i64 {
        Ok(Refresh::Stream)
    } else {
        Ok(Refresh::Rebuild)
    }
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
