//! v4 project delivery verification reconciliation for `ExternalVerifierBridge`.

mod dispatch;
mod poll;

use super::{contract_identifier, ExternalVerifierBridge};
use crate::verifier::{
    client::VerifierRequestEnvelope,
    lanes::{build_tier, is_specialized_lean},
};
use pm_data::ExternalVerifierRepository;
use pm_domain::DeliveryVerificationCandidate;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// Preserve the tracing target when dispatch and polling run in submodules.
const LOG_TARGET: &str = module_path!();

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
            self.dispatch_pending_delivery(&cand, trusted_env).await
        } else {
            self.poll_dispatched_delivery(&cand, trusted_cap, trusted_env)
                .await
        }
    }
}
