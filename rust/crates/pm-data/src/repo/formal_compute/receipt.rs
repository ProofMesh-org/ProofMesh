use super::decision::digest;
use crate::DataError;
use pm_domain::ExternalVerificationJobRecord;
use serde_json::Value;
use sqlx::PgConnection;

fn mismatch() -> DataError {
    DataError::Conflict(super::FORMAL_RECEIPT_MISMATCH.into())
}

/// Called inside the existing proof transaction. The service has authenticated
/// the signature and pinned signer. Bind its exact receipt to the durable
/// winner here, including the Edge lease (distinct from the node lease).
pub(in crate::repo) async fn verify_decision(
    tx: &mut PgConnection,
    job: &ExternalVerificationJobRecord,
    receipt: Option<&Value>,
    passed: bool,
    worker: Option<&str>,
) -> Result<(), DataError> {
    let pilot = job.verifier_request_id.starts_with("pmformal-")
        || (job.operation == "submit_proof"
            && job.verifier_channel == "pmev"
            && serde_json::from_str::<Value>(&job.verifier_request_json)
                .ok()
                .is_some_and(|v| {
                    v["request_id"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("pmformal-"))
                }));
    if !pilot {
        return if receipt.is_none() {
            Ok(())
        } else {
            Err(mismatch())
        };
    }
    let receipt = receipt.ok_or_else(mismatch)?;
    verify(tx, job, receipt, passed, worker, false).await
}

pub(in crate::repo) async fn verify_late(
    tx: &mut PgConnection,
    job: &ExternalVerificationJobRecord,
    receipt: &Value,
) -> Result<(), DataError> {
    if job.pending {
        return Err(mismatch());
    }
    verify(
        tx,
        job,
        receipt,
        receipt["outcome"] == "passed",
        receipt["worker_id"].as_str(),
        true,
    )
    .await
}

async fn verify(
    tx: &mut PgConnection,
    job: &ExternalVerificationJobRecord,
    receipt: &Value,
    passed: bool,
    worker: Option<&str>,
    late: bool,
) -> Result<(), DataError> {
    let decision_id = receipt["detail"]
        .as_str()
        .and_then(|s| s.split('\n').next())
        .and_then(|s| s.strip_prefix("pmev-decision-v1 "))
        .ok_or_else(mismatch)?;
    let envelope: Value =
        serde_json::from_str(&job.verifier_request_json).map_err(|_| mismatch())?;
    let payload: Value = serde_json::from_str(&job.payload_json).map_err(|_| mismatch())?;
    let signer = &payload["formal_compute"];
    let request_id = envelope["request_id"].as_str().ok_or_else(mismatch)?;
    if job.operation != "submit_proof"
        || job.verifier_channel != "pmev"
        || job.verifier_target != "trusted"
        || !request_id.starts_with("pmformal-")
        || !(request_id == job.verifier_request_id
            || (late && job.verifier_request_id == format!("pending-{}", &job.job_id[3..])))
        || envelope["delivery_id"] != job.job_id
        || envelope["capability"] != "lean4:l1"
        || !envelope
            .as_object()
            .is_some_and(|m| m.len() == 11 && m.iter().all(|(k, v)| receipt.get(k) == Some(v)))
        || receipt.as_object().map(|m| m.len()) != Some(19)
        || receipt["worker_id"] != signer["worker_id"]
        || !receipt["worker_id"].is_string()
        || receipt["trusted"] != true
        || (passed
            && (worker != receipt["worker_id"].as_str()
                || receipt["outcome"] != "passed"
                || !receipt["failure_class"].is_null()))
        || (!passed
            && (receipt["outcome"] != "failed" || receipt["failure_class"] != "proof_rejected"))
    {
        return Err(mismatch());
    }
    let winner: Value = sqlx::query_scalar(
        "SELECT request FROM formal_compute_decisions
         WHERE decision_id = $1 AND job_id = $2 AND request_id = $3 AND approved",
    )
    .bind(decision_id)
    .bind(&job.job_id)
    .bind(request_id)
    .fetch_optional(tx)
    .await?
    .ok_or_else(mismatch)?;
    if winner["request_sha256"] != digest(&envelope)
        || winner["center_id"] != signer["center_id"]
        || winner["passed"] != passed
        || winner["lease_id"] != receipt["lease_id"]
        || winner["lease_epoch"] != receipt["epoch"]
        || winner["attempt"] != receipt["attempt"]
    {
        return Err(mismatch());
    }
    if !passed && !late {
        let result: Value = serde_json::from_str(job.result_json.as_deref().ok_or_else(mismatch)?)
            .map_err(|_| mismatch())?;
        if result["execution_class"] != "PROOF_REJECTED"
            || result["verified"] != false
            || result["ok"] != false
            || result["trusted"] != true
            || result["verifier_worker_id"] != receipt["worker_id"]
        {
            return Err(mismatch());
        }
    }
    Ok(())
}
