use crate::{DataError, PgRepositories};
use pm_domain::{retryable_external_result, ExternalVerificationJobRecord, ImplicitSubmission};
use sqlx::{postgres::PgRow, Row};

macro_rules! job_columns {
    ($payload:literal, $zst:literal) => {
        concat!(
            "
    job_id, operation, node_id, task_id, node_version, lease_epoch,
    agent_id, member_id, authenticated_member, instance_session,
    submission_id, explicit_submission, request_digest, ",
            $payload,
            ", verifier_channel, ",
            $zst,
            ", payload_meta,
    verifier_target, verifier_request_id, verifier_request_json,
    status, pending, result_json, created_at, updated_at"
        )
    };
}

pub(in crate::repo::external_verifier) const SELECT_EXTERNAL_JOB_COLUMNS: &str =
    job_columns!("payload_json", "payload_zst");
pub(in crate::repo::external_verifier) const RECONCILIATION_COLUMNS: &str = job_columns!(
    "CASE WHEN operation = 'verify_draft' THEN '' ELSE payload_json END AS payload_json",
    "CASE WHEN operation = 'verify_draft' THEN NULL ELSE payload_zst END AS payload_zst"
);

pub(in crate::repo::external_verifier) fn decode_external_job(
    row: &PgRow,
) -> Result<ExternalVerificationJobRecord, DataError> {
    Ok(ExternalVerificationJobRecord {
        job_id: row.try_get("job_id")?,
        operation: row.try_get("operation")?,
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        node_version: row.try_get("node_version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        agent_id: row.try_get("agent_id")?,
        member_id: row.try_get("member_id")?,
        authenticated_member: row.try_get("authenticated_member")?,
        instance_session: row.try_get("instance_session")?,
        submission_id: row.try_get("submission_id")?,
        explicit_submission: row.try_get("explicit_submission")?,
        request_digest: row.try_get("request_digest")?,
        payload_json: row.try_get("payload_json")?,
        verifier_channel: row.try_get("verifier_channel")?,
        payload_zst: row.try_get("payload_zst")?,
        payload_meta: row.try_get("payload_meta")?,
        verifier_target: row.try_get("verifier_target")?,
        verifier_request_id: row.try_get("verifier_request_id")?,
        verifier_request_json: row.try_get("verifier_request_json")?,
        status: row.try_get("status")?,
        pending: row.try_get("pending")?,
        result_json: row.try_get("result_json")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub(in crate::repo::external_verifier) async fn find_external_job_by_key_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation: &str,
    member_id: &str,
    agent_id: &str,
    node_id: &str,
    lease_epoch: i32,
    submission_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE operation = $1 AND member_id = $2 AND agent_id = $3
           AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6"
    );
    let row = sqlx::query(&sql)
        .bind(operation)
        .bind(member_id)
        .bind(agent_id)
        .bind(node_id)
        .bind(lease_epoch)
        .bind(submission_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(in crate::repo::external_verifier) async fn resolve_implicit_retry(
    repo: &PgRepositories,
    base: &ExternalVerificationJobRecord,
) -> Result<ImplicitSubmission, DataError> {
    // Read only retry metadata, including random submission IDs from older
    // hosts. Pending or definitive results take precedence over old faults even
    // when attempts share a timestamp. Explicit requests stay independent.
    let mut tx = repo.pool.begin_read_only().await?;
    let retries = sqlx::query_as::<_, (String, bool, Option<String>)>(
        "SELECT submission_id, pending, result_json
         FROM external_verification_jobs
         WHERE operation = $1 AND member_id = $2 AND agent_id = $3
           AND node_id = $4 AND lease_epoch = $5 AND request_digest = $6
           AND NOT explicit_submission AND job_id <> $7
         ORDER BY pending DESC, created_at DESC, job_id DESC",
    )
    .bind(&base.operation)
    .bind(&base.member_id)
    .bind(&base.agent_id)
    .bind(&base.node_id)
    .bind(base.lease_epoch)
    .bind(&base.request_digest)
    .bind(&base.job_id)
    .fetch_all(&mut *tx)
    .await?;
    let outcome = if let Some((key, _, _)) = retries
        .iter()
        .find(|(_, pending, result)| *pending || !retryable_external_result(result.as_deref()))
    {
        let job = find_external_job_by_key_in_tx(
            &mut tx,
            &base.operation,
            &base.member_id,
            &base.agent_id,
            &base.node_id,
            base.lease_epoch,
            key,
        )
        .await?
        .ok_or_else(|| DataError::Conflict("concurrent verification retry was aborted".into()))?;
        ImplicitSubmission::Replay(Box::new(job))
    } else {
        // Settled attempts are immutable. Only an unaccepted pending dispatch
        // can be deleted, in which case its key and budget are free to reuse.
        ImplicitSubmission::Reserve(base.retry_submission_id(retries.len() + 1))
    };
    tx.commit().await?;
    Ok(outcome)
}

pub(in crate::repo::external_verifier) async fn find_external_job_for_req_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &pm_domain::CreateExternalVerificationJobRequest,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    find_external_job_by_key_in_tx(
        tx,
        &req.operation,
        &req.member_id,
        &req.agent_id,
        &req.node_id,
        req.lease_epoch,
        &req.submission_id,
    )
    .await
}
