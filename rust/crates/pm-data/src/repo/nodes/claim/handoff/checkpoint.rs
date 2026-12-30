use super::super::sql::{
    CLOSE_SESSION_ON_CHECKPOINT_RELEASE, SAVE_CHECKPOINT_AND_RELEASE, SAVE_CHECKPOINT_KEEP_LEASE,
    UPDATE_SESSION_ON_CHECKPOINT,
};
use super::super::{compute_checkpoint_keep_lease_expiry, effective_checkpoint_lease_ttl};
use super::{check_receipt_replay, effective_total_tokens, insert_receipt, ReceiptKey};
use crate::repo::nodes::{capped_expiry, current_schedule_policy, member_quota::lock_claim_gates};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

pub(crate) async fn save_checkpoint(
    repo: &PgRepositories,
    req: &SaveCheckpointRequest,
) -> Result<SaveCheckpointOutcome, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;

    // Only KEEP_LEASE can extend quota. Take the claim gates before the node
    // lock that serializes receipt replay with the original execution.
    if !req.release {
        lock_claim_gates(&mut tx, &req.member_key, &req.agent_id, true).await?;
    }
    let row = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at,
                initial_activity_deadline_at, session_deadline_at, lease_member_key
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = row.try_get("task_id")?;
    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let initial_activity_deadline_at: Option<f64> = row.try_get("initial_activity_deadline_at")?;
    let session_deadline_at: Option<f64> = row.try_get("session_deadline_at")?;

    // Check disconnect-replay receipt BEFORE lease status check so a released retry replays cleanly.
    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "save_checkpoint",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: SaveCheckpointOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt checkpoint receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    let (requested_at, checked_at) = super::extension_times(&mut tx, req.now, started).await?;
    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > checked_at)
        || (!req.release
            && row
                .try_get::<Option<&str>, _>("lease_member_key")?
                .is_some_and(|key| key != req.member_key))
        || req.lease_epoch.is_some_and(|e| e != current_epoch)
        || req.expected_version.is_some_and(|v| v != version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for save_checkpoint".into(),
        ));
    }

    if !req.release && session_deadline_at.is_some_and(|deadline| deadline <= checked_at) {
        return Err(DataError::Conflict(
            "lease session deadline has passed".into(),
        ));
    }

    let draft = (!req.checkpoint_code.trim().is_empty()).then_some(req.checkpoint_code.as_str());
    let has_draft = draft.is_some();
    if req.release {
        sqlx::query(SAVE_CHECKPOINT_AND_RELEASE)
            .bind(draft)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .bind(checked_at)
            .execute(&mut *tx)
            .await?;
    } else {
        let policy = current_schedule_policy(&mut tx, checked_at).await?;
        let ttl = effective_checkpoint_lease_ttl(req.lease_ttl_seconds);
        let capped_proposed = capped_expiry(&policy, &task_id, requested_at + ttl);
        let initial_deadline_after = if has_draft {
            None
        } else {
            initial_activity_deadline_at
        };
        let next_expiry = compute_checkpoint_keep_lease_expiry(
            requested_at,
            lease_expires_at,
            initial_deadline_after,
            capped_proposed,
            session_deadline_at,
        );
        sqlx::query(SAVE_CHECKPOINT_KEEP_LEASE)
            .bind(draft)
            .bind(next_expiry)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .execute(&mut *tx)
            .await?;
    }

    let total_tokens =
        effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    if req.release {
        sqlx::query(CLOSE_SESSION_ON_CHECKPOINT_RELEASE)
            .bind(checked_at)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(has_draft)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(UPDATE_SESSION_ON_CHECKPOINT)
            .bind(checked_at)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(has_draft)
            .execute(&mut *tx)
            .await?;
    }

    let outcome = SaveCheckpointOutcome {
        node_id: req.node_id.clone(),
        lease_epoch: current_epoch,
        version,
        status: if req.release {
            "OPEN".into()
        } else {
            "LEASED".into()
        },
        released: req.release,
        replayed: false,
        saved_at: checked_at,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode checkpoint receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "save_checkpoint",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.checkpoint_or_fail.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .node_id(Some(req.node_id.as_str()))
            .lease_epoch(Some(current_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some(status.as_str()), Some(outcome.status.as_str()))
            .detail_kv("op", json!("save_checkpoint"))
            .detail_kv("release", json!(req.release))
            .detail_kv("draft_present", json!(has_draft));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}
