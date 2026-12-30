use super::*;
use sqlx::Row;

impl PgRepositories {
    pub(super) async fn leaderboard_projection_inner(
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

    pub(super) async fn live_projection_inner(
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
            value.recent_notes = telemetry::notes(&mut tx).await?;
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

pub(super) async fn snapshot(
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

pub(super) async fn member_presence(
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

const RECENT_COMPLETIONS: &str = include_str!("../recent_completions.sql");
