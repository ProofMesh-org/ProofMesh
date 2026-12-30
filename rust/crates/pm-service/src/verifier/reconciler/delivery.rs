//! v4 project delivery verification reconciliation for `ExternalVerifierBridge`.

use super::{contract_identifier, ExternalVerifierBridge, ImportPath, ImportProfile};
use crate::verifier::{
    client::{TrustedJobStatus, VerifierRequestEnvelope},
    lanes::{
        assemble_delivery_lean_observed, assemble_delivery_runner, build_tier, is_specialized_lean,
    },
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

fn envelope(
    cand: &DeliveryVerificationCandidate,
    environment: &str,
    digest: &str,
) -> VerifierRequestEnvelope {
    VerifierRequestEnvelope {
        schema_version: 1,
        request_id: deterministic_v4_request_id(
            &cand.project_id,
            &cand.delivery_id,
            &cand.capability,
            environment,
        ),
        project_id: contract_identifier("proj", &cand.project_id),
        bench_id: cand.bench_id.clone(),
        manifest_version: cand.manifest_version.clone(),
        work_id: contract_identifier("work", &cand.work_id),
        work_version: cand.work_version,
        delivery_id: contract_identifier("del", &cand.delivery_id),
        capability: cand.capability.clone(),
        environment_id: environment.to_owned(),
        content_sha256: digest.to_owned(),
    }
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
        let project = self.delivery_project.as_deref();
        if (is_specialized_lean(trusted_cap) && project.is_none())
            || (project.is_some()
                && trusted_cap.starts_with("lean4:")
                && !is_specialized_lean(trusted_cap)
                && !crate::verifier::is_lean_l1_capability(trusted_cap))
        {
            return 0;
        }
        let tier = if trusted_cap == "lean4:module-build" {
            let Some(tier) = build_tier(trusted_env) else {
                return 0;
            };
            Some(tier)
        } else {
            None
        };
        if let Err(err) = self
            .repo
            .skip_superseded_delivery_verifications(trusted_cap, project, tier)
            .await
        {
            tracing::warn!(error = %err, "failed to sweep superseded v4 delivery verifications");
        }
        if should_stop() {
            return 0;
        }
        let Ok(candidates) = self
            .repo
            .list_active_delivery_verifications(trusted_cap, trusted_env, project, tier, 64)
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
        if cand.capability != trusted_cap
            || self
                .delivery_project
                .as_deref()
                .is_some_and(|p| p != cand.project_id)
        {
            return false;
        }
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
            let req = envelope(&cand, trusted_env, &cand.delivery_content_sha256);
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
        let digest = cand.verifier_content_sha256.as_deref().unwrap_or_default();
        let req = envelope(&cand, trusted_env, digest);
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
