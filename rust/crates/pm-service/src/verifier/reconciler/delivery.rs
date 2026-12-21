//! v4 project delivery verification reconciliation for `ExternalVerifierBridge`.

use super::{contract_identifier, ExternalVerifierBridge};
use crate::verifier::{
    assembly::assemble_v4_lean_delivery,
    client::{TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope},
};
use pm_data::ExternalVerifierRepository;
use pm_domain::{DeliveryVerificationCandidate, DomainError};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn deterministic_v4_request_id(
    project_id: &str,
    delivery_id: &str,
    capability: &str,
    environment_id: &str,
) -> String {
    let seed = json!([project_id, delivery_id, capability, environment_id]).to_string();
    let hash = hex::encode(Sha256::digest(seed.as_bytes()));
    format!("v4-{}", &hash[..48])
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    /// Background sweep dispatching and reconciling v4 project deliveries.
    /// Never blocks project collaboration or mutates `review_status`.
    pub async fn reconcile_delivery_verifications(&self) -> usize {
        self.reconcile_delivery_verifications_until(&|| false).await
    }

    /// Shutdown-aware variant for background loops.
    pub async fn reconcile_delivery_verifications_until(
        &self,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> usize {
        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return 0;
        };
        if let Err(err) = self.repo.skip_superseded_delivery_verifications().await {
            tracing::warn!(error = %err, "failed to sweep superseded v4 delivery verifications");
        }
        if should_stop() {
            return 0;
        }
        let Ok(candidates) = self
            .repo
            .list_active_delivery_verifications(trusted_cap, 64)
            .await
        else {
            tracing::warn!("failed to list active v4 delivery verifications");
            return 0;
        };
        let mut progressed = 0;
        for cand in candidates {
            if should_stop() {
                break;
            }
            if self
                .reconcile_one_delivery(cand, trusted_cap, trusted_env)
                .await
            {
                progressed += 1;
            }
        }
        progressed
    }

    async fn record_v4_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        receipt_json: Option<&Value>,
    ) -> bool {
        match self
            .repo
            .record_delivery_verification_outcome(
                project_id,
                delivery_id,
                dispatch_state,
                verification_status,
                outcome,
                receipt_json,
            )
            .await
        {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(
                    project_id,
                    delivery_id,
                    dispatch_state,
                    error = %err,
                    "failed to persist v4 delivery verification outcome"
                );
                false
            }
        }
    }

    async fn touch_v4(&self, project_id: &str, delivery_id: &str) {
        if let Err(err) = self
            .repo
            .touch_delivery_verification(project_id, delivery_id)
            .await
        {
            tracing::warn!(
                project_id,
                delivery_id,
                error = %err,
                "failed to rotate deferred v4 delivery verification"
            );
        }
    }

    async fn reconcile_one_delivery(
        &self,
        cand: DeliveryVerificationCandidate,
        trusted_cap: &str,
        trusted_env: &str,
    ) -> bool {
        if cand.dispatch_state == "pending_dispatch" {
            // Never dispatch rejected (`needs_revision`) or superseded deliveries.
            if cand.review_status == "needs_revision"
                || cand.work_version != cand.current_work_version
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
            if !cand.bench_enabled
                || cand.review_status != "pending"
                || !matches!(cand.work_status.as_str(), "SUBMITTED" | "ACCEPTED")
                || cand.capability != trusted_cap
            {
                return false;
            }
            let request_id = deterministic_v4_request_id(
                &cand.project_id,
                &cand.delivery_id,
                &cand.capability,
                trusted_env,
            );
            let dispatch_res = if cand.capability == "lean4:l1" {
                match assemble_v4_lean_delivery(
                    &cand.work_id,
                    &cand.delivery_kind,
                    &cand.work_spec,
                    &cand.content,
                ) {
                    Ok(Some(assembled)) => {
                        let req = VerifierRequestEnvelope {
                            schema_version: 1,
                            request_id: request_id.clone(),
                            project_id: contract_identifier("proj", &cand.project_id),
                            bench_id: cand.bench_id.clone(),
                            manifest_version: cand.manifest_version.clone(),
                            work_id: contract_identifier("work", &cand.work_id),
                            work_version: cand.work_version,
                            delivery_id: contract_identifier("del", &cand.delivery_id),
                            capability: cand.capability.clone(),
                            environment_id: trusted_env.to_owned(),
                            content_sha256: assembled.content_sha256.clone(),
                        };
                        let payload = VerifierLeanPayload {
                            request: req.clone(),
                            source: assembled.source,
                            signatures: vec![assembled.signature],
                            allowed_imports: assembled.allowed_imports,
                            target_module: None,
                        };
                        self.api
                            .enqueue_trusted_lean(&payload)
                            .await
                            .map(|_| (req, assembled.content_sha256))
                    }
                    Ok(None) => {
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
                            project_id = %cand.project_id,
                            delivery_id = %cand.delivery_id,
                            error = %err,
                            "v4 Lean delivery rejected during assembly; keeping unverified"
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
            } else if cand.capability == "lean4:l1-glue" {
                // Glue decomposition assembly is not supported by leaf verifier;
                // skip cleanly instead of blocking the queue.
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
                let req = VerifierRequestEnvelope {
                    schema_version: 1,
                    request_id: request_id.clone(),
                    project_id: contract_identifier("proj", &cand.project_id),
                    bench_id: cand.bench_id.clone(),
                    manifest_version: cand.manifest_version.clone(),
                    work_id: contract_identifier("work", &cand.work_id),
                    work_version: cand.work_version,
                    delivery_id: contract_identifier("del", &cand.delivery_id),
                    capability: cand.capability.clone(),
                    environment_id: trusted_env.to_owned(),
                    content_sha256: cand.delivery_content_sha256.clone(),
                };
                self.api
                    .enqueue_trusted_request(&req)
                    .await
                    .map(|_| (req, cand.delivery_content_sha256.clone()))
            };

            match dispatch_res {
                Ok((req, verifier_sha)) => match serde_json::to_string(&req) {
                    Ok(req_json) => {
                        match self
                            .repo
                            .mark_delivery_dispatched(
                                &cand.project_id,
                                &cand.delivery_id,
                                trusted_env,
                                &request_id,
                                &req_json,
                                &verifier_sha,
                            )
                            .await
                        {
                            Ok(()) => return true,
                            Err(err) => {
                                tracing::warn!(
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
                        tracing::warn!(error = %err, "failed to serialize v4 verifier request");
                        return false;
                    }
                },
                Err(DomainError::BadRequest(msg) | DomainError::Conflict(msg)) => {
                    tracing::warn!(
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
                        project_id = %cand.project_id,
                        delivery_id = %cand.delivery_id,
                        error = %err,
                        "v4 delivery external verification dispatch deferred"
                    );
                    self.touch_v4(&cand.project_id, &cand.delivery_id).await;
                }
            }
            return false;
        }

        // `dispatched`: poll status and persist signed verdict.
        let Some(raw_req) = cand.verifier_request_json.as_deref() else {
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
        };
        let Ok(req) = serde_json::from_str::<VerifierRequestEnvelope>(raw_req) else {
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
        };
        if cand.verifier_content_sha256.as_deref() != Some(req.content_sha256.as_str()) {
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
            Ok(TrustedJobStatus::Exhausted) => {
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
                let verification_status = if verified { "verified" } else { "unverified" };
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
