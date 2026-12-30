use super::{envelope, ExternalVerifierBridge};
use crate::metrics::{ImportPath, ImportProfile};
use crate::verifier::lanes::{
    assemble_delivery_lean_observed, assemble_delivery_runner, is_specialized_lean,
};
use pm_data::ExternalVerifierRepository;
use pm_domain::{DeliveryVerificationCandidate, DomainError};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(super) async fn dispatch_pending_delivery(
        &self,
        cand: &DeliveryVerificationCandidate,
        trusted_env: &str,
    ) -> bool {
        // Never dispatch rejected (`needs_revision`) or superseded deliveries.
        if cand.review_status == "needs_revision" || cand.work_version != cand.current_work_version
        {
            return self
                .record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "skipped",
                    "unverified",
                    None,
                    None,
                )
                .await;
        }
        // Manual acceptance can precede the first verifier sweep. Match
        // the same review/work pairs as list_active_delivery_verifications.
        if !cand.bench_enabled
            || !matches!(
                (cand.review_status.as_str(), cand.work_status.as_str()),
                ("pending", "SUBMITTED") | ("accepted", "ACCEPTED")
            )
        {
            return false;
        }
        let req = envelope(cand, trusted_env, &cand.delivery_content_sha256);
        let request_id = req.request_id.clone();
        let dispatch_res = if crate::verifier::is_lean_l1_capability(&req.capability)
            || is_specialized_lean(&req.capability)
        {
            match assemble_delivery_lean_observed(
                req,
                &cand.delivery_kind,
                &cand.work_spec,
                &cand.content,
                |imports| {
                    self.import_metrics
                        .record(ImportPath::Delivery, ImportProfile::classify(imports))
                },
            ) {
                Ok(Some(payload)) => self
                    .api
                    .enqueue_trusted_lean(&payload)
                    .await
                    .map(|_| payload.request),
                Ok(None) | Err(_) => {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        project_id = %cand.project_id, delivery_id = %cand.delivery_id,
                        "no matching frozen Lean input; keeping delivery unverified"
                    );
                    return self
                        .record_v4_outcome(
                            &cand.project_id,
                            &cand.delivery_id,
                            "skipped",
                            "unverified",
                            None,
                            None,
                        )
                        .await;
                }
            }
        } else if req.capability.starts_with("lean4:") {
            // Never downgrade an unknown Lean capability to a generic Runner request.
            return self
                .record_v4_outcome(
                    &cand.project_id,
                    &cand.delivery_id,
                    "skipped",
                    "unverified",
                    None,
                    None,
                )
                .await;
        } else {
            match assemble_delivery_runner(req, &cand.work_spec, &cand.content) {
                Ok(Some(payload)) => self
                    .api
                    .enqueue_trusted_runner(&payload)
                    .await
                    .map(|_| payload.request),
                Ok(None) | Err(_) => {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        project_id = %cand.project_id, delivery_id = %cand.delivery_id,
                        "no matching runner_v1 work spec input; keeping delivery unverified"
                    );
                    return self
                        .record_v4_outcome(
                            &cand.project_id,
                            &cand.delivery_id,
                            "skipped",
                            "unverified",
                            None,
                            None,
                        )
                        .await;
                }
            }
        };

        match dispatch_res {
            Ok(req) => match serde_json::to_string(&req) {
                Ok(req_json) => {
                    match self
                        .repo
                        .mark_delivery_dispatched(
                            &cand.project_id,
                            &cand.delivery_id,
                            trusted_env,
                            &request_id,
                            &req_json,
                            &req.content_sha256,
                        )
                        .await
                    {
                        Ok(()) => return true,
                        Err(err) => {
                            tracing::warn!(
                                target: super::LOG_TARGET,
                                project_id = %cand.project_id,
                                delivery_id = %cand.delivery_id,
                                error = %err,
                                "failed to mark v4 delivery dispatched"
                            );
                            return false;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        error = %err,
                        "failed to serialize v4 verifier request"
                    );
                    return false;
                }
            },
            Err(DomainError::BadRequest(msg) | DomainError::Conflict(msg)) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    project_id = %cand.project_id,
                    delivery_id = %cand.delivery_id,
                    error = %msg,
                    "permanent v4 delivery verification rejection; marking skipped"
                );
                return self
                    .record_v4_outcome(
                        &cand.project_id,
                        &cand.delivery_id,
                        "skipped",
                        "unverified",
                        None,
                        None,
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    project_id = %cand.project_id,
                    delivery_id = %cand.delivery_id,
                    error = %err,
                    "v4 delivery external verification dispatch deferred"
                );
                self.touch_v4(&cand.project_id, &cand.delivery_id).await;
            }
        }
        false
    }
}
