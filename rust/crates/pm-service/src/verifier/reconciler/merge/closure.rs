use super::*;
use crate::verifier::client::{
    is_valid_verifier_secret, validate_origin, ExternalVerifierConfig, HttpExternalVerifier,
    TrustedVerifierConfig,
};

pub(super) fn setting(key: &str) -> Result<String, DomainError> {
    std::env::var(format!("PM_CLOSURE_{key}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| DomainError::ServiceUnavailable(format!("missing PM_CLOSURE_{key}")))
}

// Dedicated data-only scope. Never send executable paths or use the L1 queue.
pub(super) fn closure_client() -> Result<HttpExternalVerifier, DomainError> {
    let url = validate_origin(&setting("URL")?)
        .map_err(|_| DomainError::ServiceUnavailable("invalid closure origin".into()))?;
    let worker_id = setting("WORKER_ID")?;
    let environment_id = setting("ENVIRONMENT")?;
    let receipt_key = setting("RECEIPT_KEY")?;
    let submit_token = setting("SUBMIT_TOKEN")?;
    if !is_valid_verifier_identifier(&worker_id)
        || worker_id == "*"
        || !is_valid_verifier_identifier(&environment_id)
        || !is_valid_verifier_secret(&receipt_key)
        || !is_valid_verifier_secret(&submit_token)
        || receipt_key == submit_token
    {
        return Err(DomainError::ServiceUnavailable(
            "invalid closure trust configuration".into(),
        ));
    }
    HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            worker_id,
            environment_id,
            receipt_key,
            submit_token,
            fallback_receipt_keys: Vec::new(),
            pmev_receipt_keys: Vec::new(),
            capability: "lean4:closure-v1".into(),
            required_modules: Default::default(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .map_err(DomainError::Internal)
}

// Replay deterministic closure IDs independently of the persisted FULL attempt.
// A restart or a different replica can recover an acknowledged job. Only an
// authenticated pass unlocks preflight. No closure failure rejects the task.
pub(super) enum ClosureStatus {
    Passed(String),
    Enqueued,
    Pending,
    Exhausted,
}

pub(super) async fn poll_closure(
    api: &dyn ExternalVerifierApi,
    mut payload: VerifierLeanPayload,
    generation: &str,
) -> Result<ClosureStatus, DomainError> {
    for attempt in 1..=3 {
        let request = &mut payload.request;
        request.request_id = format!("{generation}-{attempt}");
        request.delivery_id.clone_from(&request.request_id);
        match api.poll_trusted_status(request).await {
            Ok(TrustedJobStatus::Completed {
                trusted: true,
                verified: true,
                outcome,
                failure_class: None,
                receipt_json,
            }) if outcome == "passed" => {
                return Ok(ClosureStatus::Passed(format!(
                    "{} sha256={} artifacts={} receipt={}",
                    request.request_id,
                    request.content_sha256,
                    receipt_json["detail"],
                    hex::encode(Sha256::digest(receipt_json.to_string()))
                )));
            }
            Err(DomainError::NotFound(_)) => {
                api.enqueue_resumable_primary_lean(&payload).await?;
                return Ok(ClosureStatus::Enqueued);
            }
            Ok(TrustedJobStatus::Pending { .. }) => return Ok(ClosureStatus::Pending),
            Err(error) => return Err(error),
            Ok(_) => continue,
        }
    }
    Ok(ClosureStatus::Exhausted)
}
