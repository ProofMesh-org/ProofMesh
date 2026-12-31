mod dispatch;
mod settlement;
mod validation;

use super::{auto_close::inline_candidates, ExternalVerifierBridge};
use crate::metrics::{ImportPath, ImportProfile};
use crate::verifier::{
    assembly::{
        assemble_glue_obligation, assemble_leaf_obligation, specialize_glue, AssembledLeanLeaf,
    },
    client::{is_confirmed_unsent, VerifierLeanPayload, VerifierRequestEnvelope},
};
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionRequest, DecompositionVerificationContext, DomainError,
    ExternalVerificationJobRecord, PublicVerificationJobRecord,
};
use serde_json::json;
use std::time::Instant;

// A pending job stores the original submission and a selection, never an
// unverified replacement proof. Old jobs still contain a bare commit request.
#[derive(serde::Serialize, serde::Deserialize)]
struct InlinePlan {
    original: CommitDecompositionRequest,
    #[serde(default)]
    auto_close: Vec<String>,
}

impl InlinePlan {
    fn assemble(
        &self,
        ctx: &DecompositionVerificationContext,
    ) -> Result<(CommitDecompositionRequest, AssembledLeanLeaf), DomainError> {
        let mut req = self.original.clone();
        inline_candidates(&mut req, &self.auto_close)?;
        // Retain the validated imports used by the inlined proofs, including
        // modules that entered the original obligation through removed holes.
        let assembled = if req.children.is_empty() && req.shared_child_ids.is_empty() {
            specialize_glue(&ctx.leaf, &mut req.glue_proof)?;
            assemble_leaf_obligation(
                &ctx.leaf,
                &req.glue_proof,
                &req.glue_helpers,
                Some(&req.parent_imports),
            )?
        } else {
            assemble_glue_obligation(
                ctx,
                &req.children,
                &req.glue_proof,
                &req.glue_helpers,
                Some(&req.parent_imports),
            )?
        };
        req.parent_imports = assembled.effective_imports.iter().cloned().collect();
        Ok((req, assembled))
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(super) async fn settle_inline_plan(
        &self,
        job: &ExternalVerificationJobRecord,
        request: &VerifierRequestEnvelope,
        verified: bool,
        worker: Option<&str>,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let started = Instant::now();
        let plan: InlinePlan = match serde_json::from_str(&job.payload_json) {
            Ok(plan) => plan,
            Err(err) => {
                tracing::error!(
                    job_id = %job.job_id,
                    operation = %job.operation,
                    node_id = %job.node_id,
                    error = %err,
                    "corrupt stored auto-close selection; completing job as terminal fault"
                );
                return self
                    .complete_corrupt_payload_fault(
                        job.clone(),
                        "corrupt stored auto-close selection",
                        now,
                    )
                    .await;
            }
        };
        let req = &plan.original;
        let ctx = match self
            .repo
            .load_decomposition_verification_context(&req.parent_node_id, &req.shared_child_ids)
            .await
        {
            Ok(ctx) => ctx,
            Err(DataError::NotFound(_) | DataError::Conflict(_)) => None,
            Err(err) => return Err(err.into_domain()),
        };
        let Some(ctx) = ctx.filter(|c| {
            c.leaf.node_version == job.node_version
                && c.leaf.lease_epoch == job.lease_epoch
                && c.leaf.status == "LEASED"
                && c.leaf.claimed_by.as_deref() == Some(&job.agent_id)
                && c.leaf.lease_expires_at.is_some_and(|expiry| expiry > now)
        }) else {
            let result = json!({"ok":false,"execution_class":"LEASE_CONFLICT","error":"decomposition context or lease changed during auto-close"});
            return Ok(self
                .repo
                .complete_external_job(
                    &job.job_id,
                    &job.verifier_request_json,
                    &result.to_string(),
                    false,
                    now,
                )
                .await
                .map_err(DataError::into_domain)?
                .as_ref()
                .unwrap_or(job)
                .to_public());
        };
        if verified {
            if let Ok((mut rewritten, assembled)) = plan.assemble(&ctx) {
                if assembled.content_sha256 == request.content_sha256 {
                    let now = now + started.elapsed().as_secs_f64();
                    rewritten.now = now;
                    let record = self
                        .repo
                        .commit_decomposition_and_complete_job(
                            &rewritten,
                            &job.job_id,
                            &job.verifier_request_json,
                            worker,
                            now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(record.to_public());
                }
            }
        }
        // A draft false positive or an assembly change across a restart must
        // never authorize a rewrite. Verify the original once under a distinct,
        // deterministic request ID so racing pollers cannot create extra jobs.
        let Ok(original) = assemble_glue_obligation(
            &ctx,
            &req.children,
            &req.glue_proof,
            &req.glue_helpers,
            Some(&req.parent_imports),
        ) else {
            return self
                .complete_permanent_mcp_fault(
                    job.clone(),
                    "original decomposition no longer assembles",
                    now,
                )
                .await;
        };
        let mut fallback = request.clone();
        fallback.bench_id = crate::verifier::LEAN4_BENCH_ID.into();
        fallback.request_id = format!("pmjob-{}", &job.job_id[3..]);
        fallback.content_sha256 = original.content_sha256;
        let payload = VerifierLeanPayload {
            request: fallback,
            source: original.source,
            signatures: vec![original.signature],
            allowed_imports: original.allowed_imports,
            target_module: None,
            allow_sorry: false,
            submitter_member_id: Some(req.member_key.clone()),
        };
        // Persist the polling identity before sending. Only the winner of
        // this plan change may enqueue the original after an inline failure.
        let Some(reserved) = self
            .repo
            .replace_decomposition_plan(
                job,
                &format!("pending-{}", &job.job_id[3..]),
                &json!(payload.request).to_string(),
                &json!(req).to_string(),
                now + started.elapsed().as_secs_f64(),
            )
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(self
                .repo
                .get_external_job(&job.job_id)
                .await
                .map_err(DataError::into_domain)?
                .as_ref()
                .unwrap_or(job)
                .to_public());
        };
        self.import_metrics.record(
            ImportPath::Decompose,
            ImportProfile::classify(&original.effective_imports),
        );
        match self.api.enqueue_trusted_lean(&payload).await {
            Ok(_) => {}
            Err(err)
                if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                    || is_confirmed_unsent(&err) =>
            {
                return self
                    .complete_permanent_mcp_fault(
                        reserved,
                        "verifier rejected original decomposition request",
                        now,
                    )
                    .await;
            }
            Err(err) => return Err(err),
        }
        let record = self
            .repo
            .attach_external_job_request(
                &reserved.job_id,
                &payload.request.request_id,
                &reserved.verifier_request_json,
                now + started.elapsed().as_secs_f64(),
            )
            .await
            .map_err(DataError::into_domain)?;
        tracing::info!(job_id = %job.job_id, extra_formal_checks = 1, "verifying original decomposition after auto-close");
        Ok(record.as_ref().unwrap_or(&reserved).to_public())
    }
}
