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
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

fn random_replan_request_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("pmreplan-{}", hex::encode(bytes)))
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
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

        let req_id = random_replan_request_id()?;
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
        let lean_payload = VerifierLeanPayload {
            request: verifier_req.clone(),
            source: assembled.source,
            signatures: vec![assembled.signature],
            allowed_imports: assembled.allowed_imports,
            target_module: None,
            allow_sorry: false,
            submitter_member_id: None,
        };

        self.api.enqueue_trusted_lean(&lean_payload).await?;

        let deadline = started + self.glue_inline_wait;
        let mut delay = Duration::from_millis(250);
        let mut first_attempt = true;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let status = if first_attempt && self.glue_inline_wait.is_zero() {
                self.api.poll_trusted_status(&verifier_req).await?
            } else if remaining.is_zero() {
                return Err(DomainError::ServiceUnavailable(format!(
                    "replan glue verification timed out for {} (request_id={}); retry shortly",
                    input.operation, verifier_req.request_id
                )));
            } else {
                match tokio::time::timeout(remaining, self.api.poll_trusted_status(&verifier_req))
                    .await
                {
                    Ok(res) => res?,
                    Err(_) => {
                        return Err(DomainError::ServiceUnavailable(format!(
                            "replan glue verification timed out for {} (request_id={}); retry shortly",
                            input.operation, verifier_req.request_id
                        )));
                    }
                }
            };
            first_attempt = false;

            match status {
                TrustedJobStatus::Completed { verified: true, .. } => {
                    return Ok(ReplanGlueVerifyOutcome::Passed {
                        effective_imports,
                        task_id: ctx.leaf.task_id,
                        target_version: ctx.leaf.node_version,
                    });
                }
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
                    return Ok(ReplanGlueVerifyOutcome::Rejected(json!({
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
                    })));
                }
                TrustedJobStatus::DraftCompleted { .. } => {
                    return Err(DomainError::ServiceUnavailable(format!(
                        "unexpected untrusted draft receipt for trusted replan glue check (request_id={})",
                        verifier_req.request_id
                    )));
                }
                TrustedJobStatus::Exhausted => {
                    return Err(DomainError::ServiceUnavailable(format!(
                        "replan glue verification exhausted retries (request_id={})",
                        verifier_req.request_id
                    )));
                }
                TrustedJobStatus::Pending { .. } => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(DomainError::ServiceUnavailable(format!(
                            "replan glue verification timed out for {} (request_id={}); retry shortly",
                            input.operation, verifier_req.request_id
                        )));
                    }
                    tokio::time::sleep(delay.min(remaining)).await;
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
            }
        }
    }
}
