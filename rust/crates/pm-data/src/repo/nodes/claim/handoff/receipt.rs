use super::super::sql::INSERT_SUBMISSION_RECEIPT;
use super::{check_receipt_replay, ReceiptKey};
use crate::{DataError, PgRepositories};
use pm_domain::{SubmissionReceiptKey, SubmissionReceiptOutcome};

pub(crate) async fn record_or_replay_submission_receipt(
    repo: &PgRepositories,
    key: &SubmissionReceiptKey,
    request_digest: &str,
    result_json: &str,
) -> Result<SubmissionReceiptOutcome, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let inserted = sqlx::query(INSERT_SUBMISSION_RECEIPT)
        .bind(&key.operation)
        .bind(&key.member_id)
        .bind(&key.agent_id)
        .bind(&key.node_id)
        .bind(key.lease_epoch)
        .bind(&key.submission_id)
        .bind(request_digest)
        .bind(result_json)
        .execute(&mut *tx)
        .await?;
    if inserted.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(SubmissionReceiptOutcome::Recorded);
    }

    let receipt_key = ReceiptKey {
        operation: &key.operation,
        member_id: &key.member_id,
        agent_id: &key.agent_id,
        node_id: &key.node_id,
        lease_epoch: key.lease_epoch,
        submission_id: &key.submission_id,
    };
    let cached = check_receipt_replay(&mut tx, &receipt_key, request_digest)
        .await?
        .ok_or_else(|| DataError::Conflict("submission receipt disappeared".into()))?;
    tx.commit().await?;
    Ok(SubmissionReceiptOutcome::Replayed(cached))
}
