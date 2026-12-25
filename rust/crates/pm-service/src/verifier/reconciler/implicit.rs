//! Shared implicit replay for proofs, drafts and decompositions.

use super::ExternalVerifierBridge;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    DomainError, ExternalVerificationJobRecord, ImplicitSubmission, SubmissionReceiptKey,
};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    /// A failed job has exactly one successor key, even across Host restarts.
    /// Concurrent callers racing to claim it meet at the existing node lock
    /// and unique submission key. Only the reservation winner enqueues.
    pub(super) async fn implicit_submission(
        &self,
        key: SubmissionReceiptKey,
        digest: &str,
        can_read: impl Fn(&ExternalVerificationJobRecord) -> bool,
    ) -> Result<ImplicitSubmission, DomainError> {
        let check = |existing: &ExternalVerificationJobRecord| {
            if !can_read(existing) {
                return Err(DomainError::Forbidden(
                    "verification job belongs to another member or session".into(),
                ));
            }
            if existing.request_digest != digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            Ok(())
        };
        let Some(base) = self
            .repo
            .find_external_job_by_key(
                &key.operation,
                &key.member_id,
                &key.agent_id,
                &key.node_id,
                key.lease_epoch,
                &key.submission_id,
            )
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(ImplicitSubmission::Reserve(key.submission_id));
        };
        check(&base)?;
        if !super::job_is_retryable_failure(&base) {
            return Ok(ImplicitSubmission::Replay(Box::new(base)));
        }
        let attempt = self
            .repo
            .resolve_implicit_retry(&base)
            .await
            .map_err(DataError::into_domain)?;
        if let ImplicitSubmission::Replay(job) = &attempt {
            check(job)?;
        }
        Ok(attempt)
    }
}
