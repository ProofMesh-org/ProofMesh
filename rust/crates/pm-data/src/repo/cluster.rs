use super::*;
use async_trait::async_trait;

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
        let mut tx = self.pool.begin_read_only().await?;
        let state = policy(&mut tx, now).await?;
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
        let value = list(
            &mut tx,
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
        tx.commit().await?;
        Ok(value)
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = snapshot(&mut tx, now, online_window_seconds).await?;
        tx.commit().await?;
        Ok(value)
    }
}

async fn maintenance(db: &mut PgConnection) -> Result<MaintenanceState, DataError> {
    Ok(optional(
        db,
        sqlx::query("SELECT enabled,updated_at FROM host_maintenance WHERE singleton=1"),
    )
    .await?
    .unwrap_or_default())
}
async fn policy(db: &mut PgConnection, now: f64) -> Result<SchedulePolicyRecord, DataError> {
    // Select the latest started generation first. Expiry resumes normal scheduling
    // without reviving an older pause or focus generation.
    let latest = optional(db, sqlx::query(LATEST_GENERATION).bind(now)).await?;
    Ok(schedule(latest.as_ref(), now))
}
async fn snapshot(
    db: &mut PgConnection,
    now: f64,
    window: f64,
) -> Result<ClusterLiveRaw, DataError> {
    Ok(ClusterLiveRaw {
        usage: usage(db, now).await?,
        maintenance: maintenance(db).await?,
        schedule: policy(db, now).await?,
        tasks: tasks::summaries(db, now, &TaskListFilter::default()).await?,
        totals: ClusterTotalsRecord::decode(&sqlx::query(TOTALS).fetch_one(&mut *db).await?)?,
        presence: list(db, sqlx::query(PRESENCE).bind(now - window)).await?,
        active_leases: list(db, sqlx::query(ACTIVE_LEASES).bind(now)).await?,
        verifiers: list(db, sqlx::query(VERIFIERS)).await?,
        recent_verifications: list(db, sqlx::query(RECENT_VERIFICATIONS)).await?,
        recent_completions: list(db, sqlx::query(RECENT_COMPLETIONS)).await?,
    })
}

async fn usage(db: &mut PgConnection, now: f64) -> Result<LiveUsage, DataError> {
    use sqlx::Row;
    let tokens = sqlx::query(
        "SELECT COALESCE(sum(reported_total_tokens),0)::bigint AS proof,
        COALESCE(sum(reported_input_tokens),0)::bigint AS input,
        COALESCE(sum(reported_output_tokens),0)::bigint AS output,
        (SELECT COALESCE(sum(tokens_used),0)::bigint FROM exploration_events WHERE kind IN
         ('conjecture','observation','question','checkpoint','blocked','complete','handoff',
          'claimed','candidate','draft_check','lean_verified')) AS exploration,
        (SELECT count(*) FROM task_notes) AS notes FROM contribution_sessions",
    )
    .fetch_one(&mut *db)
    .await?;
    let mut result = LiveUsage {
        proof_tokens: tokens.try_get("proof")?,
        exploration_tokens: tokens.try_get("exploration")?,
        input_tokens: tokens.try_get("input")?,
        output_tokens: tokens.try_get("output")?,
        notes_count: tokens.try_get("notes")?,
        ..Default::default()
    };
    let queues = sqlx::query("SELECT CASE WHEN status='FAILED' THEN CASE execution_class
          WHEN 'ENV_FAULT' THEN 'FAILED_ENV' WHEN 'RESOURCE_LIMIT' THEN 'FAILED_RESOURCE'
          WHEN 'TRANSPORT' THEN 'FAILED_TRANSPORT' ELSE status END ELSE status END AS bucket,
          count(*) AS count, min(created_at) FILTER (WHERE status='QUEUED' AND created_at <= $1) AS oldest
          FROM verification_jobs GROUP BY bucket").bind(now).fetch_all(db).await?;
    for row in queues {
        let bucket: String = row.try_get("bucket")?;
        if bucket == "QUEUED" {
            result.oldest_queued_at = row.try_get("oldest")?;
        }
        result.job_counts.insert(bucket, row.try_get("count")?);
    }
    Ok(result)
}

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
SELECT (SELECT count(merged_source) FROM tasks) AS tasks_merged,
       count(*) AS verification_runs,
       coalesce(sum(ok), 0)::bigint AS verification_runs_passed,
       coalesce(sum(duration_ms::float8), 0) AS verification_ms_total,
       (SELECT coalesce(sum(active_seconds), 0) FROM contribution_sessions) AS active_seconds_total
FROM verifications";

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

const VERIFIERS: &str = "
SELECT worker_id, trusted, member_id, backend, worker_version, max_concurrency, active_jobs,
    capabilities AS capabilities_json, last_heartbeat_at, memory_tier, available_memory_bytes,
    jobs_completed, jobs_failed, jobs_failed_env, jobs_failed_resource, jobs_failed_transport,
    total_compile_ms, cooldown_until, manual_cooldown_until
FROM verifier_workers
ORDER BY worker_id";

const RECENT_VERIFICATIONS: &str = "
SELECT v.run_id, v.node_id, n.task_id, v.tier, v.backend, v.ok, v.guard_ok, v.duration_ms,
    v.peak_rss_mb, v.lean_error_digest, v.verifiable_fact
FROM verifications v JOIN nodes n USING(node_id)
ORDER BY v.run_id DESC
LIMIT 12";

const RECENT_COMPLETIONS: &str = "
SELECT node_id, task_id, member_key, outcome, model_id, harness, ended_at, active_seconds,
    reported_total_tokens::bigint AS reported_total_tokens
FROM contribution_sessions
WHERE outcome IN ('VERIFIED','DECOMPOSED')
ORDER BY ended_at DESC, session_id DESC
LIMIT 10";
