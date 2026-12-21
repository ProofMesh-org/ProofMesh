//! External verifier dispatch and reconciliation bridge for both MCP leaf proof
//! submissions (`submit_proof` / `verify_draft`) and v4 project deliveries.

use super::{
    assembly::{assemble_leaf_obligation, assemble_v4_lean_delivery, is_mathlib_only_imports},
    client::{
        DraftJobStatus, ExternalVerifierApi, TrustedJobStatus, VerifierLeanPayload,
        VerifierRequestEnvelope,
    },
    ExternalVerifierRuntime, McpProofDispatchInput,
};
use async_trait::async_trait;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitVerifiedProofRequest, CreateExternalVerificationJobRequest,
    DeliveryVerificationCandidate, DomainError, ExternalVerificationJobRecord,
    PublicVerificationJobRecord,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn random_job_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("vj_{}", hex::encode(bytes)))
}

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

/// Bridges `ExternalVerifierRepository` (PG16) and `ExternalVerifierApi`
/// (trusted `pm-verifier-server` + optional volunteer `pm-draft-server`).
pub struct ExternalVerifierBridge<R> {
    repo: R,
    api: Arc<dyn ExternalVerifierApi>,
}

impl<R> ExternalVerifierBridge<R> {
    pub fn new(repo: R, api: Arc<dyn ExternalVerifierApi>) -> Self {
        Self { repo, api }
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    async fn reconcile_mcp_record(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        if !job.pending {
            return Ok(job.to_public());
        }
        if job.verifier_target == "draft" {
            return self.reconcile_draft_mcp_job(job, now).await;
        }
        self.reconcile_trusted_mcp_job(job, now).await
    }

    async fn reconcile_draft_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        match self.api.poll_draft_status(&job.verifier_request_id).await {
            Ok(DraftJobStatus::Pending) => Ok(job.to_public()),
            Ok(DraftJobStatus::Completed { outcome }) => {
                // Volunteer draft results are untrusted and NEVER commit proofs.
                let (ok, compiler_checked, execution_class, retryable) = match outcome.as_str() {
                    "passed" => (true, true, Value::Null, false),
                    "failed" => (false, true, json!("PROOF_REJECTED"), false),
                    _ => (false, false, json!("ENV_FAULT"), true),
                };
                let result_json = json!({
                    "ok": ok,
                    "verified": false,
                    "trusted": false,
                    "draft_only": true,
                    "outcome": outcome,
                    "compiler_checked": compiler_checked,
                    "execution_class": execution_class,
                    "retryable": retryable,
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Ok(DraftJobStatus::ExpiredOrLost) => {
                let result_json = json!({
                    "ok": false,
                    "verified": false,
                    "trusted": false,
                    "draft_only": true,
                    "compiler_checked": false,
                    "execution_class": "ENV_FAULT",
                    "retryable": true,
                    "error": "volunteer draft job expired or draft service restarted",
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Err(err) => {
                tracing::warn!(job_id = %job.job_id, error = %err, "draft verifier poll deferred");
                Ok(job.to_public())
            }
        }
    }

    async fn reconcile_trusted_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let request: VerifierRequestEnvelope = serde_json::from_str(&job.verifier_request_json)
            .map_err(|_| DomainError::Internal("corrupt stored verifier request".into()))?;
        match self.api.poll_trusted_status(&request).await {
            Ok(TrustedJobStatus::Pending { .. }) => Ok(job.to_public()),
            Ok(TrustedJobStatus::Exhausted) => {
                let result_json = json!({
                    "ok": false,
                    "verified": false,
                    "trusted": false,
                    "compiler_checked": false,
                    "execution_class": "ENV_FAULT",
                    "retryable": true,
                    "error": "external verifier exhausted retry attempts",
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                trusted,
                failure_class,
                verified,
                ..
            }) => {
                if job.operation == "submit_proof" && verified {
                    let payload: Value = serde_json::from_str(&job.payload_json).map_err(|_| {
                        DomainError::Internal("corrupt stored proof payload".into())
                    })?;
                    let proof_body = payload["proof_body"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let helpers = payload["helpers"].as_str().unwrap_or_default().to_string();
                    let imports: Vec<String> = payload["imports"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let (input_tokens, output_tokens, total_tokens) = payload["tokens"]
                        .as_array()
                        .filter(|arr| arr.len() == 3)
                        .map(|arr| {
                            (
                                arr[0].as_i64().unwrap_or(0),
                                arr[1].as_i64().unwrap_or(0),
                                arr[2].as_i64().unwrap_or(0),
                            )
                        })
                        .unwrap_or((0, 0, 0));
                    let commit_req = CommitVerifiedProofRequest {
                        node_id: job.node_id.clone(),
                        agent_id: job.agent_id.clone(),
                        member_key: job.member_id.clone(),
                        lease_epoch: job.lease_epoch,
                        expected_version: job.node_version,
                        proof_body,
                        helpers,
                        imports,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        submission_id: job.explicit_submission.then(|| job.submission_id.clone()),
                        request_digest: job.explicit_submission.then(|| job.request_digest.clone()),
                        now,
                    };
                    let settled = self
                        .repo
                        .commit_verified_proof_and_complete_job(
                            &commit_req,
                            &job.job_id,
                            &job.submission_id,
                            now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(settled.to_public());
                }

                // Either `verify_draft` (never commits!) or a non-passing verdict.
                let is_draft = job.operation == "verify_draft";
                let (ok, compiler_checked, execution_class, retryable) = match outcome.as_str() {
                    "passed" if verified => (true, true, Value::Null, false),
                    "failed" => (false, true, json!("PROOF_REJECTED"), false),
                    _ => (
                        false,
                        false,
                        json!(match failure_class.as_deref() {
                            Some("resource_limit") => "RESOURCE_LIMIT",
                            Some("timeout") => "TRANSPORT",
                            _ => "ENV_FAULT",
                        }),
                        true,
                    ),
                };
                let result_json = json!({
                    "ok": ok,
                    "verified": verified,
                    "trusted": trusted,
                    "draft_only": is_draft,
                    "outcome": outcome,
                    "failure_class": failure_class,
                    "compiler_checked": compiler_checked,
                    "execution_class": execution_class,
                    "retryable": retryable,
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Err(err) => {
                tracing::warn!(job_id = %job.job_id, error = %err, "trusted verifier poll deferred");
                Ok(job.to_public())
            }
        }
    }

    /// Background sweep reconciling pending MCP external verification jobs.
    pub async fn reconcile_pending_mcp_jobs(&self, now: f64) -> usize {
        let Ok(jobs) = self.repo.list_pending_external_jobs(64).await else {
            tracing::warn!("failed to list pending external verification jobs");
            return 0;
        };
        let mut settled = 0;
        for job in jobs {
            match self.reconcile_mcp_record(job, now).await {
                Ok(public) if !public.pending => settled += 1,
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "reconcile MCP verification job failed"),
            }
        }
        settled
    }

    /// Background sweep dispatching and reconciling v4 project deliveries.
    /// Never blocks project collaboration or mutates `review_status`.
    pub async fn reconcile_delivery_verifications(&self) -> usize {
        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return 0;
        };
        let Ok(candidates) = self.repo.list_active_delivery_verifications(64).await else {
            tracing::warn!("failed to list active v4 delivery verifications");
            return 0;
        };
        let mut progressed = 0;
        for cand in candidates {
            if self
                .reconcile_one_delivery(cand, trusted_cap, trusted_env)
                .await
            {
                progressed += 1;
            }
        }
        progressed
    }

    async fn reconcile_one_delivery(
        &self,
        cand: DeliveryVerificationCandidate,
        trusted_cap: &str,
        trusted_env: &str,
    ) -> bool {
        if cand.dispatch_state == "pending_dispatch" {
            if !cand.bench_enabled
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
            let is_lean = matches!(cand.capability.as_str(), "lean4:l1" | "lean4:l1-glue");
            let dispatch_res = if is_lean {
                match assemble_v4_lean_delivery(&cand.delivery_kind, &cand.content) {
                    Ok(Some(assembled)) => {
                        let req = VerifierRequestEnvelope {
                            schema_version: 1,
                            request_id: request_id.clone(),
                            project_id: cand.project_id.clone(),
                            bench_id: cand.bench_id.clone(),
                            manifest_version: cand.manifest_version.clone(),
                            work_id: cand.work_id.clone(),
                            work_version: cand.work_version,
                            delivery_id: cand.delivery_id.clone(),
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
                        let _ = self
                            .repo
                            .record_delivery_verification_outcome(
                                &cand.project_id,
                                &cand.delivery_id,
                                "skipped",
                                "unverified",
                                None,
                                None,
                            )
                            .await;
                        return true;
                    }
                    Err(err) => {
                        tracing::warn!(
                            project_id = %cand.project_id,
                            delivery_id = %cand.delivery_id,
                            error = %err,
                            "v4 Lean delivery assembly failed; keeping unverified"
                        );
                        let _ = self
                            .repo
                            .record_delivery_verification_outcome(
                                &cand.project_id,
                                &cand.delivery_id,
                                "skipped",
                                "unverified",
                                None,
                                None,
                            )
                            .await;
                        return true;
                    }
                }
            } else {
                let req = VerifierRequestEnvelope {
                    schema_version: 1,
                    request_id: request_id.clone(),
                    project_id: cand.project_id.clone(),
                    bench_id: cand.bench_id.clone(),
                    manifest_version: cand.manifest_version.clone(),
                    work_id: cand.work_id.clone(),
                    work_version: cand.work_version,
                    delivery_id: cand.delivery_id.clone(),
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
                Ok((req, verifier_sha)) => {
                    if let Ok(req_json) = serde_json::to_string(&req) {
                        let _ = self
                            .repo
                            .mark_delivery_dispatched(
                                &cand.project_id,
                                &cand.delivery_id,
                                trusted_env,
                                &request_id,
                                &req_json,
                                &verifier_sha,
                            )
                            .await;
                        return true;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        project_id = %cand.project_id,
                        delivery_id = %cand.delivery_id,
                        error = %err,
                        "v4 delivery external verification dispatch deferred"
                    );
                }
            }
            return false;
        }

        // `dispatched`: poll status and persist signed verdict.
        let Some(raw_req) = cand.verifier_request_json.as_deref() else {
            return false;
        };
        let Ok(req) = serde_json::from_str::<VerifierRequestEnvelope>(raw_req) else {
            return false;
        };
        if cand.verifier_content_sha256.as_deref() != Some(req.content_sha256.as_str()) {
            return false;
        }
        match self.api.poll_trusted_status(&req).await {
            Ok(TrustedJobStatus::Pending { .. }) => false,
            Ok(TrustedJobStatus::Exhausted) => {
                let _ = self
                    .repo
                    .record_delivery_verification_outcome(
                        &cand.project_id,
                        &cand.delivery_id,
                        "exhausted",
                        "unverified",
                        Some("infra_fault"),
                        None,
                    )
                    .await;
                true
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                verified,
                receipt_json,
                ..
            }) => {
                let verification_status = if verified { "verified" } else { "unverified" };
                let _ = self
                    .repo
                    .record_delivery_verification_outcome(
                        &cand.project_id,
                        &cand.delivery_id,
                        "completed",
                        verification_status,
                        Some(&outcome),
                        Some(&receipt_json),
                    )
                    .await;
                true
            }
            Err(err) => {
                tracing::warn!(
                    project_id = %cand.project_id,
                    delivery_id = %cand.delivery_id,
                    error = %err,
                    "v4 delivery external verification poll deferred"
                );
                false
            }
        }
    }
}

#[async_trait]
impl<R: ExternalVerifierRepository> ExternalVerifierRuntime for ExternalVerifierBridge<R> {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let ctx = self
            .repo
            .load_leaf_verification_context(&input.node_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", input.node_id)))?;

        if ctx.status != "LEASED"
            || ctx.claimed_by.as_deref() != Some(input.agent_id.as_str())
            || !ctx.lease_expires_at.is_some_and(|exp| exp > input.now)
        {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        }
        if let Some(expected_epoch) = input.lease_epoch {
            if expected_epoch != ctx.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }

        let submission_id = input
            .submission_id
            .clone()
            .unwrap_or_else(|| format!("auto_{}", &input.request_digest[..24]));

        if let Some(existing) = self
            .repo
            .find_external_job_by_key(
                &input.operation,
                &input.member_id,
                &input.agent_id,
                &input.node_id,
                ctx.lease_epoch,
                &submission_id,
            )
            .await
            .map_err(DataError::into_domain)?
        {
            if existing.request_digest != input.request_digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            return self.reconcile_mcp_record(existing, input.now).await;
        }

        let assembled = assemble_leaf_obligation(
            &ctx,
            &input.proof_body,
            &input.helpers,
            input.imports.as_deref(),
        )?;
        let job_id = random_job_id()?;
        let effective_imports: Vec<String> = match &input.imports {
            Some(list) => list.clone(),
            None if !ctx.node_imports.is_empty() => ctx.node_imports.clone(),
            None => ctx.task_imports.clone(),
        };
        let mut stored_payload: Value =
            serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = stored_payload.as_object_mut() {
            obj.entry("imports")
                .or_insert_with(|| json!(effective_imports));
        }

        let use_draft = input.operation == "verify_draft"
            && self.api.has_draft()
            && is_mathlib_only_imports(&assembled.allowed_imports);

        let (verifier_target, verifier_request_id, verifier_request_json) = if use_draft {
            let draft_id = self
                .api
                .submit_draft(&assembled.source, &[assembled.signature])
                .await?;
            ("draft".to_owned(), draft_id, "{}".to_owned())
        } else {
            // `submit_proof` ALWAYS requires the trusted verifier; never route to volunteer drafts.
            let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
                return Err(DomainError::ServiceUnavailable(
                    "trusted external verifier is not configured for submit_proof".into(),
                ));
            };
            let req = VerifierRequestEnvelope {
                schema_version: 1,
                request_id: format!("pmjob-{}", &job_id[3..]),
                project_id: ctx.task_id.clone(),
                bench_id: "lean4-proof".into(),
                manifest_version: "1".into(),
                work_id: ctx.node_id.clone(),
                work_version: u64::try_from(ctx.node_version.max(1)).unwrap_or(1),
                delivery_id: job_id.clone(),
                capability: trusted_cap.to_owned(),
                environment_id: trusted_env.to_owned(),
                content_sha256: assembled.content_sha256,
            };
            let lean_payload = VerifierLeanPayload {
                request: req.clone(),
                source: assembled.source,
                signatures: vec![assembled.signature],
                allowed_imports: assembled.allowed_imports,
                target_module: None,
            };
            self.api.enqueue_trusted_lean(&lean_payload).await?;
            let req_json = serde_json::to_string(&req)
                .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
            ("trusted".to_owned(), req.request_id, req_json)
        };

        let created = self
            .repo
            .insert_external_job(&CreateExternalVerificationJobRequest {
                job_id,
                operation: input.operation,
                node_id: ctx.node_id,
                task_id: ctx.task_id,
                node_version: ctx.node_version,
                lease_epoch: ctx.lease_epoch,
                agent_id: input.agent_id,
                member_id: input.member_id,
                authenticated_member: input.authenticated_member,
                instance_session: input.instance_session,
                submission_id,
                explicit_submission: input.explicit_submission,
                request_digest: input.request_digest,
                payload_json: stored_payload.to_string(),
                verifier_target,
                verifier_request_id,
                verifier_request_json,
                now: input.now,
            })
            .await
            .map_err(DataError::into_domain)?;

        Ok(created.to_public())
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let Some(job) = self
            .repo
            .get_external_job(job_id)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        Ok(Some(self.reconcile_mcp_record(job, now).await?))
    }
}

#[cfg(test)]
mod tests;
