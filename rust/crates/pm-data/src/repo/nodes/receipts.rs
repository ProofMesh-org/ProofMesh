//! Shared scheduling, lease-decoding, submission-receipt helpers, and SQL
//! constants used across `pm-data::repo::nodes` submodules.

use super::super::schedule;
use crate::DataError;
use pm_domain::{ClaimedNodeLease, SchedulePolicyRecord, SiteNoticeRecord};
use sqlx::{postgres::PgRow, PgConnection, Row};

pub(super) fn effective_total_tokens(
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
) -> i64 {
    let subtotal = input_tokens.max(0).saturating_add(output_tokens.max(0));
    total_tokens.max(0).max(subtotal)
}

pub(super) fn decode_json_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw)
        .map_err(|e| DataError::Decode(format!("invalid JSON string list: {e}")))
}

pub(super) fn decode_claimed_lease(row: &PgRow) -> Result<ClaimedNodeLease, DataError> {
    let imports_raw: String = row.try_get("imports")?;
    let depends_raw: String = row.try_get("depends_on")?;
    Ok(ClaimedNodeLease {
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        initial_activity_deadline_at: row.try_get("initial_activity_deadline_at")?,
        session_deadline_at: row.try_get("session_deadline_at")?,
        max_verify_attempts: row.try_get("max_verify_attempts")?,
        verify_attempts_used: row.try_get("verify_attempts_used")?,
        statement: row.try_get("statement")?,
        imports: decode_json_vec(&imports_raw)?,
        depends_on: decode_json_vec(&depends_raw)?,
        draft_checkpoint: row.try_get("draft_checkpoint")?,
        planner_guidance: row.try_get("planner_guidance")?,
        difficulty: row.try_get("difficulty")?,
        min_tier: row.try_get("min_tier")?,
        preferred_tier: row.try_get("preferred_tier")?,
    })
}

pub(super) async fn current_schedule_policy(
    db: &mut PgConnection,
    now: f64,
) -> Result<SchedulePolicyRecord, DataError> {
    let row = sqlx::query(SELECT_SCHEDULE_NOTICE)
        .bind(now)
        .fetch_optional(db)
        .await?;
    let latest = match row {
        Some(r) => Some(SiteNoticeRecord {
            id: r.try_get("id")?,
            action: r.try_get("action")?,
            task_id: r.try_get("task_id")?,
            deadline: r.try_get("deadline")?,
            expires_at: r.try_get("expires_at")?,
            body: r.try_get("body")?,
            starts_at: r.try_get("starts_at")?,
            ..Default::default()
        }),
        None => None,
    };
    Ok(schedule(latest.as_ref(), now))
}

pub(super) fn schedule_permits_task(policy: &SchedulePolicyRecord, task_id: &str) -> bool {
    policy.mode == "normal"
        || (policy.mode == "focus" && policy.task_id.as_deref() == Some(task_id))
}

pub(super) fn capped_expiry(policy: &SchedulePolicyRecord, task_id: &str, raw_expiry: f64) -> f64 {
    match policy.deadline {
        Some(deadline) if !schedule_permits_task(policy, task_id) => raw_expiry.min(deadline),
        _ => raw_expiry,
    }
}

pub(crate) struct ReceiptKey<'a> {
    pub operation: &'a str,
    pub member_id: &'a str,
    pub agent_id: &'a str,
    pub node_id: &'a str,
    pub lease_epoch: i32,
    pub submission_id: &'a str,
}

pub(crate) async fn check_receipt_replay(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
) -> Result<Option<String>, DataError> {
    let row = sqlx::query(SELECT_SUBMISSION_RECEIPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_digest: String = row.try_get("request_digest")?;
    if stored_digest != request_digest {
        return Err(DataError::Conflict(
            "submission_id already used with a different request digest".into(),
        ));
    }
    let result_json: String = row.try_get("result_json")?;
    Ok(Some(result_json))
}

pub(crate) async fn insert_receipt(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    result_json: &str,
) -> Result<(), DataError> {
    insert_receipt_with_kept(db, key, request_digest, result_json, None).await
}

pub(super) async fn insert_receipt_with_kept(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    result_json: &str,
    kept: Option<(&str, i32)>,
) -> Result<(), DataError> {
    let (kept_node_id, kept_epoch) = match kept {
        Some((nid, ep)) => (Some(nid), Some(ep)),
        None => (None, None),
    };
    sqlx::query(INSERT_SUBMISSION_RECEIPT_WITH_KEPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .bind(request_digest)
        .bind(result_json)
        .bind(kept_node_id)
        .bind(kept_epoch)
        .execute(db)
        .await?;
    Ok(())
}

/// Shared SQL constants used across claim, verification, and decomposition submodules.
const SELECT_SCHEDULE_NOTICE: &str = "
SELECT id, action, task_id, deadline, expires_at, body, starts_at
FROM global_notices
WHERE action <> 'inform' AND revoked_at IS NULL AND starts_at <= $1
ORDER BY id DESC
LIMIT 1";

const SELECT_SUBMISSION_RECEIPT: &str = "
SELECT request_digest, result_json
FROM submission_receipts
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6";

const INSERT_SUBMISSION_RECEIPT_WITH_KEPT: &str = "
INSERT INTO submission_receipts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, result_json, kept_node_id, kept_epoch
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO NOTHING";

// SET expressions see the previous row. A LEASED -> LEASED takeover skips
// clear_participant_budget, while an OPEN node (including a kept child)
// must retain any preconfigured budget. Renewal uses a separate UPDATE.
pub(super) const CAS_CLAIM_NODE: &str = "
UPDATE nodes
SET status = 'LEASED',
    lease_member_key = $11,
    lease_released_at = NULL,
    lease_started_at = $12,
    lease_cooldown_member_key = $13,
    lease_cooldown_started_at = CASE WHEN $13::text IS NOT NULL THEN $12 ELSE NULL END,
    settlement_mode = CASE WHEN $15::boolean THEN COALESCE((
        SELECT CASE btrim(value)
                   WHEN '\"microservice\"' THEN 'microservice'
                   WHEN '\"legacy\"' THEN 'legacy'
                   ELSE NULL
               END
        FROM runtime_settings WHERE name = 'scoring_mode'
    ), $14) ELSE 'legacy' END,
    claimed_by = $1,
    model_id = $2,
    model_family = $3,
    harness = $4,
    harness_version = $5,
    lease_expires_at = $6,
    initial_activity_deadline_at = $7,
    session_deadline_at = CASE WHEN status = 'LEASED' THEN NULL ELSE session_deadline_at END,
    max_verify_attempts = CASE WHEN status = 'LEASED' THEN NULL ELSE max_verify_attempts END,
    token_budget = CASE WHEN status = 'LEASED' THEN NULL ELSE token_budget END,
    verify_attempts_used = CASE WHEN status = 'LEASED' THEN 0 ELSE verify_attempts_used END,
    lease_epoch = lease_epoch + 1
WHERE node_id = $8
  AND version = $9
  AND lease_epoch = $10
  AND (status = 'LEASED' OR (status = 'OPEN' AND $13 IS NULL))
RETURNING node_id, task_id, version, lease_epoch, status, claimed_by,
          lease_expires_at, initial_activity_deadline_at, session_deadline_at,
          max_verify_attempts, verify_attempts_used, statement, imports,
          depends_on, draft_checkpoint, planner_guidance, difficulty,
          min_tier, preferred_tier";

pub(super) const INSERT_CONTRIBUTION_SESSION: &str = "
INSERT INTO contribution_sessions(
    task_id, node_id, node_version, lease_epoch, agent_id, member_key,
    model_id, model_family, harness, harness_version, started_at, last_activity_at, outcome
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, 'ACTIVE')";

pub(super) const TOUCH_SESSION_ACTIVITY: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_TERMINAL: &str = "
UPDATE contribution_sessions
SET outcome = $1,
    last_activity_at = GREATEST(last_activity_at, $2),
    ended_at = $2,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $2) - started_at),
    reported_input_tokens = reported_input_tokens + $3::bigint,
    reported_output_tokens = reported_output_tokens + $4::bigint,
    reported_total_tokens = reported_total_tokens + $5::bigint
WHERE node_id = $6 AND lease_epoch = $7 AND outcome = 'ACTIVE'";
