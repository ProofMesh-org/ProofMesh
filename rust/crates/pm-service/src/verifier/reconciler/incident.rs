//! Explicit Host-admin recovery of a bounded set of incident job IDs.
use super::{ExternalVerifierBridge, VerifierRequestEnvelope};
use crate::auth::AuthContext;
use pm_data::{repo::PgRepositories, DataError, ExternalVerifierRepository};
use pm_domain::{DomainError, ExternalVerificationJobRecord};
use serde_json::{json, Value};
use std::collections::HashSet;

pub type SubmissionRecovery = ExternalVerifierBridge<PgRepositories>;

fn eligible_failure(result: &Value) -> bool {
    // ENV_FAULT alone also covers malformed receipts and unknown outcomes.
    result["outcome"] == "infra_fault"
        && result["failure_class"] == "environment"
        && result["execution_class"] == "ENV_FAULT"
        && result["ok"] == false
        && result["verified"] == false
        && result["draft_only"] == false
        && result["compiler_checked"] == false
        && result["retryable"] == true
}

fn candidate(job: &ExternalVerificationJobRecord) -> Result<String, &'static str> {
    if job.operation != "submit_proof" || job.verifier_target != "trusted" {
        return Err("not_trusted_submit");
    }
    if job.pending || job.status != "DONE" {
        return Err("not_terminal");
    }
    if !job
        .result_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .is_some_and(|v: Value| eligible_failure(&v))
    {
        return Err("not_retryable_environment_fault");
    }
    // The live board credits the member prefix of nodes.contributor, while
    // sessions and the verifier use member_id. Both must name the same author.
    if job.member_id.trim().is_empty()
        || job.agent_id.split(':').next() != Some(job.member_id.as_str())
        || job
            .authenticated_member
            .as_ref()
            .is_some_and(|m| m != &job.member_id)
    {
        return Err("author_mismatch");
    }
    serde_json::from_str::<VerifierRequestEnvelope>(&job.verifier_request_json)
        .map(|r| r.content_sha256)
        .map_err(|_| "missing_request")
}

impl SubmissionRecovery {
    pub async fn recover_submissions(
        &self,
        auth: &AuthContext,
        job_ids: &[String],
        execute: bool,
        now: f64,
    ) -> Result<Value, DomainError> {
        if !auth.is_host_admin() || auth.instance_enabled.is_some() {
            return Err(DomainError::Forbidden("host admin required".into()));
        }
        if !(1..=32).contains(&job_ids.len())
            || job_ids
                .iter()
                .any(|id| id.trim().is_empty() || id.len() > 128)
        {
            return Err(DomainError::BadRequest("expected 1 to 32 job IDs".into()));
        }
        let operator = auth.member_id.as_deref().unwrap_or("host-admin");
        let mut seen = HashSet::new();
        let mut items = Vec::with_capacity(job_ids.len());
        let started = std::time::Instant::now();
        for id in job_ids {
            let skip = |reason: &str| json!({"job_id":id,"status":"skipped","reason":reason});
            let Some(job) = self
                .repo
                .get_external_job(id)
                .await
                .map_err(DataError::into_domain)?
            else {
                items.push(skip("not_found"));
                continue;
            };
            let digest = match candidate(&job) {
                Ok(v) => v,
                Err(reason) => {
                    items.push(skip(reason));
                    continue;
                }
            };
            let key = (job.node_id.clone(), digest);
            if seen.contains(&key) {
                items.push(skip("duplicate_proof"));
                continue;
            }
            match self
                .recover_one(
                    &job,
                    operator,
                    execute,
                    now + started.elapsed().as_secs_f64(),
                )
                .await
            {
                Ok((status, new_id)) => {
                    seen.insert(key);
                    let mut item = json!({"job_id":id,"node_id":job.node_id,"member_id":job.member_id,
                        "status":status});
                    if let Some(new_id) = new_id {
                        item["new_job_id"] = json!(new_id);
                    }
                    items.push(item);
                }
                Err(DomainError::Conflict(reason) | DomainError::BadRequest(reason))
                    if reason.len() <= 64
                        && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
                {
                    items.push(skip(&reason))
                }
                Err(DomainError::ServiceUnavailable(_)) => items.push(skip("verifier_unavailable")),
                Err(DomainError::Internal(_)) => items.push(skip("internal_error")),
                Err(_) => items.push(skip("incompatible_input")),
            }
        }
        Ok(json!({"execute":execute,"items":items}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_positive_evidence_for_environment_faults() {
        let fault = json!({
            "outcome":"infra_fault","failure_class":"environment","execution_class":"ENV_FAULT",
            "ok":false,"verified":false,"draft_only":false,"compiler_checked":false,"retryable":true
        });
        assert!(eligible_failure(&fault));
        for (key, value) in [
            ("outcome", json!("failed")),
            ("failure_class", json!("proof_rejected")),
            ("failure_class", json!("unknown")),
            ("execution_class", json!("PROOF_REJECTED")),
            ("ok", json!(true)),
            ("verified", json!(true)),
            ("draft_only", json!(true)),
            ("compiler_checked", json!(true)),
            ("retryable", json!(false)),
        ] {
            let mut other = fault.clone();
            other[key] = value;
            assert!(!eligible_failure(&other), "{key}");
            other.as_object_mut().unwrap().remove(key);
            assert!(!eligible_failure(&other), "missing {key}");
        }
    }
}
