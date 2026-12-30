use super::permit::{lock_authority, Credential};
use crate::{lease_clock::primary_now, DataError, PgRepositories};
use pm_domain::{FormalDecision, FormalDecisionRequest};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};

pub(super) fn digest(envelope: &Value) -> String {
    let mut sorted = envelope.clone();
    sorted.sort_all_objects();
    format!("{:x}", Sha256::digest(sorted.to_string().as_bytes()))
}

fn conflict() -> DataError {
    DataError::Conflict("formal execution conflicts with frozen request or decision".into())
}

/// Replay *before* checking current permissions, even after revocation, settlement
/// or a lost ACK. An identical request is the only legal reuse of a lease.
async fn replay(
    tx: &mut PgConnection,
    r: &FormalDecisionRequest,
    request: &Value,
) -> Result<Option<FormalDecision>, DataError> {
    let row: Option<(String, bool, bool, bool)> = sqlx::query_as(
        "SELECT decision_id, approved, retired, request = $3 FROM formal_compute_decisions
         WHERE request_id = $1 AND lease_id = $2",
    )
    .bind(&r.request_id)
    .bind(&r.lease_id)
    .bind(request)
    .fetch_optional(tx)
    .await?;
    match row {
        Some((decision_id, approved, retired, true)) => Ok(Some(FormalDecision {
            decision_id,
            approved,
            retired,
        })),
        Some(_) => Err(conflict()),
        None => Ok(None),
    }
}

pub(super) async fn decide(
    repo: &PgRepositories,
    r: &FormalDecisionRequest,
) -> Result<Option<FormalDecision>, DataError> {
    let request = serde_json::to_value(r).map_err(|e| DataError::Decode(e.to_string()))?;
    let mut tx = repo.pool.begin_read_write().await?;
    if let Some(old) = replay(&mut tx, r, &request).await? {
        tx.commit().await?;
        return Ok(Some(old));
    }
    // The service authenticates the center. Ordinary workers can only
    // contribute a positive certificate, never a negative vote.
    if !r.executor_allowed {
        return Err(DataError::Forbidden(
            "formal executor is not configured".into(),
        ));
    }
    let credential = match &r.permit_id {
        Some(id) if r.passed && r.generation > 0 => Credential::Permit(id),
        None if r.generation == 0 => Credential::Reviewer,
        _ => return Err(conflict()),
    };
    let authority = lock_authority(&mut tx, &r.member_id, &r.worker_id, credential).await?;
    if r.passed != r.certificate_sha256.is_some() || r.lease_epoch <= 0 || r.attempt <= 0 {
        return Err(conflict());
    }

    // Lock only the job, never its node. An unacknowledged reservation already
    // contains the immutable envelope. Check again for concurrent decisions
    // using a new READ COMMITTED statement after the lock wait.
    let job = sqlx::query(
        "SELECT job_id, member_id, authenticated_member, pending, verifier_request_id,
                pm_json_extract_jsonb(verifier_request_json,'$') AS envelope,
                pm_json_text(payload_json,'$.formal_compute.center_id') AS center
         FROM external_verification_jobs
         WHERE operation = 'submit_proof' AND verifier_channel = 'pmev'
           AND verifier_target = 'trusted'
           AND pm_json_text(verifier_request_json,'$.request_id') LIKE 'pmformal-%'
           AND pm_json_text(verifier_request_json,'$.request_id') = $1 FOR UPDATE",
    )
    .bind(&r.request_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(old) = replay(&mut tx, r, &request).await? {
        tx.commit().await?;
        return Ok(Some(old));
    }
    let job = job.ok_or_else(conflict)?;
    let job_id: &str = job.try_get("job_id")?;
    let envelope: Value = job.try_get("envelope")?;
    let ack: &str = job.try_get("verifier_request_id")?;
    if job.try_get::<Option<&str>, _>("center")? != Some(&r.center_id)
        || !(ack == r.request_id || ack == format!("pending-{}", &job_id[3..]))
        || envelope["request_id"] != r.request_id
        || envelope["delivery_id"] != job_id
        || envelope["capability"] != "lean4:l1"
        || envelope.as_object().map(|m| m.len()) != Some(11)
        || digest(&envelope) != r.request_sha256
    {
        return Err(conflict());
    }
    let (live, terminal, prior_epoch): (bool, bool, Option<i64>) = sqlx::query_as(
        "SELECT EXISTS (
              SELECT 1 FROM nodes n JOIN external_verification_jobs j ON n.verifying_job_id = j.job_id
              WHERE j.job_id = $1 AND n.status = 'VERIFYING'
                AND n.node_id = j.node_id AND n.version = j.node_version
                AND n.lease_epoch = j.lease_epoch AND n.claimed_by = j.agent_id),
             EXISTS (SELECT 1 FROM formal_compute_decisions WHERE job_id = $1 AND (approved OR retired)),
             (SELECT max((request->>'lease_epoch')::bigint)
                FROM formal_compute_decisions WHERE request_id = $2)",
    )
    .bind(job_id)
    .bind(&r.request_id)
    .fetch_one(&mut *tx)
    .await?;
    // A denied lease can only be replaced by an independent reviewer
    // execution. Returning a restricted lease need not consume an attempt.
    if terminal || prior_epoch.is_some_and(|epoch| r.permit_id.is_some() || r.lease_epoch <= epoch)
    {
        return Err(conflict());
    }
    let now = primary_now(&mut tx).await?;
    let submitter: &str = job.try_get("member_id")?;
    let authenticated: Option<&str> = job.try_get("authenticated_member")?;
    let own_proof = submitter.eq_ignore_ascii_case(&r.member_id)
        || authenticated.is_some_and(|s| s.eq_ignore_ascii_case(&r.member_id));
    let authorized = if let Some(permit_id) = &r.permit_id {
        let permit = match authority {
            Some(auth) => auth.current(&r.center_id, &r.worker_id, &r.scope, now)?,
            None => None,
        };
        !own_proof
            && permit.is_some_and(|p| p.permit_id == *permit_id && p.generation == r.generation)
    } else {
        let env = envelope["environment_id"].as_str().ok_or_else(conflict)?;
        let scope = format!("{:x}", Sha256::digest(format!("formal-center-v1\n{env}")));
        if r.scope != scope {
            return Err(conflict());
        }
        !own_proof && authority.is_some_and(|auth| auth.active(now))
    };
    let retired =
        !job.try_get::<bool, _>("pending")? || !live || (r.permit_id.is_none() && !authorized);
    let approved = !retired && authorized;
    let decision_id = sqlx::query_scalar(
        "INSERT INTO formal_compute_decisions
            (job_id,request_id,lease_id,request,approved,decided_at,retired)
         VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING decision_id",
    )
    .bind(job_id)
    .bind(&r.request_id)
    .bind(&r.lease_id)
    .bind(request)
    .bind(approved)
    .bind(now)
    .bind(retired)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(FormalDecision {
        decision_id,
        approved,
        retired,
    }))
}
