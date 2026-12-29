//! MVCC-safe incremental cache and singleflight coalescer for
//! `contribution_sessions` history.
//!
//! Correctness invariants (zero DDL / zero triggers):
//! 1. **Exact snapshot fast-path**: Two `REPEATABLE READ READ ONLY` transactions
//!    on the same database, postmaster, recovery state, relation OID/filenode,
//!    and bit-for-bit identical `pg_current_snapshot()` observe the exact same
//!    `contribution_sessions` rows and reuse the published `Arc<SessionRollup>`
//!    with zero table scans and zero heap allocations.
//! 2. **Monotonic `age(xmin)` incremental delta**: When a newer snapshot
//!    strictly dominates the cached snapshot (`visible(old) ⊆ visible(new)`,
//!    bounded well inside the 32-bit XID wraparound half-space), every row
//!    inserted or updated since `old` — including in-progress writers and
//!    subtransactions — has `xmin >= old.xmin` and is returned by one PG-side
//!    `age(xmin) <= age(old.xmin)` pass alongside `count(*)`. Deletions are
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
//! 5. **Async runtime hygiene**: Cold/fallback full scans yield cooperatively
//!    every `YIELD_EVERY_ROWS` rows, and synchronous folding/materialization of
//!    large histories runs inside `tokio::task::spawn_blocking`.

use super::*;
use sqlx::{postgres::PgRow, Row};
use std::collections::{HashMap, HashSet};
use std::future::poll_fn;
use std::sync::{Arc, RwLock};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Upper bound on `(next.xmax - old.xmin)` so 32-bit `age(xmin)` stays far
/// below the 2^31 signed wraparound boundary.
const MAX_DELTA_XID_AGE: i64 = 1_i64 << 30;
/// If a single refresh modifies more than this many sessions, prefer a single
/// sequential full reload over a large PK `ANY($1)` fetch.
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

const DELTA_SCAN: &str = "
WITH cutoff AS MATERIALIZED (
    SELECT age($1::text::xid) AS max_age
), stats AS (
    SELECT
        count(*)::bigint AS total_rows,
        coalesce(
            array_agg(session_id) FILTER (
                WHERE cutoff.max_age >= 0
                  AND cutoff.max_age < 1073741824
                  AND age(xmin) <= cutoff.max_age
            ),
            '{}'::bigint[]
        ) AS changed_ids
    FROM contribution_sessions, cutoff
)
SELECT cutoff.max_age,
       stats.total_rows,
       stats.changed_ids,
       pg_relation_filenode('contribution_sessions')::bigint AS filenode
FROM cutoff, stats";

const FULL_SESSIONS: &str = "
SELECT session_id, task_id, node_id, node_version, member_key, model_id, harness,
       active_seconds, verify_calls, compile_ms, saved_checkpoint,
       reported_input_tokens::text, reported_output_tokens::text,
       reported_total_tokens::text, outcome,
       CASE WHEN outcome IN ('VERIFIED','DECOMPOSED') THEN ended_at END AS ended_at
FROM contribution_sessions ORDER BY session_id";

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
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct CacheStats {
    pub full_scans: AtomicUsize,
    pub delta_scans: AtomicUsize,
    pub delta_patches: AtomicUsize,
    pub exact_hits: AtomicUsize,
}

#[derive(Debug, Clone)]
struct PublishedSessions {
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
    active_seconds: f64,
    verify_calls: i32,
    compile_ms: i64,
    saved_checkpoint: bool,
    is_completion: bool,
    is_failed_false: bool,
    ended_at: Option<f64>,
    reported_input_tokens: u128,
    reported_output_tokens: u128,
    reported_total_tokens: u128,
}

struct DecodedRow {
    session_id: i64,
    task_id: String,
    node_id: String,
    node_version: i32,
    member_key: String,
    model_id: String,
    harness: String,
    active_seconds: f64,
    verify_calls: i32,
    compile_ms: i64,
    saved_checkpoint: bool,
    reported_input_tokens: u128,
    reported_output_tokens: u128,
    reported_total_tokens: u128,
    outcome: String,
    ended_at: Option<f64>,
}

impl DecodedRow {
    fn from_pg(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            session_id: row.try_get("session_id")?,
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            node_version: row.try_get("node_version")?,
            member_key: row.try_get("member_key")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            active_seconds: row.try_get("active_seconds")?,
            verify_calls: row.try_get("verify_calls")?,
            compile_ms: row.try_get("compile_ms")?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            reported_input_tokens: rows::token_count(row, "reported_input_tokens")?,
            reported_output_tokens: rows::token_count(row, "reported_output_tokens")?,
            reported_total_tokens: rows::token_count(row, "reported_total_tokens")?,
            outcome: row.try_get("outcome")?,
            ended_at: row.try_get("ended_at")?,
        })
    }
}

#[derive(Debug)]
struct SessionsStore {
    scope: SessionScope,
    strings: StringInterner,
    bucket_keys: Vec<(u32, u32, u32)>,
    bucket_index: HashMap<(u32, u32, u32), u32>,
    rows: Vec<CompactSessionRow>,
    row_index: HashMap<i64, usize>,
    checkpoint_refs: HashMap<(u32, u32, u32, i32), usize>,
    failed_false_refs: HashMap<(u32, u32, u32, i32), usize>,
}

#[derive(Default, Clone)]
struct BucketFold {
    sessions: usize,
    active_seconds: f64,
    verify_calls: i64,
    compile_ms: i128,
    reported_input_tokens: u128,
    reported_output_tokens: u128,
    reported_total_tokens: u128,
}

impl SessionsStore {
    fn new(scope: SessionScope) -> Self {
        Self {
            scope,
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
            active_seconds: row.try_get("active_seconds")?,
            verify_calls: row.try_get("verify_calls")?,
            compile_ms: row.try_get("compile_ms")?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            is_completion,
            is_failed_false,
            ended_at: row.try_get("ended_at")?,
            reported_input_tokens: rows::token_count(row, "reported_input_tokens")?,
            reported_output_tokens: rows::token_count(row, "reported_output_tokens")?,
            reported_total_tokens: rows::token_count(row, "reported_total_tokens")?,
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
            active_seconds: row.active_seconds,
            verify_calls: row.verify_calls,
            compile_ms: row.compile_ms,
            saved_checkpoint: row.saved_checkpoint,
            is_completion,
            is_failed_false,
            ended_at: row.ended_at,
            reported_input_tokens: row.reported_input_tokens,
            reported_output_tokens: row.reported_output_tokens,
            reported_total_tokens: row.reported_total_tokens,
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
        let mut active_seconds = 0.0_f64;
        let mut active_seconds_overflow = false;
        let mut usage = LiveUsage::default();
        let mut usage_overflow: Option<&'static str> = None;
        let mut recent: Vec<(f64, usize)> = Vec::with_capacity(11);
        let mut bucket_stats = vec![BucketFold::default(); self.bucket_keys.len()];
        let mut token_overflow = false;

        for (idx, row) in self.rows.iter().enumerate() {
            if !active_seconds_overflow {
                let next_sec = active_seconds + row.active_seconds;
                // Match PostgreSQL SUM(float8) on overflow of finite inputs.
                if next_sec.is_infinite()
                    && active_seconds.is_finite()
                    && row.active_seconds.is_finite()
                {
                    active_seconds_overflow = true;
                } else {
                    active_seconds = next_sec;
                }
            }
            if usage_overflow.is_none() {
                if let Some(v) = usage.proof_tokens.checked_add(row.reported_total_tokens) {
                    usage.proof_tokens = v;
                } else {
                    usage_overflow = Some("proof");
                }
            }
            if usage_overflow.is_none() {
                if let Some(v) = usage.input_tokens.checked_add(row.reported_input_tokens) {
                    usage.input_tokens = v;
                } else {
                    usage_overflow = Some("input");
                }
            }
            if usage_overflow.is_none() {
                if let Some(v) = usage.output_tokens.checked_add(row.reported_output_tokens) {
                    usage.output_tokens = v;
                } else {
                    usage_overflow = Some("output");
                }
            }
            if row.is_completion {
                contribution::record_completion(&mut recent, row.ended_at, idx);
            }
            let b = &mut bucket_stats[row.bucket_id as usize];
            b.sessions += 1;
            b.active_seconds += row.active_seconds;
            b.verify_calls += i64::from(row.verify_calls);
            b.compile_ms += i128::from(row.compile_ms);
            match b
                .reported_input_tokens
                .checked_add(row.reported_input_tokens)
            {
                Some(v) => b.reported_input_tokens = v,
                None => token_overflow = true,
            }
            match b
                .reported_output_tokens
                .checked_add(row.reported_output_tokens)
            {
                Some(v) => b.reported_output_tokens = v,
                None => token_overflow = true,
            }
            match b
                .reported_total_tokens
                .checked_add(row.reported_total_tokens)
            {
                Some(v) => b.reported_total_tokens = v,
                None => token_overflow = true,
            }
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
                    active_seconds: r.active_seconds,
                    reported_total_tokens: r.reported_total_tokens,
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
                sessions: stats.sessions,
                active_seconds: stats.active_seconds,
                verify_calls: stats.verify_calls,
                compile_ms: stats.compile_ms,
                reported_input_tokens: stats.reported_input_tokens,
                reported_output_tokens: stats.reported_output_tokens,
                reported_total_tokens: stats.reported_total_tokens,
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

        PublishedSessions {
            scope: self.scope.clone(),
            active_seconds: if active_seconds_overflow {
                Err(())
            } else {
                Ok(active_seconds)
            },
            usage: match usage_overflow {
                Some(col) => Err(col),
                None => Ok(usage),
            },
            recent: recent_records,
            rollup: Arc::new(SessionRollup {
                buckets,
                checkpoint_refs,
                failed_false_refs,
                token_overflow,
            }),
        }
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
                active_seconds: r.active_seconds,
                verify_calls: r.verify_calls,
                compile_ms: r.compile_ms,
                saved_checkpoint: r.saved_checkpoint,
                reported_input_tokens: r.reported_input_tokens,
                reported_output_tokens: r.reported_output_tokens,
                reported_total_tokens: r.reported_total_tokens,
                outcome: self.strings.get(r.outcome).to_owned(),
            })
            .collect()
    }
}

async fn scan_full_store(db: &mut PgConnection) -> Result<SessionsStore, DataError> {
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
        let mut rows = sqlx::query(FULL_SESSIONS).fetch(&mut *db);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            let row = row?;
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
    Ok(store)
}

async fn fold_store(
    store: SessionsStore,
    include_raw_sessions: bool,
) -> Result<
    (
        SessionsStore,
        Arc<PublishedSessions>,
        Option<Vec<ContributionSession>>,
    ),
    DataError,
> {
    if store.rows.len() < BLOCKING_FOLD_THRESHOLD {
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        return Ok((store, published, raw));
    }
    tokio::task::spawn_blocking(move || {
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        (store, published, raw)
    })
    .await
    .map_err(|_| DataError::Unavailable("contribution session fold interrupted".into()))
}

async fn apply_delta_and_fold(
    mut store: SessionsStore,
    decoded: Vec<DecodedRow>,
    next_scope: SessionScope,
    include_raw_sessions: bool,
) -> Result<
    (
        SessionsStore,
        Arc<PublishedSessions>,
        Option<Vec<ContributionSession>>,
    ),
    DataError,
> {
    if store.rows.len() < BLOCKING_FOLD_THRESHOLD {
        store.apply_delta(decoded, next_scope);
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        return Ok((store, published, raw));
    }
    tokio::task::spawn_blocking(move || {
        store.apply_delta(decoded, next_scope);
        let published = Arc::new(store.fold_published());
        let raw = include_raw_sessions.then(|| store.materialize_raw());
        (store, published, raw)
    })
    .await
    .map_err(|_| DataError::Unavailable("contribution session delta fold interrupted".into()))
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

    pub(in crate::repo) async fn load(
        &self,
        db: &mut PgConnection,
        dashboard: bool,
        include_raw_sessions: bool,
    ) -> Result<SessionsLoaded, DataError> {
        // Fast-path: when a warm published snapshot exists and matches this
        // transaction's exact MVCC snapshot, return immediately without
        // acquiring the refresh mutex or scanning `contribution_sessions`.
        let mut scope = if let Some(published) = self.current_published() {
            let current = SessionScope::read(db).await?;
            if published.scope.same_snapshot(&current) && !include_raw_sessions {
                #[cfg(test)]
                self.stats.exact_hits.fetch_add(1, Ordering::Relaxed);
                return published.to_loaded(dashboard, None);
            }
            Some(current)
        } else {
            None
        };

        // Singleflight serialization across all concurrent dashboard,
        // leaderboard, admin overview, and MCP callers.
        let mut guard = self.refresh.lock().await;

        // Re-check after acquiring the singleflight lock: another caller may
        // have just warmed or refreshed the cache to our exact snapshot.
        if let Some(store) = guard.as_mut() {
            let current = match scope.take() {
                Some(s) => s,
                None => SessionScope::read(db).await?,
            };
            if store.scope.same_snapshot(&current) {
                #[cfg(test)]
                self.stats.exact_hits.fetch_add(1, Ordering::Relaxed);
                let published = self
                    .current_published()
                    .filter(|p| p.scope.same_snapshot(&current))
                    .unwrap_or_else(|| {
                        let rebuilt = Arc::new(store.fold_published());
                        self.set_published(Arc::clone(&rebuilt));
                        rebuilt
                    });
                let raw = if include_raw_sessions {
                    if store.rows.len() < BLOCKING_FOLD_THRESHOLD {
                        Some(store.materialize_raw())
                    } else {
                        let taken = guard.take().expect("store present");
                        let (restored, raw) = tokio::task::spawn_blocking(move || {
                            let raw = taken.materialize_raw();
                            (taken, raw)
                        })
                        .await
                        .map_err(|_| {
                            DataError::Unavailable(
                                "contribution session materialization interrupted".into(),
                            )
                        })?;
                        *guard = Some(restored);
                        Some(raw)
                    }
                } else {
                    None
                };
                return published.to_loaded(dashboard, raw);
            }

            if store.scope.can_delta_to(&current) {
                #[cfg(test)]
                self.stats.delta_scans.fetch_add(1, Ordering::Relaxed);
                let cutoff_xid = (store.scope.xmin as u32).to_string();
                let (max_age, total_rows, changed_ids, filenode): (i32, i64, Vec<i64>, i64) =
                    sqlx::query_as(DELTA_SCAN)
                        .bind(&cutoff_xid)
                        .fetch_one(&mut *db)
                        .await?;

                let valid_age = max_age >= 0 && i64::from(max_age) < MAX_DELTA_XID_AGE;
                let same_file = filenode == current.filenode;
                if valid_age && same_file {
                    let mut unique_new = HashSet::new();
                    for &id in &changed_ids {
                        if !store.row_index.contains_key(&id) {
                            unique_new.insert(id);
                        }
                    }
                    let expected_total = (store.rows.len() + unique_new.len()) as i64;
                    let deleted = expected_total - total_rows;

                    if deleted == 0 && changed_ids.is_empty() {
                        // Zero rows in `contribution_sessions` changed (another
                        // table advanced the cluster XID). Advance the published
                        // scope without decoding or rebuilding the rollup.
                        store.scope = current.clone();
                        let next_pub = match self.current_published() {
                            Some(prev) => {
                                let mut updated = (*prev).clone();
                                updated.scope = current;
                                Arc::new(updated)
                            }
                            None => Arc::new(store.fold_published()),
                        };
                        self.set_published(Arc::clone(&next_pub));
                        let raw = if include_raw_sessions {
                            if store.rows.len() < BLOCKING_FOLD_THRESHOLD {
                                Some(store.materialize_raw())
                            } else {
                                let taken = guard.take().expect("store present");
                                let (restored, raw) = tokio::task::spawn_blocking(move || {
                                    let raw = taken.materialize_raw();
                                    (taken, raw)
                                })
                                .await
                                .map_err(|_| {
                                    DataError::Unavailable(
                                        "contribution session materialization interrupted".into(),
                                    )
                                })?;
                                *guard = Some(restored);
                                Some(raw)
                            }
                        } else {
                            None
                        };
                        return next_pub.to_loaded(dashboard, raw);
                    }

                    if deleted == 0 && changed_ids.len() <= MAX_DELTA_ROWS {
                        let pg_rows = sqlx::query(DELTA_ROWS)
                            .bind(&changed_ids)
                            .fetch_all(&mut *db)
                            .await?;
                        if pg_rows.len() == changed_ids.len() {
                            let mut decoded = Vec::with_capacity(pg_rows.len());
                            for row in &pg_rows {
                                decoded.push(DecodedRow::from_pg(row)?);
                            }
                            #[cfg(test)]
                            self.stats.delta_patches.fetch_add(1, Ordering::Relaxed);
                            let taken = guard.take().expect("store present");
                            let (updated, published, raw) =
                                apply_delta_and_fold(taken, decoded, current, include_raw_sessions)
                                    .await?;
                            *guard = Some(updated);
                            self.set_published(Arc::clone(&published));
                            return published.to_loaded(dashboard, raw);
                        }
                    }
                }
                // Deletions, bulk change > MAX_DELTA_ROWS, filenode change, or
                // XID age out of range: fall through to clean full reload.
            } else if store.scope.source == current.source
                && store.scope.filenode == current.filenode
            {
                // This caller's REPEATABLE READ transaction started earlier than
                // (or is incomparable with) the cached snapshot. Release the lock
                // immediately and read its exact snapshot standalone without
                // rolling back the cache.
                drop(guard);
                #[cfg(test)]
                self.stats.full_scans.fetch_add(1, Ordering::Relaxed);
                let standalone = scan_full_store(db).await?;
                let (_, published, raw) = fold_store(standalone, include_raw_sessions).await?;
                return published.to_loaded(dashboard, raw);
            }
        }

        // Cold start, deletion fallback, bulk delta fallback, or relation rewrite:
        // perform one single full scan and publish the rebuilt store.
        #[cfg(test)]
        self.stats.full_scans.fetch_add(1, Ordering::Relaxed);
        let fresh = scan_full_store(db).await?;
        let (fresh, published, raw) = fold_store(fresh, include_raw_sessions).await?;
        *guard = Some(fresh);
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
