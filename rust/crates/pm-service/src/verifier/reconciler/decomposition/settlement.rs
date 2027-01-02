use super::{ExternalVerifierBridge, ReconciledMcpJob};
use crate::verifier::McpDecompositionOutcome;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionOutcome, DomainError, ExternalVerificationJobRecord,
    PublicVerificationJobRecord,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(in crate::verifier::reconciler) fn project_settled_decomposition(
        public: PublicVerificationJobRecord,
        replayed: bool,
        did_commit: bool,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let val: Value = public
            .result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null);
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            let mut outcome: CommitDecompositionOutcome =
                serde_json::from_value(val["decomposition"].clone()).map_err(|_| {
                    DomainError::Internal("corrupt stored decomposition outcome".into())
                })?;
            if replayed {
                outcome.replayed = true;
            }
            let did_commit = did_commit && !outcome.replayed;
            return Ok(McpDecompositionOutcome::Committed {
                outcome: Box::new(outcome),
                did_commit,
            });
        }

        let exec_class = val
            .get("execution_class")
            .and_then(Value::as_str)
            .unwrap_or("PROOF_REJECTED");
        let retryable = val
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error_msg = val
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("glue verification failed");
        if exec_class == "LEASE_CONFLICT" {
            return Err(DomainError::Conflict(error_msg.to_string()));
        }
        if retryable {
            return Err(DomainError::ServiceUnavailable(format!(
                "glue verification infrastructure error (job_id={}): {error_msg}",
                public.job_id
            )));
        }

        let diagnostic = val
            .get("diagnostic")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let lean_error_digest = val
            .get("lean_error_digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let errors = val
            .get("errors")
            .cloned()
            .filter(Value::is_array)
            .unwrap_or_else(|| {
                json!(
                    super::super::diagnostics::Diagnostics::from_detail(false, Some(&diagnostic))
                        .errors
                )
            });
        let verifiable_fact = val
            .get("verifiable_fact")
            .and_then(Value::as_str)
            .unwrap_or("Lean rejected the decomposition glue");
        Ok(McpDecompositionOutcome::Rejected(json!({
            "ok": false,
            "verified": false,
            "trusted": val.get("trusted").and_then(Value::as_bool).unwrap_or(true),
            "compiler_checked": val.get("compiler_checked").and_then(Value::as_bool).unwrap_or(true),
            "job_id": public.job_id,
            "operation": public.operation,
            "node_id": public.node_id,
            "lease_epoch": public.lease_epoch,
            "execution_class": exec_class,
            "error_code": val
                .get("error_code")
                .and_then(Value::as_str)
                .unwrap_or("COMPILE_ERROR"),
            "retryable": false,
            "error": "glue verification failed",
            "errors": errors,
            "warning_count": val.get("warning_count").and_then(Value::as_u64).unwrap_or(0),
            "diagnostic": diagnostic,
            "lean_error_digest": lean_error_digest,
            "verifiable_fact": verifiable_fact,
        })))
    }

    fn pending_decomposition_error(job_id: &str, lease_epoch: i32) -> DomainError {
        DomainError::ServiceUnavailable(format!(
            "glue verification pending (job_id={job_id}, lease_epoch={lease_epoch}). Retry with the original parameters and submission_id, or poll get_verification_job"
        ))
    }

    pub(in crate::verifier::reconciler) async fn wait_and_settle_decomposition(
        &self,
        job: ExternalVerificationJobRecord,
        base_now: f64,
        already_settled_before_call: bool,
        dispatch_started: Instant,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let job_id = job.job_id.clone();
        let lease_epoch = job.lease_epoch;
        let reconciled = self
            .wait_for_glue_job(job, base_now, dispatch_started)
            .await?
            .ok_or_else(|| Self::pending_decomposition_error(&job_id, lease_epoch))?;
        Self::project_settled_decomposition(
            reconciled.record,
            already_settled_before_call,
            reconciled.did_commit,
        )
    }

    /// Both decomposition and lease-free replan calls can resume a Host job.
    /// The caller projects a deadline into its own pending response.
    pub(in crate::verifier::reconciler) async fn wait_for_glue_job(
        &self,
        mut job: ExternalVerificationJobRecord,
        base_now: f64,
        dispatch_started: Instant,
    ) -> Result<Option<ReconciledMcpJob>, DomainError> {
        let mut delay = Duration::from_millis(250);
        let job_id = job.job_id.clone();
        let deadline = dispatch_started + self.glue_inline_wait;
        let mut first_attempt = true;
        loop {
            let now = base_now + dispatch_started.elapsed().as_secs_f64();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let reconciled = if first_attempt && self.glue_inline_wait.is_zero() {
                self.reconcile_mcp_record(job, now, false).await?
            } else if remaining.is_zero() {
                return Ok(None);
            } else {
                match tokio::time::timeout(remaining, self.reconcile_mcp_record(job, now, false))
                    .await
                {
                    Ok(result) => result?,
                    Err(_) => return Ok(None),
                }
            };
            first_attempt = false;
            if !reconciled.record.pending {
                return Ok(Some(reconciled));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(Duration::from_secs(2));
            job = self
                .repo
                .get_external_job(&job_id)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| DomainError::NotFound(format!("verification job {job_id}")))?;
        }
    }
}
