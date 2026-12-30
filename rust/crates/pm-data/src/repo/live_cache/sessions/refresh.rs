use super::*;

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
pub(super) const DELTA_SCAN: &str = "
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

impl SessionScope {
    pub(super) async fn read(db: &mut PgConnection) -> Result<Self, DataError> {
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

    pub(super) fn same_snapshot(&self, other: &Self) -> bool {
        self.source == other.source
            && self.filenode == other.filenode
            && self.snapshot_text == other.snapshot_text
    }

    /// True iff `next` refers to the same physical relation and guarantees
    /// `visible_xids(self) ⊆ visible_xids(next)` with bounded XID distance so
    /// 32-bit `age(xmin) <= age(self.xmin)` catches every insert/update since `self`.
    pub(super) fn can_delta_to(&self, next: &Self) -> bool {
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    Unchanged,
    Patch(Vec<i64>),
    Rebuild,
    Stream,
}

pub(super) async fn refresh_plan(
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
