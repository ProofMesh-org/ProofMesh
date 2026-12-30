use super::*;
use async_trait::async_trait;
use sqlx::Row;

#[async_trait]
pub trait ClusterRepository: Send + Sync {
    async fn health_check(&self) -> Result<(), DataError>;
    async fn maintenance(&self) -> Result<MaintenanceState, DataError>;
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError>;
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError>;
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError>;
    /// A reusable database snapshot identity and the time-dependent inputs
    /// from that snapshot. Repositories without a validator bypass response caching.
    async fn leaderboard_revision(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Option<(String, ClusterLiveRaw)>, DataError> {
        Ok(None)
    }

    /// Only contributions, task totals and online members are read by the two
    /// leaderboard consumers. Other repositories may use the full projection.
    async fn leaderboard_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, false, false)
            .await
    }
    /// Compact variant of [`Self::leaderboard_projection`] that may return a
    /// pre-aggregated `session_rollup` instead of cloning every raw session row.
    async fn leaderboard_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection(now, online_window_seconds)
            .await
    }
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, false, false)
            .await
    }
    async fn live_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, private, true)
            .await
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError>;
    /// Compact variant of [`Self::live_projection_with_details`] that may return
    /// a pre-aggregated `session_rollup` instead of cloning every raw session row.
    async fn live_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, private, task_details)
            .await
    }

    /// Dispatch queue projection (#416 E): tasks eligible for dispatch under
    /// one verifier backend, with the gateway markers the retired
    /// `_dispatch_candidates` loop read from task_notes.
    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError>;

    /// An explicit empty task selection matches nothing, unlike an absent filter.
    async fn dispatch_tasks_for(
        &self,
        backend: &str,
        task_ids: Option<&[String]>,
    ) -> Result<Vec<DispatchTaskRow>, DataError> {
        let mut tasks = self.dispatch_tasks(backend).await?;
        if let Some(ids) = task_ids {
            tasks.retain(|task| ids.contains(&task.task_id));
        }
        Ok(tasks)
    }

    /// Queue inputs for the selected tasks, read in a single snapshot.
    /// Previews need assembly details and failure history. Claims only need
    /// shared child presence on candidate rows. Skeleton callers need receipts.
    async fn dispatch_read_batch(
        &self,
        task_ids: &[String],
        now: f64,
        include_preview: bool,
        include_holes: bool,
    ) -> Result<DispatchReadBatch, DataError>;

    /// Bounded broadcast/schedule/lease overview backing `GET /api/admin/overview` (#1003).
    async fn broadcasts_overview(&self, now: f64) -> Result<BroadcastOverviewRaw, DataError>;
}

impl PgRepositories {
    async fn leaderboard_projection_inner(
        &self,
        now: f64,
        online_window_seconds: f64,
        include_raw_sessions: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let mut raw = member_presence(&mut tx, now, online_window_seconds).await?;
        let history =
            contribution::load(&mut tx, &self.live_cache, false, include_raw_sessions).await?;
        raw.totals = totals(&mut tx, history.active_seconds).await?;
        raw.contributions = history.inputs;
        tx.commit().await?;
        Ok(raw)
    }

    async fn live_projection_inner(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
        include_raw_sessions: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let mut value = snapshot(
            &mut tx,
            now,
            online_window_seconds,
            Some(&self.live_cache),
            include_raw_sessions,
        )
        .await?;
        if private {
            value.recent_notes = super::telemetry::notes(&mut tx).await?;
        }
        if task_details {
            (value.task_nodes, value.task_failures) = tasks::task_details(
                &mut tx,
                now,
                &value.tasks,
                tasks::TaskDetails::Live { private },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(value)
    }
}

#[async_trait]
impl ClusterRepository for PgRepositories {
    async fn health_check(&self) -> Result<(), DataError> {
        self.pool.health_check().await
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = maintenance(&mut tx).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = policy(&mut tx, now).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        let mut tx = if query.record_delivery
            && query.audience == "agent"
            && query.member.as_deref().is_some_and(|id| !id.is_empty())
        {
            self.pool.begin_read_write().await?
        } else {
            self.pool.begin_read_only().await?
        };
        let (value, _) = notice_page(&mut tx, now, query).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = snapshot(&mut tx, now, online_window_seconds, None, false).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn leaderboard_revision(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Option<(String, ClusterLiveRaw)>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        // As in the session rollup, compare the complete MVCC snapshot (including
        // in-progress writers), never MAX(id) or updated_at. Any commit can cause
        // a conservative miss, including in-place corrections and deletions.
        let revision = sqlx::query_scalar(
            "SELECT json_build_array(current_database(), pg_postmaster_start_time(),
                pg_is_in_recovery(), current_user, current_schema(),
                'nodes'::regclass::oid, pg_relation_filenode('nodes'),
                'contribution_sessions'::regclass::oid, pg_relation_filenode('contribution_sessions'),
                'tasks'::regclass::oid, pg_relation_filenode('tasks'),
                pg_current_snapshot()::text)::text",
        ).fetch_one(&mut *tx).await?;
        let presence = member_presence(&mut tx, now, online_window_seconds).await?;
        tx.commit().await?;
        Ok(Some((revision, presence)))
    }

    async fn leaderboard_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection_inner(now, online_window_seconds, true)
            .await
    }
    async fn leaderboard_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.leaderboard_projection_inner(now, online_window_seconds, false)
            .await
    }
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let raw = member_presence(&mut tx, now, online_window_seconds).await?;
        tx.commit().await?;
        Ok(raw)
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_inner(now, online_window_seconds, private, task_details, true)
            .await
    }
    async fn live_projection_compact(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_inner(now, online_window_seconds, private, task_details, false)
            .await
    }

    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        self.dispatch_tasks_for(backend, None).await
    }

    async fn dispatch_tasks_for(
        &self,
        backend: &str,
        task_ids: Option<&[String]>,
    ) -> Result<Vec<DispatchTaskRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = list::<DispatchTaskRow>(
            &mut tx,
            sqlx::query(DISPATCH_TASKS).bind(backend).bind(task_ids),
        )
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn dispatch_read_batch(
        &self,
        task_ids: &[String],
        now: f64,
        include_preview: bool,
        include_holes: bool,
    ) -> Result<DispatchReadBatch, DataError> {
        if task_ids.is_empty() {
            return Ok(DispatchReadBatch::default());
        }
        let mut tx = self.pool.begin_read_only().await?;
        let mut batch = DispatchReadBatch::default();
        let nodes = if include_preview {
            DISPATCH_NODES
        } else {
            CLAIM_NODES
        };
        for row in sqlx::query(nodes)
            .bind(now)
            .bind(task_ids)
            .fetch_all(&mut *tx)
            .await?
        {
            let task_id: String = row.try_get("task_id")?;
            batch
                .nodes
                .entry(task_id)
                .or_default()
                .push(rows::dispatch_node(&row, include_preview)?);
        }
        for row in sqlx::query(CACHE_FAMILIES)
            .bind(task_ids)
            .fetch_all(&mut *tx)
            .await?
        {
            let task_id: String = row.try_get("task_id")?;
            let item = (row.try_get("node_id")?, row.try_get("model_family")?);
            batch.cache_families.entry(task_id).or_default().push(item);
        }
        if include_preview {
            for row in sqlx::query(super::tasks::FAILURE_HISTORY)
                .bind(task_ids)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?
            {
                let task_id: String = row.try_get("task_id")?;
                batch
                    .failures
                    .entry(task_id)
                    .or_default()
                    .push(TaskFailureClassRecord::decode(&row)?);
            }
        }
        if include_holes {
            for row in sqlx::query(SKELETON_HOLES)
                .bind(task_ids)
                .fetch_all(&mut *tx)
                .await?
            {
                let task_id: String = row.try_get("task_id")?;
                batch
                    .holes
                    .entry(task_id)
                    .or_default()
                    .push(SkeletonHoleReceipt::decode(&row)?);
            }
        }
        tx.commit().await?;
        Ok(batch)
    }

    async fn broadcasts_overview(&self, now: f64) -> Result<BroadcastOverviewRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let schedule = policy(&mut tx, now).await?;
        let notice_rows = sqlx::query(BROADCAST_OVERVIEW_NOTICES)
            .fetch_all(&mut *tx)
            .await?;
        let mut notices = Vec::with_capacity(notice_rows.len());
        for row in notice_rows {
            notices.push(BroadcastNoticeOverview {
                id: row.try_get("id")?,
                publisher: row.try_get("publisher")?,
                request_key: row.try_get("request_key")?,
                audience: row.try_get("audience")?,
                body: row.try_get("body")?,
                level: row.try_get("level")?,
                public: row.try_get::<i32, _>("public")? != 0,
                action: row.try_get("action")?,
                task_id: row.try_get("task_id")?,
                created_at: row.try_get("created_at")?,
                starts_at: row.try_get("starts_at")?,
                expires_at: row.try_get("expires_at")?,
                deadline: row.try_get("deadline")?,
                revoked_at: row.try_get("revoked_at")?,
                revoked_by: row.try_get("revoked_by")?,
                delivered: row.try_get("delivered")?,
                acknowledged: row.try_get("acknowledged")?,
            });
        }
        let lease_rows = sqlx::query(BROADCAST_OVERVIEW_LEASES)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
        let mut leases = Vec::with_capacity(lease_rows.len());
        for row in lease_rows {
            leases.push(BroadcastLeaseRecord {
                queue: row.try_get("queue")?,
                holder: row.try_get("holder")?,
                expires_at: row.try_get("expires_at")?,
            });
        }
        tx.commit().await?;
        Ok(BroadcastOverviewRaw {
            schedule,
            notices,
            leases,
        })
    }
}

pub(super) async fn maintenance(db: &mut PgConnection) -> Result<MaintenanceState, DataError> {
    Ok(optional(
        db,
        sqlx::query("SELECT enabled,updated_at FROM host_maintenance WHERE singleton=1"),
    )
    .await?
    .unwrap_or_default())
}
pub(super) async fn policy(
    db: &mut PgConnection,
    now: f64,
) -> Result<SchedulePolicyRecord, DataError> {
    // Select the latest started generation first. Expiry resumes normal scheduling
    // without reviving an older pause or focus generation.
    let latest = optional(db, sqlx::query(LATEST_GENERATION).bind(now)).await?;
    Ok(schedule(latest.as_ref(), now))
}

/// Only record notices that this authenticated recipient actually receives.
/// The initial delivery and any later acknowledgement survive retries.
pub(super) async fn notice_page(
    db: &mut PgConnection,
    now: f64,
    query: &NoticeFeedQuery,
) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
    let state = policy(db, now).await?;
    let sql = if query.latest {
        NOTICE_FEED_DESC
    } else {
        NOTICE_FEED_ASC
    };
    let limit: i64 = if query.unread_only && query.latest {
        8
    } else {
        100
    };
    let entries: Vec<SiteNoticeRecord> = list(
        &mut *db,
        sqlx::query(sql)
            .bind(query.after_id)
            .bind(&query.audience)
            .bind(state.generation)
            .bind(&state.mode)
            .bind(now)
            .bind(query.public_only)
            .bind(query.unread_only)
            .bind(&query.member)
            .bind(limit),
    )
    .await?;
    if query.record_delivery && query.audience == "agent" && !entries.is_empty() {
        if let Some(member) = query.member.as_deref().filter(|id| !id.is_empty()) {
            let ids: Vec<i64> = entries.iter().map(|n| n.id).collect();
            sqlx::query(
                "INSERT INTO global_receipts (notice_id, member, delivered_at)
                 SELECT id, $2, $3 FROM unnest($1::bigint[]) AS notices(id)
                 ORDER BY id ON CONFLICT (notice_id, member) DO NOTHING",
            )
            .bind(ids)
            .bind(member)
            .bind(now)
            .execute(&mut *db)
            .await?;
        }
    }
    Ok((entries, state))
}

async fn snapshot(
    db: &mut PgConnection,
    now: f64,
    window: f64,
    contributions: Option<&live_cache::LiveCache>,
    include_raw_sessions: bool,
) -> Result<ClusterLiveRaw, DataError> {
    let notes_count = sqlx::query_scalar("SELECT count(*) FROM task_notes")
        .fetch_one(&mut *db)
        .await?;
    let tasks = tasks::summaries_for_live(db, now).await?;
    let mut history = match contributions {
        Some(cache) => contribution::load(db, cache, true, include_raw_sessions).await?,
        None => summary_only(db).await?,
    };
    history.usage.notes_count = notes_count;
    Ok(ClusterLiveRaw {
        usage: history.usage,
        contributions: history.inputs,
        maintenance: maintenance(db).await?,
        schedule: policy(db, now).await?,
        tasks,
        totals: totals(db, history.active_seconds).await?,
        recent_verifications: list(db, sqlx::query(RECENT_VERIFICATIONS)).await?,
        recent_completions: history.recent,
        ..member_presence(db, now, window).await?
    })
}

async fn totals(
    db: &mut PgConnection,
    active_seconds_total: f64,
) -> Result<ClusterTotalsRecord, DataError> {
    let row = sqlx::query(TOTALS).fetch_one(db).await?;
    Ok(ClusterTotalsRecord {
        tasks_total: row.try_get("tasks_total")?,
        tasks_merged: row.try_get("tasks_merged")?,
        verification_runs: row.try_get("verification_runs")?,
        verification_runs_passed: row.try_get("verification_runs_passed")?,
        verification_ms_total: row.try_get("verification_ms_total")?,
        active_seconds_total,
    })
}

async fn member_presence(
    db: &mut PgConnection,
    now: f64,
    window: f64,
) -> Result<ClusterLiveRaw, DataError> {
    Ok(ClusterLiveRaw {
        researchers: Vec::new(),
        presence: list(db, sqlx::query(PRESENCE).bind(now - window)).await?,
        active_leases: list(db, sqlx::query(ACTIVE_LEASES).bind(now)).await?,
        ..Default::default()
    })
}

// The legacy snapshot does not request scoring inputs. Keep the aggregation
// in PostgreSQL and return only the totals and the ten most recent rows.
async fn summary_only(db: &mut PgConnection) -> Result<contribution::History, DataError> {
    let tokens = sqlx::query(
        "SELECT COALESCE(sum(reported_total_tokens),0)::text AS proof,
        COALESCE(sum(reported_input_tokens),0)::text AS input,
        COALESCE(sum(reported_output_tokens),0)::text AS output,
        COALESCE(sum(active_seconds),0) AS active_seconds FROM contribution_sessions",
    )
    .fetch_one(&mut *db)
    .await?;
    Ok(contribution::History {
        usage: LiveUsage {
            proof_tokens: rows::token_count(&tokens, "proof")?,
            input_tokens: rows::token_count(&tokens, "input")?,
            output_tokens: rows::token_count(&tokens, "output")?,
            ..Default::default()
        },
        active_seconds: tokens.try_get("active_seconds")?,
        recent: list(db, sqlx::query(RECENT_COMPLETIONS)).await?,
        ..Default::default()
    })
}

const BROADCAST_OVERVIEW_NOTICES: &str = "
SELECT n.id, n.publisher, n.request_key, n.audience, n.body, n.level, n.public,
       n.action, n.task_id, n.created_at, n.starts_at, n.expires_at, n.deadline,
       n.revoked_at, n.revoked_by,
       count(r.member) AS delivered,
       count(r.acknowledged_at) AS acknowledged
FROM global_notices n
LEFT JOIN global_receipts r ON n.id = r.notice_id
GROUP BY n.id
ORDER BY n.id DESC
LIMIT 100";

const BROADCAST_OVERVIEW_LEASES: &str = "
SELECT 'nodes'::text AS queue, coalesce(claimed_by, '') AS holder, lease_expires_at AS expires_at
FROM nodes WHERE status IN ('LEASED', 'CLAIMED') AND lease_expires_at > $1
ORDER BY expires_at ASC
LIMIT 500";

const NOTICE_FEED_DESC: &str = "
SELECT n.id, n.publisher, n.request_key, n.audience, n.body, n.level, n.public, n.action,
       n.task_id, n.created_at, n.starts_at, n.expires_at, n.deadline
FROM global_notices n
WHERE n.id > $1
  AND n.audience = $2
  AND n.revoked_at IS NULL
  AND (
      n.action = 'inform'
      OR (n.id = $3 AND n.action = $4)
      OR (n.id > $3 AND n.starts_at > $5)
  )
  AND (n.audience = 'agent' OR n.starts_at <= $5)
  AND (n.recipient IS NULL OR n.recipient = $8)
  AND (n.expires_at IS NULL OR n.expires_at > $5)
  AND (NOT $6 OR n.public != 0)
  AND (
      NOT $7
      OR NOT EXISTS (
          SELECT 1 FROM global_receipts r
          WHERE r.notice_id = n.id
            AND r.member = $8
            AND r.acknowledged_at IS NOT NULL
      )
  )
ORDER BY n.id DESC
LIMIT $9";

const NOTICE_FEED_ASC: &str = "
SELECT n.id, n.publisher, n.request_key, n.audience, n.body, n.level, n.public, n.action,
       n.task_id, n.created_at, n.starts_at, n.expires_at, n.deadline
FROM global_notices n
WHERE n.id > $1
  AND n.audience = $2
  AND n.revoked_at IS NULL
  AND (
      n.action = 'inform'
      OR (n.id = $3 AND n.action = $4)
      OR (n.id > $3 AND n.starts_at > $5)
  )
  AND (n.audience = 'agent' OR n.starts_at <= $5)
  AND (n.recipient IS NULL OR n.recipient = $8)
  AND (n.expires_at IS NULL OR n.expires_at > $5)
  AND (NOT $6 OR n.public != 0)
  AND (
      NOT $7
      OR NOT EXISTS (
          SELECT 1 FROM global_receipts r
          WHERE r.notice_id = n.id
            AND r.member = $8
            AND r.acknowledged_at IS NOT NULL
      )
  )
ORDER BY n.id ASC
LIMIT $9";

const LATEST_GENERATION: &str = "
SELECT id, publisher, request_key, audience, body, level, public, action, task_id, created_at,
    starts_at, expires_at, deadline
FROM global_notices
WHERE action != 'inform' AND revoked_at IS NULL AND starts_at <= $1
ORDER BY id DESC
LIMIT 1";

const TOTALS: &str = "
SELECT t.tasks_total,
       t.tasks_merged,
       v.verification_runs,
       v.verification_runs_passed,
       v.verification_ms_total
FROM (
    SELECT count(*) AS tasks_total,
           count(*) FILTER (WHERE merged_source IS NOT NULL OR merged_manifest_json IS NOT NULL) AS tasks_merged
    FROM tasks
) t
CROSS JOIN (
    SELECT count(*) AS verification_runs,
           coalesce(sum(ok), 0)::bigint AS verification_runs_passed,
           coalesce(sum(duration_ms::float8), 0) AS verification_ms_total
    FROM verifications
) v";

// Dispatch queue projection (#416 E): ACTIVE, dispatch-enabled tasks for one backend.
const DISPATCH_TASKS: &str = "
SELECT t.task_id, t.module_name, t.owner_planner, t.priority, t.tags
FROM tasks t
WHERE t.status = 'ACTIVE' AND t.dispatch_enabled = 1 AND t.backend = $1
  AND ($2::text[] IS NULL OR t.task_id = ANY($2::text[]))
ORDER BY t.task_id";

// Queue-preview node rows: an expired, unreclaimed lease reads as OPEN
// (retired READ_NODE_STATUS), and has_assembly_body mirrors the retired
// ASSEMBLY_BODY CASE (verified body / glue proof presence).
// Uses octet_length to test non-empty proofs without decompressing TOASTed bodies,
// and joins pre-aggregated shared_children once instead of a correlated subquery.
const DISPATCH_NODES: &str = "
WITH shared_children AS (
    SELECT e.task_id, e.parent_id, array_agg(e.child_id ORDER BY e.seq) AS children
    FROM node_edges e
    JOIN nodes c ON c.task_id = e.task_id AND c.node_id = e.child_id
    WHERE e.task_id = ANY($2::text[]) AND c.status != 'PRUNED'
    GROUP BY e.task_id, e.parent_id
)
SELECT n.task_id, n.seq, n.node_id, n.parent_node_id,
    CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN'
         WHEN n.status = 'OPEN' AND n.session_deadline_at <= $1 THEN 'EXPIRED'
         ELSE n.status END AS status,
    n.imports, n.lease_expires_at, n.depends_on,
    CASE n.status WHEN 'VERIFIED' THEN CASE WHEN octet_length(n.verified_body) > 0 THEN 1 ELSE 0 END
         WHEN 'DECOMPOSED' THEN CASE WHEN octet_length(n.glue_proof) > 0 THEN 1 ELSE 0 END
         ELSE 0 END AS has_assembly_body,
    n.first_false_family, n.first_false_version, n.difficulty, n.min_tier, n.preferred_tier,
    n.version, n.dispatch_paused, n.draft_checkpoint IS NOT NULL AS has_checkpoint,
    coalesce(sc.children, '{}'::text[]) AS shared_children
FROM nodes n
LEFT JOIN shared_children sc ON sc.task_id = n.task_id AND sc.parent_id = n.node_id
WHERE n.task_id = ANY($2::text[]) AND n.status != 'PRUNED'
ORDER BY n.task_id, n.seq";

// All non-pruned rows contribute to load, parents, dependency imports or
// unblock counts. Only an effective OPEN, unpaused node needs a leaf test.
// Join precomputed shared_parents once instead of probing node_edges per row.
const CLAIM_NODES: &str = "
WITH shared_parents AS (
    SELECT DISTINCT e.task_id, e.parent_id
    FROM node_edges e
    JOIN nodes c ON c.task_id = e.task_id AND c.node_id = e.child_id
    WHERE e.task_id = ANY($2::text[]) AND c.status != 'PRUNED'
)
SELECT ranked.*,
    CASE WHEN ranked.status = 'OPEN' AND ranked.dispatch_paused = 0
        THEN (sp.parent_id IS NOT NULL)
        ELSE false END AS has_unlisted_shared_children
FROM (
    SELECT n.task_id, n.seq, n.node_id, n.parent_node_id,
        CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN'
             WHEN n.status = 'OPEN' AND n.session_deadline_at <= $1 THEN 'EXPIRED'
             ELSE n.status END AS status,
        n.imports, n.depends_on,
        n.first_false_family, n.first_false_version, n.difficulty, n.min_tier, n.preferred_tier,
        n.version, n.dispatch_paused, n.draft_checkpoint IS NOT NULL AS has_checkpoint
    FROM nodes n
    WHERE n.task_id = ANY($2::text[]) AND n.status != 'PRUNED'
) ranked
LEFT JOIN shared_parents sp ON sp.task_id = ranked.task_id AND sp.parent_id = ranked.node_id
ORDER BY ranked.task_id, ranked.seq";

// Retired `failed` map: counterexample families recorded against the node's
// current version, without a counterexample receipt (count_counterexample IS
// NULL), on open nodes only.
const CACHE_FAMILIES: &str = "
SELECT n.task_id, n.node_id, c.model_family
FROM negative_cache c JOIN nodes n ON n.node_id = c.node_id AND n.version = c.version
WHERE n.task_id = ANY($1::text[]) AND n.status = 'OPEN' AND c.count_counterexample IS NULL";

// Retired `_higher_tier_skeleton_holes`: one receipt per (node, lease epoch)
// — the submit_skeleton receipt of the earliest decomposing session — with
// the hole list and author tier read out of the receipt JSON.
pub(super) const SKELETON_HOLES: &str = "
SELECT s.task_id,
       coalesce(
           CASE WHEN jsonb_typeof(pm_json_extract_jsonb(r.result_json, '$.holes')) = 'array'
                THEN pm_json_extract_jsonb(r.result_json, '$.holes') END,
           CASE WHEN jsonb_typeof(pm_json_extract_jsonb(r.result_json, '$.children')) = 'array'
                THEN pm_json_extract_jsonb(r.result_json, '$.children') END,
           '[]'::jsonb
       ) AS holes,
       pm_json_text(r.result_json, '$.author_tier') AS author_tier,
       s.model_id, s.member_key
FROM contribution_sessions s
JOIN submission_receipts r
  ON r.operation = 'submit_skeleton' AND r.member_id = s.member_key
 AND r.agent_id = s.agent_id AND r.node_id = s.node_id
 AND r.lease_epoch = s.lease_epoch
WHERE s.task_id = ANY($1::text[]) AND s.outcome = 'DECOMPOSED' AND s.session_id = (
    SELECT min(original.session_id) FROM contribution_sessions original
    WHERE original.node_id = s.node_id AND original.lease_epoch = s.lease_epoch)";

const PRESENCE: &str = "
SELECT member_key, role, roles, harness, model_id, last_seen_at, last_action
FROM member_presence
WHERE last_seen_at >= $1
ORDER BY member_key";

const ACTIVE_LEASES: &str = "
SELECT n.node_id, n.task_id, n.claimed_by, n.model_id, n.model_family, n.harness,
    n.lease_expires_at, n.lease_epoch, s.member_key,
    coalesce(p.last_seen_at, s.last_activity_at) AS last_seen_at,
    coalesce(p.last_action, 'claim_node') AS last_action
FROM nodes n
LEFT JOIN contribution_sessions s ON s.node_id = n.node_id AND s.lease_epoch = n.lease_epoch
    AND s.outcome = 'ACTIVE'
LEFT JOIN member_presence p ON p.member_key = s.member_key
WHERE n.status = 'LEASED' AND n.lease_expires_at > $1
ORDER BY n.node_id";

const RECENT_VERIFICATIONS: &str = "
SELECT v.run_id, v.node_id, n.task_id, v.tier, v.backend, v.ok, v.guard_ok, v.duration_ms,
    v.peak_rss_mb, v.lean_error_digest, v.verifiable_fact
FROM verifications v JOIN nodes n USING(node_id)
ORDER BY v.run_id DESC
LIMIT 12";

const RECENT_COMPLETIONS: &str = include_str!("recent_completions.sql");
