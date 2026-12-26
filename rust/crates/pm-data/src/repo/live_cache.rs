//! Retain only dashboard projections for one snapshot per repository. Metadata,
//! periodic checks and misses all use the caller's REPEATABLE READ transaction.
//! No guard is held across async work. A late reader can evict a newer snapshot,
//! but a hit always needs the version observed by the current transaction.
use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod nodes;
pub(super) mod sessions;

#[derive(Debug, Default)]
pub(super) struct LiveCache {
    lines: Mutex<Arc<Snapshot>>,
    sessions: sessions::SessionsCache,
}

#[derive(Debug, Default)]
struct Snapshot {
    scope: Scope,
    entries: HashMap<String, Arc<Entry>>,
    last_check: Option<Instant>,
}

#[derive(Debug, Clone)]
struct Entry {
    version: String,
    checked: Instant,
    fingerprint: [u8; 64],
    lines: usize,
}

// A tuple's xmin is only 32 bits and may even belong to a frozen row.
// Bound reuse by the full transaction IDs of both read snapshots, including
// writers that were still in progress when the previous read began.
#[derive(Debug, Default)]
struct Scope {
    source: String,
    xmin: i64,
    xmax: i64,
}

impl Scope {
    async fn read(db: &mut PgConnection) -> Result<Self, DataError> {
        // Read once after METADATA has acquired the relation lock. No XID is
        // allocated, and none of the large proof columns is accessed here.
        let (source, xmin, xmax) = sqlx::query_as(
            "WITH snap AS MATERIALIZED (SELECT pg_current_snapshot() AS s)
             SELECT concat_ws('/', current_database(), pg_postmaster_start_time(),
                              pg_is_in_recovery(), pg_relation_filenode('nodes')),
                    pg_snapshot_xmin(s)::text::bigint, pg_snapshot_xmax(s)::text::bigint
             FROM snap",
        )
        .fetch_one(db)
        .await?;
        Ok(Self { source, xmin, xmax })
    }

    fn allows(&self, next: &Self, writer: i64) -> bool {
        // Before the first wrap a 32-bit writer cannot have been reused.
        // Afterwards a different writer with the same ID would have to fall
        // in [old.xmin, new.xmax). Reject ambiguous IDs and older snapshots.
        const XID_SPACE: i64 = 1_i64 << 32;
        self.source == next.source
            && self.xmin <= next.xmin
            && self.xmax <= next.xmax
            && (next.xmax <= XID_SPACE
                || (writer - self.xmin).rem_euclid(XID_SPACE) >= next.xmax - self.xmin)
    }
}

impl LiveCache {
    fn current(&self) -> Arc<Snapshot> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn replace(&self, next: Snapshot) {
        let mut previous = Arc::new(next);
        std::mem::swap(
            &mut previous,
            &mut *self.lines.lock().unwrap_or_else(|e| e.into_inner()),
        );
    }
}
