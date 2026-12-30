use super::*;

pub(in crate::repo) async fn policy(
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
pub(in crate::repo) async fn notice_page(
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

pub(super) const BROADCAST_OVERVIEW_NOTICES: &str = "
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

pub(super) const BROADCAST_OVERVIEW_LEASES: &str = "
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
