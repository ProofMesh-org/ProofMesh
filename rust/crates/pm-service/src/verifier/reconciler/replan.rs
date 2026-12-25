//! Lease-free trusted Lean 4 glue verification for replan proposals,
//! proposal approvals, and child-preserving planner replans.
use super::{contract_identifier, ExternalVerifierBridge};
use crate::verifier::{
    assembly::assemble_glue_obligation,
    client::{TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope},
    is_lean_l1_capability, ReplanGlueVerifyInput, ReplanGlueVerifyOutcome,
};
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{DomainError, ReplanPreflightRequest};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

fn random_replan_request_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("pmreplan-{}", hex::encode(bytes)))
}

// Approval is asynchronous: this budget covers transport only, never a wait
// for a worker to finish. Keep it below the router's default 30s deadline.
const APPROVAL_RPC_BUDGET: Duration = Duration::from_secs(5);
const MAX_APPROVAL_ATTEMPTS: usize = 8;

fn retryable_terminal(status: &TrustedJobStatus) -> bool {
    match status {
        TrustedJobStatus::Exhausted => true,
        TrustedJobStatus::Completed {
            outcome,
            trusted,
            verified: false,
            ..
        } => outcome == "infra_fault" || !trusted,
        _ => false,
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    // The queue is durable and replays equal envelopes. Concurrent first
    // callers can both see 404, but only one gets a new queue entry. Always
    // let the client verify the full request binding and signed receipt.
    async fn approval_status(
        &self,
        proposal_id: &str,
        payload: &mut VerifierLeanPayload,
    ) -> Result<TrustedJobStatus, DomainError> {
        // Both IDs are empty here. The payload binds the assembled source,
        // frozen signature, allowed imports, target version and verifier lane.
        let key = serde_json::to_vec(&(
            "pm-replan-approval-v1",
            proposal_id,
            self.api.lean_replay_scope(),
            &*payload,
        ))
        .map_err(|e| DomainError::Internal(format!("serialize approval key: {e}")))?;
        let base = hex::encode(Sha256::digest(key));
        // Walk only previously *terminal* infrastructure failures. A timeout,
        // transport error, or rejected proof must never mint a new attempt.
        // Bound work per review and dispatch at most one fresh job.
        for attempt in 0..MAX_APPROVAL_ATTEMPTS {
            let id = format!("pmreplan-{base}-{attempt}");
            payload.request.request_id = id.clone();
            payload.request.delivery_id = id;
            match self.api.probe_trusted_status(&payload.request).await {
                Ok(status) if retryable_terminal(&status) => continue,
                Ok(status) => return Ok(status),
                Err(DomainError::NotFound(_)) => {
                    self.api.enqueue_trusted_lean(payload).await?;
                    return match self.api.poll_trusted_status(&payload.request).await {
                        Err(DomainError::NotFound(_)) => Err(DomainError::ServiceUnavailable(
                            "verifier lost the approval request; retry the same proposal".into(),
                        )),
                        result => result,
                    };
                }
                Err(err) => return Err(err),
            }
        }
        Err(DomainError::ServiceUnavailable(format!(
            "approval verification exhausted {MAX_APPROVAL_ATTEMPTS} infrastructure attempts (request_id={})",
            payload.request.request_id
        )))
    }

    // Proposal creation and direct planner execution keep their synchronous contract.
    async fn inline_replan_status(
        &self,
        payload: &VerifierLeanPayload,
        operation: &str,
        started: Instant,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.api.enqueue_trusted_lean(payload).await?;
        let request = &payload.request;
        let deadline = started + self.glue_inline_wait;
        let timed_out = || {
            DomainError::ServiceUnavailable(format!(
                "replan glue verification timed out for {operation} (request_id={}); retry shortly",
                request.request_id
            ))
        };
        let mut delay = Duration::from_millis(250);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let status = if self.glue_inline_wait.is_zero() {
                self.api.poll_trusted_status(request).await?
            } else if remaining.is_zero() {
                return Err(timed_out());
            } else {
                tokio::time::timeout(remaining, self.api.poll_trusted_status(request))
                    .await
                    .map_err(|_| timed_out())??
            };
            if !matches!(status, TrustedJobStatus::Pending { .. }) {
                return Ok(status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out());
            }
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    pub(super) async fn verify_replan_glue_impl(
        &self,
        input: ReplanGlueVerifyInput,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        let started = Instant::now();

        // Check staleness BEFORE loading kept/shared children so an approval
        // targeting a node whose version moved (or became VERIFIED/PRUNED)
        // always reports `Stale` and auto-supersedes even if old children were pruned.
        if input.operation == "approve_replan_proposal" {
            let leaf = self
                .repo
                .load_leaf_verification_context(&input.target_node_id)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| DomainError::NotFound(format!("node {}", input.target_node_id)))?;
            if matches!(leaf.status.as_str(), "PRUNED" | "VERIFIED")
                || input
                    .expected_version
                    .is_some_and(|expected| expected != leaf.node_version)
            {
                return Ok(ReplanGlueVerifyOutcome::Stale {
                    target_status: leaf.status,
                    current_version: leaf.node_version,
                });
            }
        }

        // Read-only structural & DAG preflight before spending external Lean compute.
        self.repo
            .preflight_replan(&ReplanPreflightRequest {
                target_node_id: input.target_node_id.clone(),
                keep_children: input.keep_children.clone(),
                shared_child_ids: input.shared_child_ids.clone(),
                children: input.children.clone(),
                reject_verified_target: input.operation == "propose_replan",
            })
            .await
            .map_err(DataError::into_domain)?;

        // Combine kept direct children and external shared children so
        // `assemble_glue_obligation` binds all pre-existing child hypotheses.
        let mut combined_existing =
            Vec::with_capacity(input.keep_children.len() + input.shared_child_ids.len());
        let mut seen = BTreeSet::new();
        for id in input
            .keep_children
            .iter()
            .chain(input.shared_child_ids.iter())
        {
            if seen.insert(id.as_str()) {
                combined_existing.push(id.clone());
            }
        }

        let ctx = self
            .repo
            .load_decomposition_verification_context(&input.target_node_id, &combined_existing)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", input.target_node_id)))?;

        if input.operation == "propose_replan"
            && matches!(ctx.leaf.status.as_str(), "PRUNED" | "VERIFIED")
        {
            return Err(DomainError::Conflict(format!(
                "cannot propose replan for {} node",
                ctx.leaf.status
            )));
        }
        if input.operation == "approve_replan_proposal"
            && (matches!(ctx.leaf.status.as_str(), "PRUNED" | "VERIFIED")
                || input
                    .expected_version
                    .is_some_and(|expected| expected != ctx.leaf.node_version))
        {
            return Ok(ReplanGlueVerifyOutcome::Stale {
                target_status: ctx.leaf.status,
                current_version: ctx.leaf.node_version,
            });
        }
        if ctx.leaf.status == "PRUNED" {
            return Err(DomainError::Conflict("cannot replan a pruned node".into()));
        }
        if let Some(expected) = input.expected_version {
            if expected != ctx.leaf.node_version {
                return Err(DomainError::Conflict(format!(
                    "node {} version mismatch (expected v{expected}, current v{})",
                    ctx.leaf.node_id, ctx.leaf.node_version
                )));
            }
        }

        if !matches!(ctx.leaf.backend.as_str(), "lean" | "mock") {
            return Err(DomainError::BadRequest(format!(
                "external verifier only supports lean or mock backend tasks (found {})",
                ctx.leaf.backend
            )));
        }

        // Run full assembly validation (binder names, binder collision, import
        // allowlist, executor-safe fragments) for BOTH `lean` and `mock` tasks.
        let assembled = assemble_glue_obligation(
            &ctx,
            &input.children,
            &input.glue_proof,
            &input.glue_helpers,
            None,
        )?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();

        if ctx.leaf.backend == "mock" {
            return Ok(ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                task_id: ctx.leaf.task_id,
                target_version: ctx.leaf.node_version,
            });
        }

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "trusted external verifier is not configured for {}",
                input.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(format!(
                "configured trusted external verifier capability {trusted_cap:?} does not accept Lean L1 glue proofs"
            )));
        }

        let approval = input.operation == "approve_replan_proposal";
        let req_id = if approval {
            String::new()
        } else {
            random_replan_request_id()?
        };
        let verifier_req = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: req_id.clone(),
            project_id: contract_identifier("task", &ctx.leaf.task_id),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &ctx.leaf.node_id),
            work_version: u64::try_from(ctx.leaf.node_version.max(1)).unwrap_or(1),
            delivery_id: req_id,
            capability: trusted_cap.to_owned(),
            environment_id: trusted_env.to_owned(),
            content_sha256: assembled.content_sha256,
        };
        let mut lean_payload = VerifierLeanPayload {
            request: verifier_req,
            source: assembled.source,
            signatures: vec![assembled.signature],
            allowed_imports: assembled.allowed_imports,
            target_module: None,
            allow_sorry: false,
            submitter_member_id: None,
        };

        let status = if approval {
            let proposal_id = input
                .proposal_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| DomainError::Internal("missing approval proposal ID".into()))?;
            match tokio::time::timeout(
                APPROVAL_RPC_BUDGET,
                self.approval_status(proposal_id, &mut lean_payload),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => {
                    return Err(DomainError::ServiceUnavailable(format!(
                        "approval verification status unknown (request_id={}); retry the same proposal",
                        lean_payload.request.request_id
                    )));
                }
            }
        } else {
            self.inline_replan_status(&lean_payload, &input.operation, started)
                .await?
        };
        let verifier_req = lean_payload.request;
        match status {
            TrustedJobStatus::Completed {
                verified: true,
                trusted: true,
                ..
            } => Ok(ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                task_id: ctx.leaf.task_id,
                target_version: ctx.leaf.node_version,
            }),
            TrustedJobStatus::Completed {
                outcome,
                trusted,
                failure_class,
                verified: false,
                receipt_json,
            } => {
                let detail = receipt_json
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if outcome == "infra_fault" || !trusted {
                    let fc = failure_class.unwrap_or_else(|| "environment".into());
                    return Err(DomainError::ServiceUnavailable(format!(
                        "replan glue verification infrastructure failure ({fc}): {detail}"
                    )));
                }
                let errors = if detail.is_empty() {
                    json!(["glue verification failed"])
                } else {
                    json!([detail])
                };
                Ok(ReplanGlueVerifyOutcome::Rejected(json!({
                    "ok": false,
                    "verified": false,
                    "trusted": true,
                    "compiler_checked": true,
                    "operation": input.operation,
                    "node_id": ctx.leaf.node_id,
                    "execution_class": "PROOF_REJECTED",
                    "error_code": "COMPILE_ERROR",
                    "retryable": false,
                    "error": "glue verification failed",
                    "errors": errors,
                    "diagnostic": detail,
                    "verifiable_fact": "Lean rejected the replan glue proof",
                })))
            }
            TrustedJobStatus::Completed {
                verified: true,
                trusted: false,
                ..
            }
            | TrustedJobStatus::DraftCompleted { .. } => {
                Err(DomainError::ServiceUnavailable(format!(
                    "unexpected untrusted receipt for trusted replan glue check (request_id={})",
                    verifier_req.request_id
                )))
            }
            TrustedJobStatus::Exhausted => Err(DomainError::ServiceUnavailable(format!(
                "replan glue verification exhausted retries (request_id={})",
                verifier_req.request_id
            ))),
            TrustedJobStatus::Pending { .. } => Ok(ReplanGlueVerifyOutcome::Pending(json!({
                "ok": false,
                "verified": false,
                "pending": true,
                "retryable": true,
                "error_code": "REPLAN_VERIFICATION_PENDING",
                "error": "Replan verification pending. Retry approval of the same proposal.",
                "proposal_status": "PENDING",
                "proposal_id": input.proposal_id,
                "node_id": ctx.leaf.node_id,
                "target_version": ctx.leaf.node_version,
                "request_id": verifier_req.request_id,
                "retry_after_seconds": 3,
            }))),
        }
    }
}
