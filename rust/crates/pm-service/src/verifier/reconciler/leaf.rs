//! Bind each leaf check to the Host's frozen statement. Signed evidence about
//! ¬P goes only to the original job, never to the positive proof commit path.
use super::*;
use crate::verifier::assembly::{matches_frozen_source, AssembledLeanLeaf};
use pm_domain::{LeafVerificationContext, RefutationScope};

pub(super) fn matches_refutation_job(
    job: &ExternalVerificationJobRecord,
    request: &VerifierRequestEnvelope,
) -> bool {
    job.verifier_target == "trusted"
        && job.explicit_submission
        && request.capability == "lean4:l1"
        && request.bench_id == crate::verifier::LEAN4_BENCH_ID
        && request.delivery_id == job.job_id
        && request.project_id == contract_identifier("task", &job.task_id)
        && request.work_id == contract_identifier("node", &job.node_id)
        && i32::try_from(request.work_version).ok() == Some(job.node_version)
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(super) async fn prepare_leaf(
        &self,
        ctx: &LeafVerificationContext,
        input: &McpProofDispatchInput,
    ) -> Result<(AssembledLeanLeaf, Value), DomainError> {
        let is_refutation = input.operation == "verify_refutation";
        let assembled = if is_refutation {
            if !input.explicit_submission
                || input.lease_epoch.is_none()
                || input.submission_id.is_none()
                || !input.helpers.is_empty()
                || input.imports.is_some()
            {
                return Err(DomainError::BadRequest(
                    "refutation requires an explicit submission and only a proof body".into(),
                ));
            }
            assemble_refutation_obligation(ctx, &input.proof_body)?
        } else {
            assemble_leaf_obligation(
                ctx,
                &input.proof_body,
                &input.helpers,
                input.imports.as_deref(),
            )?
        };
        let other_bytes = self
            .repo
            .task_other_fragment_bytes(&ctx.task_id, std::slice::from_ref(&ctx.node_id))
            .await
            .map_err(DataError::into_domain)?;
        check_projected_task_bytes(
            &ctx.task_id,
            other_bytes,
            ctx.statement.len(),
            input.proof_body.len(),
            input.helpers.len(),
        )?;
        let stored_payload = if is_refutation {
            json!({
                "lean_source": assembled.source,
                "scope": pm_domain::RefutationScope::from_leaf(ctx)?,
            })
        } else {
            let mut payload: Value =
                serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
            if let Some(obj) = payload.as_object_mut() {
                obj.entry("imports")
                    .or_insert_with(|| json!(assembled.effective_imports));
            }
            payload
        };
        Ok((assembled, stored_payload))
    }

    pub(super) async fn record_refutation(
        &self,
        job: ExternalVerificationJobRecord,
        request: &VerifierRequestEnvelope,
        receipt: &Value,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        #[derive(serde::Deserialize)]
        struct Payload {
            scope: RefutationScope,
            lean_source: String,
        }
        let Ok(Payload { scope, lean_source }) = serde_json::from_str(&job.payload_json) else {
            return self
                .complete_corrupt_payload_fault(job, "missing frozen refutation context", now)
                .await;
        };
        if !matches_frozen_source(&lean_source, &request.content_sha256) {
            return self
                .complete_corrupt_payload_fault(job, "refutation source digest mismatch", now)
                .await;
        }
        // `ok` concerns this operation only. `verified` always refers to P.
        let result = json!({
            "ok": true, "verified": false, "trusted": true, "draft_only": false,
            "compiler_checked": true, "retryable": false, "outcome": "passed",
            "verifiable_fact": "Lean checked the negated frozen statement under the recorded hypotheses",
            "verifier_worker_id": receipt["worker_id"], "peak_rss_mb": extract_peak_rss_mb(receipt),
            "refutation": {
                "task_id": job.task_id, "node_id": job.node_id, "node_version": job.node_version,
                "scope": scope, "content_sha256": request.content_sha256,
                "manual_review_required": true,
            }
        });
        let settled = self
            .repo
            .complete_refutation_job(&job, &scope, result, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(settled.to_public())
    }
}
