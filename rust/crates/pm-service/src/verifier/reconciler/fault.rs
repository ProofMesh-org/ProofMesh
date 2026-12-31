//! Keep inconclusive proof probes separate from authoritative terminal faults.
use super::ExternalVerifierBridge;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{DomainError, ExternalVerificationJobRecord, PublicVerificationJobRecord};
use serde_json::json;

fn environment_fault(job: &ExternalVerificationJobRecord, message: &str) -> String {
    json!({
        "ok": false,
        "verified": false,
        "trusted": false,
        "draft_only": job.operation == "verify_draft",
        "compiler_checked": false,
        "execution_class": "ENV_FAULT",
        "retryable": true,
        "error": message,
    })
    .to_string()
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    /// Missing status can mean a delayed write or lost in-memory PMV state.
    /// A retryable terminal fault would allow an implicit resubmission.
    pub(super) async fn reconcile_unconfirmed_draft(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        self.repo
            .touch_external_job(&job.job_id, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(job.to_public())
    }

    /// A 404, transport failure or invalid receipt cannot win a race against
    /// a valid proof. Only the repository can check whether the original
    /// lease is still eligible, under the same lock as proof settlement.
    pub(super) async fn reconcile_unconfirmed_proof(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let result = environment_fault(
            &job,
            "proof status unavailable after reconciliation or submission superseded",
        );
        let current = self
            .repo
            .reconcile_unconfirmed_proof(&job, &result, now)
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(job);
        Ok(current.to_public())
    }

    pub(super) async fn complete_mcp_fault(
        &self,
        job: ExternalVerificationJobRecord,
        result_json: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let updated = self
            .repo
            .complete_external_job(
                &job.job_id,
                &job.verifier_request_json,
                result_json,
                job.operation == "verify_draft",
                now,
            )
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(job);
        Ok(updated.to_public())
    }

    pub(super) async fn complete_permanent_mcp_fault(
        &self,
        job: ExternalVerificationJobRecord,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let result = environment_fault(&job, message);
        self.complete_mcp_fault(job, &result, now).await
    }

    pub(super) async fn complete_corrupt_payload_fault(
        &self,
        job: ExternalVerificationJobRecord,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let result = json!({
            "ok": false,
            "verified": false,
            "trusted": false,
            "draft_only": job.operation == "verify_draft",
            "compiler_checked": false,
            "execution_class": "CORRUPT_PAYLOAD",
            "error_code": "CORRUPT_PAYLOAD",
            "retryable": false,
            "error": message,
        })
        .to_string();
        self.complete_mcp_fault(job, &result, now).await
    }
}
