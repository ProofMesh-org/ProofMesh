use super::*;

/// Two-argument advisory lock class ID serializing schedule-changing (`action != 'inform'`)
/// `global_notices` generations per schema (#411 §3.1d).
///
/// Acquired strictly at the top of the transaction lock hierarchy (before the per-key
/// idempotency lock and before any table locks) so concurrent schedule notices cannot apply
/// lease caps out of generation order or deadlock with `explorations`/`nodes` writers.
/// Uses the `(int4, int4)` namespace paired with `hashtext(current_schema())` so it cannot
/// collide with the single-argument `hashtextextended(...)` request-key lock, the schema
/// migration lock, or parallel test schemas.
const SCHEDULE_NOTICE_LOCK_KEY: i32 = 0x504D_4E47; // "PMNG"

/// Transaction-scoped lock key for one `(publisher, request_key)` idempotency pair. The length
/// prefix keeps distinct pairs from colliding in the advisory-lock hash.
fn notice_lock_key(publisher: &str, request_key: &str) -> String {
    format!("{}:{}:{}", publisher.len(), publisher, request_key)
}

/// A `pause` notice without an explicit deadline hands off five minutes after it starts.
fn notice_deadline(params: &PublishNoticeDbParams, start: f64) -> Option<f64> {
    if params.action == "pause" && params.deadline.is_none() {
        Some(match params.expires_at {
            Some(exp) => (start + 300.0).min(exp),
            None => start + 300.0,
        })
    } else {
        params.deadline
    }
}

/// `request_key` is the publisher's idempotency key. Replay the stored notice when the retry
/// carries the same request, and reject it when the key was reused for a different notice.
fn replay_published_notice(
    r: &sqlx::postgres::PgRow,
    params: &PublishNoticeDbParams,
) -> Result<SiteNoticeRecord, DataError> {
    let prev = decode_notice_row(r)?;
    let start = params.starts_at.unwrap_or(prev.created_at);
    let deadline = notice_deadline(params, start);
    let same = prev.audience == params.audience
        && prev.level == params.level
        && prev.public == params.public
        && prev.body == params.body
        && prev.action == params.action
        && prev.task_id == params.task_id
        && prev.starts_at == start
        && prev.expires_at == params.expires_at
        && prev.deadline == deadline;
    if !same {
        return Err(DataError::Conflict(
            "request_key already used for another notice".into(),
        ));
    }
    Ok(prev)
}

pub(super) async fn publish_global_notice(
    repo: &PgRepositories,
    params: &PublishNoticeDbParams,
) -> Result<SiteNoticeRecord, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    if params.action != "inform" {
        // Serialize schedule-changing generations (#411 §3.1d) at the very top of the lock
        // hierarchy so an older generation cannot truncate leases after a newer generation
        // commits.
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_schema()))")
            .bind(SCHEDULE_NOTICE_LOCK_KEY)
            .execute(&mut *tx)
            .await?;
    }
    // Serialize publishes that share an idempotency key. A retry must observe the committed
    // notice of an in-flight publisher instead of racing it: without this lock the retry's
    // lookup cannot see the uncommitted row, and it would either hit the unique violation or
    // fail the time-window validation below before ever reaching the replay.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(notice_lock_key(&params.publisher, &params.request_key))
        .execute(&mut *tx)
        .await?;
    // `request_key` is the publisher's idempotency key, so both the pre-check and the
    // post-conflict lookup read the same row.
    let by_request_key = "SELECT id, publisher, request_key, audience, body, level, public, \
                          action, task_id, created_at, starts_at, expires_at, deadline \
                          FROM global_notices WHERE publisher = $1 AND request_key = $2";
    let existing = sqlx::query(by_request_key)
        .bind(&params.publisher)
        .bind(&params.request_key)
        .fetch_optional(&mut *tx)
        .await?;

    let start = params.starts_at.unwrap_or_else(|| match existing.as_ref() {
        Some(r) => r.try_get::<f64, _>("created_at").unwrap_or(params.now),
        None => params.now,
    });
    let deadline = notice_deadline(params, start);

    if let Some(prev_row) = existing {
        let prev = replay_published_notice(&prev_row, params)?;
        tx.commit().await?;
        return Ok(prev);
    }

    if params.expires_at.is_some_and(|exp| exp <= start)
        || deadline.is_some_and(|dl| {
            !matches!(params.action.as_str(), "pause" | "focus")
                || dl < start
                || params.expires_at.is_some_and(|exp| dl > exp)
        })
    {
        return Err(DataError::Conflict("invalid notice time window".into()));
    }

    let public_flag = if params.public { 1_i32 } else { 0_i32 };
    let inserted = sqlx::query(
        "INSERT INTO global_notices \
             (publisher, request_key, audience, body, level, public, action, task_id, \
              starts_at, expires_at, deadline, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             ON CONFLICT (publisher, request_key) DO NOTHING \
             RETURNING id, publisher, request_key, audience, body, level, public, action, task_id, \
                       created_at, starts_at, expires_at, deadline",
    )
    .bind(&params.publisher)
    .bind(&params.request_key)
    .bind(&params.audience)
    .bind(&params.body)
    .bind(&params.level)
    .bind(public_flag)
    .bind(&params.action)
    .bind(&params.task_id)
    .bind(start)
    .bind(params.expires_at)
    .bind(deadline)
    .bind(params.now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(inserted) = inserted else {
        // A concurrent publish with the same request_key committed first. Replay its notice
        // instead of surfacing the unique violation, and leave its side effects alone.
        let row = sqlx::query(by_request_key)
            .bind(&params.publisher)
            .bind(&params.request_key)
            .fetch_one(&mut *tx)
            .await?;
        let prev = replay_published_notice(&row, params)?;
        tx.commit().await?;
        return Ok(prev);
    };
    let notice = decode_notice_row(&inserted)?;

    let mut capped_nodes_count: usize = 0;
    let mut stale_generation_skipped = false;
    if params.action != "inform" {
        if let Some(dl) = deadline {
            let active = params.expires_at.is_none_or(|exp| params.now < exp);
            if active && start <= params.now {
                // Re-check the latest published schedule generation inside the same
                // transaction before truncating any active leases or handoff windows
                // (#411 §3.1d): a stale generation must never cap leases under a newer one.
                let latest_schedule_id: Option<i64> = sqlx::query_scalar(
                    "SELECT MAX(id) FROM global_notices \
                     WHERE action != 'inform' AND revoked_at IS NULL",
                )
                .fetch_one(&mut *tx)
                .await?;
                if latest_schedule_id != Some(notice.id) {
                    stale_generation_skipped = true;
                } else {
                    let cutoff = dl + HANDOFF_GRACE_SECONDS;
                    // Keep table lock ordering consistent with `revoke_token_cascade` and
                    // Phase 3 node writers: `exploration_grants` (credential ASC) ->
                    // `explorations` (work_id ASC) -> `nodes` (node_id ASC).
                    sqlx::query(
                        "WITH locked AS MATERIALIZED ( \
                             SELECT g.credential FROM exploration_grants g \
                             WHERE g.handoff_until > $1 AND (g.work_id, g.epoch) IN ( \
                                 SELECT e.work_id, e.epoch FROM explorations e \
                                 WHERE e.status = 'LEASED' AND e.expires_at >= $2 \
                                   AND ($3::text IS NULL OR e.task_id != $3) \
                             ) \
                             ORDER BY g.credential ASC FOR UPDATE OF g \
                         ) \
                         UPDATE exploration_grants SET handoff_until = $1 \
                         WHERE credential IN (SELECT credential FROM locked)",
                    )
                    .bind(cutoff)
                    .bind(dl)
                    .bind(&params.task_id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "WITH locked AS MATERIALIZED ( \
                             SELECT work_id FROM explorations \
                             WHERE status = 'LEASED' AND expires_at > $1 \
                               AND ($2::text IS NULL OR task_id != $2) \
                             ORDER BY work_id ASC FOR UPDATE \
                         ) \
                         UPDATE explorations SET expires_at = $1 \
                         WHERE work_id IN (SELECT work_id FROM locked)",
                    )
                    .bind(dl)
                    .bind(&params.task_id)
                    .execute(&mut *tx)
                    .await?;
                    // Lock affected nodes in ascending node_id order to stay deadlock-free
                    // with Phase 3's ORDER BY node_id ASC FOR UPDATE locking discipline.
                    let locked_node_ids: Vec<String> = sqlx::query(
                        "SELECT node_id FROM nodes \
                             WHERE status = 'LEASED' AND lease_expires_at > $1 \
                               AND ($2::text IS NULL OR task_id != $2) \
                             ORDER BY node_id ASC FOR UPDATE",
                    )
                    .bind(dl)
                    .bind(&params.task_id)
                    .fetch_all(&mut *tx)
                    .await?
                    .iter()
                    .map(|r| r.try_get("node_id"))
                    .collect::<Result<Vec<_>, _>>()?;
                    capped_nodes_count = locked_node_ids.len();
                    if !locked_node_ids.is_empty() {
                        sqlx::query(
                            "UPDATE nodes SET lease_expires_at = $1 WHERE node_id = ANY($2)",
                        )
                        .bind(dl)
                        .bind(&locked_node_ids)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
        }
    }
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "planner_policy", "planner.policy_or_notice.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(params.task_id.as_deref())
            .member_id(Some(params.publisher.as_str()))
            .detail_kv("action", json!(params.action))
            .detail_kv("notice_id", json!(notice.id))
            .detail_kv("capped_nodes_count", json!(capped_nodes_count))
            .detail_kv("stale_generation_skipped", json!(stale_generation_skipped));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(notice)
}
pub(super) async fn revoke_global_notice(
    repo: &PgRepositories,
    notice_id: i64,
    publisher: &str,
    now: f64,
) -> Result<i64, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query("SELECT action FROM global_notices WHERE id = $1")
        .bind(notice_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(notice_id.to_string()));
    };
    let action: String = row.try_get("action")?;
    if action != "inform" {
        return Err(DataError::Conflict(
            "publish a normal generation to resume dispatch".into(),
        ));
    }
    sqlx::query(
        "UPDATE global_notices SET revoked_at = $1, revoked_by = $2 \
             WHERE id = $3 AND revoked_at IS NULL",
    )
    .bind(now)
    .bind(publisher)
    .bind(notice_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(notice_id)
}
