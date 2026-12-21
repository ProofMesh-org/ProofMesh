//! Two receipts: an immutable submission -> job acknowledgement for retries,
//! and a private handoff compacted to a public result at settlement. Only the
//! external service owns worker scheduling, attempts and execution leases.
use super::super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, insert_receipt, ReceiptKey,
    TOUCH_SESSION_ACTIVITY,
};
use super::{commit_in_transaction, obligation::obligation};
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Connection, PgConnection, Row};

#[derive(Deserialize)]
struct Payload {
    proof_body: String,
    #[serde(default)]
    helpers: String,
    #[serde(default)]
    imports: Vec<String>,
    #[serde(default)]
    tokens: [i64; 3],
}

fn encode(value: &impl Serialize) -> Result<String, DataError> {
    serde_json::to_string(value).map_err(|e| DataError::Decode(e.to_string()))
}
fn decode<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, DataError> {
    serde_json::from_str(raw).map_err(|e| DataError::Decode(e.to_string()))
}

// The first primary-key column selects the small pending set or one finished
// job. A status read never scans the entire historical proof corpus.
async fn lookup(
    db: &mut PgConnection,
    id: &str,
) -> Result<Option<PublicVerificationJobRecord>, DataError> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT (result_json::jsonb->'job')::text FROM submission_receipts
        WHERE operation IN ('external_pending', $1) AND submission_id=$2",
    )
    .bind(format!("external_result:{id}"))
    .bind(id)
    .fetch_optional(db)
    .await?;
    raw.as_deref().map(decode).transpose()
}

pub(in crate::repo::nodes) async fn get_verification_job(
    repo: &PgRepositories,
    id: &str,
    _now: f64,
) -> Result<Option<PublicVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let result = lookup(&mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

pub(in crate::repo::nodes) async fn owners(
    repo: &PgRepositories,
    ids: &[String],
) -> Result<Vec<VerificationJobOwner>, DataError> {
    let mut keys = vec!["external_pending".to_string()];
    keys.extend(ids.iter().map(|id| format!("external_result:{id}")));
    let rows = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
        "SELECT submission_id,
      result_json::jsonb->'job'->>'authenticated_member',result_json::jsonb->'job'->>'instance_session'
      FROM submission_receipts WHERE operation=ANY($1) AND submission_id=ANY($2)",
    )
      .bind(keys).bind(ids).fetch_all(repo.pool.pool()).await?;
    Ok(rows
        .into_iter()
        .map(
            |(job_id, authenticated_member, instance_session)| VerificationJobOwner {
                job_id,
                authenticated_member,
                instance_session,
            },
        )
        .collect())
}

pub(in crate::repo::nodes) async fn enqueue_verification_job(
    repo: &PgRepositories,
    req: &EnqueueVerificationJobRequest,
) -> Result<PublicVerificationJobRecord, DataError> {
    let environment = repo.external_environment.as_ref().ok_or_else(|| {
        DataError::Unavailable(
            "built-in verifier queue retired; dispatch verification via external ProofMesh-Verifier".into()
        )
    })?;
    if !verifier::id(&req.node_id) {
        return Err(DataError::Conflict("unsupported verifier work id".into()));
    }
    let operation = match req.operation.as_str() {
        "verify_draft" => "external_verify_draft",
        "submit_proof" => "external_submit_proof",
        _ => return Err(DataError::Conflict("invalid verification operation".into())),
    };
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "SELECT task_id,status,version,lease_epoch,claimed_by,lease_expires_at,
        session_deadline_at,verify_attempts_used,max_verify_attempts
        FROM nodes WHERE node_id=$1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| DataError::NotFound("node not found".into()))?;
    let version: i32 = row.try_get("version")?;
    let current: i32 = row.try_get("lease_epoch")?;
    let epoch = req.lease_epoch.unwrap_or(current);
    let sub = req
        .submission_id
        .clone()
        .unwrap_or_else(|| format!("auto_{}", req.request_digest));
    let key = ReceiptKey {
        operation,
        member_id: &req.member_id,
        agent_id: &req.agent_id,
        node_id: &req.node_id,
        lease_epoch: epoch,
        submission_id: &sub,
    };
    if let Some(raw) = check_receipt_replay(&mut tx, &key, &req.request_digest).await? {
        let id: String = decode(&raw)?;
        let job = lookup(&mut tx, &id)
            .await?
            .ok_or_else(|| DataError::Decode("missing delivery receipt".into()))?;
        tx.commit().await?;
        return Ok(job);
    }
    if epoch != current
        || row.try_get::<&str, _>("status")? != "LEASED"
        || row.try_get::<Option<&str>, _>("claimed_by")? != Some(req.agent_id.as_str())
        || !row
            .try_get::<Option<f64>, _>("lease_expires_at")?
            .is_some_and(|t| t > req.now)
    {
        return Err(DataError::Conflict(
            "active lease required for verification submission".into(),
        ));
    }
    let draft = req.operation == "verify_draft";
    let used: i32 = row.try_get("verify_attempts_used")?;
    if draft
        && row
            .try_get::<Option<i32>, _>("max_verify_attempts")?
            .is_some_and(|limit| used >= limit)
    {
        return Err(DataError::Conflict(
            "verify attempt budget exhausted".into(),
        ));
    }
    let payload: Payload = decode(&req.request_json)?;
    let goal = obligation(
        &mut tx,
        &req.node_id,
        &payload.proof_body,
        &payload.helpers,
        &payload.imports,
    )
    .await?;
    let policy = current_schedule_policy(&mut tx, req.now).await?;
    let mut expiry = capped_expiry(
        &policy,
        &goal.task_id,
        req.now + req.lease_ttl_seconds.max(1.0),
    );
    if let Some(deadline) = row.try_get::<Option<f64>, _>("session_deadline_at")? {
        expiry = expiry.min(deadline);
    }
    if expiry <= req.now {
        return Err(DataError::Conflict("session deadline reached".into()));
    }
    sqlx::query(
        "UPDATE nodes SET initial_activity_deadline_at=NULL,lease_expires_at=$1,
        verify_attempts_used=verify_attempts_used+$2 WHERE node_id=$3",
    )
    .bind(expiry)
    .bind(i32::from(draft))
    .bind(&req.node_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(TOUCH_SESSION_ACTIVITY)
        .bind(req.now)
        .bind(&req.node_id)
        .bind(epoch)
        .execute(&mut *tx)
        .await?;
    let job_id: String =
        sqlx::query_scalar("SELECT 'vj_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&mut *tx)
            .await?;
    let job = PublicVerificationJobRecord {
        job_id: job_id.clone(),
        operation: req.operation.clone(),
        status: "QUEUED".into(),
        pending: true,
        node_id: req.node_id.clone(),
        node_version: version,
        lease_epoch: epoch,
        submission_id: sub.clone(),
        authenticated_member: req.authenticated_member.clone(),
        instance_session: req.instance_session.clone(),
        explicit_submission: req.explicit_submission,
        ..Default::default()
    };
    let [input_tokens, output_tokens, total_tokens] = payload.tokens;
    let commit = CommitVerifiedProofRequest {
        node_id: req.node_id.clone(),
        agent_id: req.agent_id.clone(),
        member_key: req.member_id.clone(),
        lease_epoch: epoch,
        expected_version: version,
        proof_body: payload.proof_body,
        helpers: payload.helpers,
        imports: goal.imports,
        input_tokens,
        output_tokens,
        total_tokens,
        submission_id: Some(sub.clone()),
        request_digest: Some(req.request_digest.clone()),
        now: req.now,
    };
    let delivery = ExternalProof {
        job: job.clone(),
        environment: environment.clone(),
        source: goal.source,
        signature: goal.signature,
        commit,
    };
    insert_receipt(&mut tx, &key, &req.request_digest, &encode(&job_id)?).await?;
    let dispatch = ReceiptKey {
        operation: "external_pending",
        submission_id: &job_id,
        ..key
    };
    insert_receipt(&mut tx, &dispatch, &req.request_digest, &encode(&delivery)?).await?;
    tx.commit().await?;
    Ok(job)
}

impl PgRepositories {
    /// Keyset scan so a slow worker cannot starve newer deliveries.
    pub async fn pending_proofs(
        &self,
        after: i64,
    ) -> Result<Vec<(i64, ExternalProof, bool)>, DataError> {
        let rows = sqlx::query_as::<_, (i64, String, bool)>(
            "SELECT r.seq,r.result_json,
            coalesce(n.status='LEASED' AND n.lease_epoch=r.lease_epoch AND n.claimed_by=r.agent_id
            AND n.lease_expires_at>extract(epoch from clock_timestamp()),false)
            FROM submission_receipts r JOIN nodes n USING(node_id)
            WHERE r.operation='external_pending' AND r.seq>$1 ORDER BY r.seq LIMIT 16",
        )
        .bind(after)
        .fetch_all(self.pool.pool())
        .await?;
        rows.into_iter()
            .map(|(seq, raw, active)| Ok((seq, decode(&raw)?, active)))
            .collect()
    }

    /// Re-read the parked payload under the original node fence. No transaction
    /// is held while communicating with the verifier.
    pub async fn settle_external_proof(
        &self,
        proof: &ExternalProof,
        settlement: verifier::Settlement,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let mut job = proof.job.clone();
        sqlx::query("SELECT node_id FROM nodes WHERE node_id=$1 FOR UPDATE")
            .bind(&job.node_id)
            .execute(&mut *tx)
            .await?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT result_json FROM submission_receipts
          WHERE operation='external_pending' AND submission_id=$1 FOR UPDATE",
        )
        .bind(&job.job_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(());
        };
        let stored: ExternalProof = decode(&raw)?;
        if &stored != proof {
            return Err(DataError::Conflict("proof delivery changed".into()));
        }
        let (mut result, signed) = settlement
            .into_result(&stored)
            .map_err(|reason| DataError::Conflict(reason.into()))?;
        if result["ok"] == true && job.operation == "submit_proof" {
            let mut commit = stored.commit;
            // Read time after acquiring both locks. A lease may expire while waiting.
            commit.now = sqlx::query_scalar("SELECT extract(epoch from clock_timestamp())::float8")
                .fetch_one(&mut *tx)
                .await?;
            match commit_in_transaction(self, &commit, tx.begin().await?).await {
                Ok(receipt) => result["commit"] = json!(receipt),
                Err(DataError::Conflict(reason)) => {
                    result = json!({"ok":false,"errors":[reason],"retryable":false})
                }
                Err(e) => return Err(e),
            }
        }
        job.pending = false;
        job.status = if result["ok"] == true {
            "DONE"
        } else {
            "FAILED"
        }
        .into();
        job.result_json = Some(encode(&result)?);
        sqlx::query(
            "UPDATE submission_receipts SET operation=$1,result_json=$2
          WHERE operation='external_pending' AND submission_id=$3",
        )
        .bind(format!("external_result:{}", job.job_id))
        .bind(encode(&json!({"job":job, "signed":signed}))?)
        .bind(&job.job_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
