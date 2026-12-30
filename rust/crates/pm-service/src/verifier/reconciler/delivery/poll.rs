use super::{envelope, ExternalVerifierBridge};
use crate::verifier::client::{TrustedJobStatus, VerifierRequestEnvelope};
use pm_data::ExternalVerifierRepository;
use pm_domain::{DeliveryVerificationCandidate, DomainError};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(super) async fn poll_dispatched_delivery(
        &self,
        cand: &DeliveryVerificationCandidate,
        trusted_cap: &str,
        trusted_env: &str,
    ) -> bool {
        // `dispatched`: poll status and persist signed verdict.
        let digest = cand.verifier_content_sha256.as_deref().unwrap_or_default();
        let req = envelope(cand, trusted_env, digest);
        // Compare the persisted envelope against the delivery before allowing
        // a network lookup. A valid MAC for another row is not evidence here.
        if cand.environment_id != trusted_env
            || cand.verifier_request_id != req.request_id
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || cand
                .verifier_request_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<VerifierRequestEnvelope>(raw).ok())
                .as_ref()
                != Some(&req)
        {
            return self
                .record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "exhausted",
                    "unverified",
                    Some("infra_fault"),
                    None,
                )
                .await;
        }
        match self.api.poll_trusted_status(&req).await {
            Ok(TrustedJobStatus::Pending { .. }) => {
                self.touch_v4(&cand.project_id, &cand.delivery_id).await;
                false
            }
            Ok(
                TrustedJobStatus::Exhausted
                | TrustedJobStatus::ExhaustedWithDetails { .. }
                | TrustedJobStatus::DraftCompleted { .. },
            ) => {
                self.record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "exhausted",
                    "unverified",
                    Some("infra_fault"),
                    None,
                )
                .await
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                verified,
                receipt_json,
                ..
            }) => {
                // Audit/build/preflight/certificate evidence never promotes a PM proof.
                let verification_status = if verified && trusted_cap == "lean4:l1" {
                    "verified"
                } else {
                    "unverified"
                };
                self.record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "completed",
                    verification_status,
                    Some(&outcome),
                    Some(&receipt_json),
                )
                .await
            }
            Err(DomainError::NotFound(_) | DomainError::Internal(_)) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    project_id = %cand.project_id,
                    delivery_id = %cand.delivery_id,
                    "permanent v4 verification poll error; marking exhausted"
                );
                self.record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "exhausted",
                    "unverified",
                    Some("infra_fault"),
                    None,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    project_id = %cand.project_id,
                    delivery_id = %cand.delivery_id,
                    error = %err,
                    "v4 delivery external verification poll deferred"
                );
                self.touch_v4(&cand.project_id, &cand.delivery_id).await;
                false
            }
        }
    }
}
