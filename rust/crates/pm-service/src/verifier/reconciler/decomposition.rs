use super::{
    auto_close::inline_candidates, caller_identity_can_read_job, contract_identifier,
    random_job_id, ExternalVerifierBridge, ImplicitSubmission,
};
use crate::verifier::{
    assembly::{
        assemble_glue_obligation, assemble_leaf_obligation, check_projected_task_bytes,
        specialize_glue, AssembledLeanLeaf,
    },
    client::{VerifierLeanPayload, VerifierRequestEnvelope},
    is_lean_l1_capability, McpDecompositionDispatchInput, McpDecompositionOutcome,
};
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CreateExternalVerificationJobRequest,
    DecompositionVerificationContext, DomainError, ExternalVerificationJobRecord,
    PublicVerificationJobRecord, SubmissionReceiptKey,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

// A pending job stores the original submission and a selection, never an
// unverified replacement proof. Old jobs still contain a bare commit request.
#[derive(serde::Serialize, serde::Deserialize)]
struct InlinePlan {
    original: CommitDecompositionRequest,
    #[serde(default)]
    auto_close: Vec<String>,
}

fn check_decomposition_size(
    ctx: &DecompositionVerificationContext,
    req: &CommitDecompositionRequest,
    other_bytes: usize,
) -> Result<(), DomainError> {
    let statements = req
        .children
        .iter()
        .fold(ctx.leaf.statement.len(), |n, child| {
            n.saturating_add(child.statement.len())
        });
    check_projected_task_bytes(
        &ctx.leaf.task_id,
        other_bytes,
        statements,
        req.glue_proof.len(),
        req.glue_helpers.len(),
    )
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
        match self.api.enqueue_trusted_lean(&payload).await {
            Ok(_) => {}
            Err(DomainError::BadRequest(_) | DomainError::Conflict(_)) => {
                return self
                    .complete_permanent_mcp_fault(
                        job.clone(),
                        "verifier rejected original decomposition request",
                        now,
                    )
                    .await;
            }
            Err(err) => return Err(err),
        }
        let record = self
            .repo
            .replace_decomposition_plan(
                job,
                &payload.request.request_id,
                &json!(payload.request).to_string(),
                &json!(req).to_string(),
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        tracing::info!(job_id = %job.job_id, extra_formal_checks = 1, "verifying original decomposition after auto-close");
        Ok(record.as_ref().unwrap_or(job).to_public())
    }

    pub(super) fn project_settled_decomposition(
        public: PublicVerificationJobRecord,
        replayed: bool,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let val: Value = public
            .result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null);
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            let mut outcome: CommitDecompositionOutcome =
                serde_json::from_value(val["decomposition"].clone()).map_err(|_| {
                    DomainError::Internal("corrupt stored decomposition outcome".into())
                })?;
            if replayed {
                outcome.replayed = true;
            }
            return Ok(McpDecompositionOutcome::Committed(Box::new(outcome)));
        }

        let exec_class = val
            .get("execution_class")
            .and_then(Value::as_str)
            .unwrap_or("PROOF_REJECTED");
        let retryable = val
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error_msg = val
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("glue verification failed");
        if exec_class == "LEASE_CONFLICT" {
            return Err(DomainError::Conflict(error_msg.to_string()));
        }
        if retryable {
            return Err(DomainError::ServiceUnavailable(format!(
                "glue verification infrastructure error (job_id={}): {error_msg}",
                public.job_id
            )));
        }

        let diagnostic = val
            .get("diagnostic")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let lean_error_digest = val
            .get("lean_error_digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let errors = val
            .get("errors")
            .cloned()
            .filter(Value::is_array)
            .unwrap_or_else(|| {
                if diagnostic.is_empty() {
                    json!([error_msg])
                } else {
                    json!([diagnostic])
                }
            });
        let verifiable_fact = val
            .get("verifiable_fact")
            .and_then(Value::as_str)
            .unwrap_or("Lean rejected the decomposition glue");
        Ok(McpDecompositionOutcome::Rejected(json!({
            "ok": false,
            "verified": false,
            "trusted": val.get("trusted").and_then(Value::as_bool).unwrap_or(true),
            "compiler_checked": val.get("compiler_checked").and_then(Value::as_bool).unwrap_or(true),
            "job_id": public.job_id,
            "operation": public.operation,
            "node_id": public.node_id,
            "lease_epoch": public.lease_epoch,
            "execution_class": exec_class,
            "error_code": val
                .get("error_code")
                .and_then(Value::as_str)
                .unwrap_or("COMPILE_ERROR"),
            "retryable": false,
            "error": "glue verification failed",
            "errors": errors,
            "diagnostic": diagnostic,
            "lean_error_digest": lean_error_digest,
            "verifiable_fact": verifiable_fact,
        })))
    }

    fn pending_decomposition_error(job_id: &str, lease_epoch: i32) -> DomainError {
        DomainError::ServiceUnavailable(format!(
            "glue verification pending (job_id={job_id}, lease_epoch={lease_epoch}). Retry with the original parameters and submission_id, or poll get_verification_job"
        ))
    }

    pub(super) async fn wait_and_settle_decomposition(
        &self,
        job: ExternalVerificationJobRecord,
        base_now: f64,
        already_settled_before_call: bool,
        dispatch_started: Instant,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let job_id = job.job_id.clone();
        let lease_epoch = job.lease_epoch;
        let public = self
            .wait_for_glue_job(job, base_now, dispatch_started)
            .await?
            .ok_or_else(|| Self::pending_decomposition_error(&job_id, lease_epoch))?;
        Self::project_settled_decomposition(public, already_settled_before_call)
    }

    /// Both decomposition and lease-free replan calls can resume a Host job.
    /// The caller projects a deadline into its own pending response.
    pub(super) async fn wait_for_glue_job(
        &self,
        mut job: ExternalVerificationJobRecord,
        base_now: f64,
        dispatch_started: Instant,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let mut delay = Duration::from_millis(250);
        let job_id = job.job_id.clone();
        let deadline = dispatch_started + self.glue_inline_wait;
        let mut first_attempt = true;
        loop {
            let now = base_now + dispatch_started.elapsed().as_secs_f64();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let public = if first_attempt && self.glue_inline_wait.is_zero() {
                self.reconcile_mcp_record(job, now).await?
            } else if remaining.is_zero() {
                return Ok(None);
            } else {
                match tokio::time::timeout(remaining, self.reconcile_mcp_record(job, now)).await {
                    Ok(result) => result?,
                    Err(_) => return Ok(None),
                }
            };
            first_attempt = false;
            if !public.pending {
                return Ok(Some(public));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(Duration::from_secs(2));
            job = self
                .repo
                .get_external_job(&job_id)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| DomainError::NotFound(format!("verification job {job_id}")))?;
        }
    }

    pub(super) async fn dispatch_mcp_decomposition_impl(
        &self,
        mut input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let dispatch_started = Instant::now();
        let req = &input.commit_req;
        let now = req.now;

        // 1. Explicit `(lease_epoch, submission_id)` replay runs BEFORE active-lease
        //    validation so post-commit disconnect retries return the committed
        //    outcome cleanly even after parent transitions to DECOMPOSED.
        if input.explicit_submission {
            if let (Some(epoch), Some(sub_id)) = (req.lease_epoch, req.submission_id.as_deref()) {
                if let Some(existing) = self
                    .repo
                    .find_external_job_by_key(
                        &req.operation,
                        &req.member_key,
                        &req.agent_id,
                        &req.parent_node_id,
                        epoch,
                        sub_id,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                {
                    if !caller_identity_can_read_job(
                        input.authenticated_member.as_deref(),
                        input.instance_session.as_deref(),
                        input.primary_role.as_deref(),
                        &existing,
                    ) {
                        return Err(DomainError::Forbidden(
                            "verification job belongs to another member or session".into(),
                        ));
                    }
                    if existing.request_digest != input.request_digest {
                        return Err(DomainError::Conflict(
                            "submission_id already used with different payload".into(),
                        ));
                    }
                    let already_done = !existing.pending;
                    return self
                        .wait_and_settle_decomposition(
                            existing,
                            now,
                            already_done,
                            dispatch_started,
                        )
                        .await;
                }
            }
        }

        // 2. Load parent node, task, parent `depends_on`, and `shared_child_ids`.
        let ctx = self
            .repo
            .load_decomposition_verification_context(&req.parent_node_id, &req.shared_child_ids)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", req.parent_node_id)))?;

        // Populate `allowed_tiers` from the parent lease's model so a retained
        // child (`keep_hole` for skeletons or `keep_child_id` for refinements)
        // enforces `KEEP_TIER_CHANGED` against its inherited `min_tier`.
        if input.commit_req.keep_child_id.is_some() && input.commit_req.allowed_tiers.is_empty() {
            let model_id = if ctx.leaf.model_id.trim().is_empty() {
                "unknown"
            } else {
                ctx.leaf.model_id.as_str()
            };
            input.commit_req.allowed_tiers =
                input.model_tiers.eligible_minima(&input.auth, model_id)?;
        }
        let req = &input.commit_req;

        if ctx.leaf.backend == "mock" {
            let outcome = self
                .repo
                .commit_mock_decomposition(&input.commit_req)
                .await
                .map_err(DataError::into_domain)?;
            return Ok(McpDecompositionOutcome::Committed(Box::new(outcome)));
        }
        if ctx.leaf.backend != "lean" {
            return Err(DomainError::BadRequest(format!(
                "external verifier only supports lean backend tasks (found {})",
                ctx.leaf.backend
            )));
        }

        // 3. Dedupe implicit retries (`submit_refinement` without `submission_id`)
        //    BEFORE the active-lease check so a retry after background settlement
        //    at the same `lease_epoch` replays the committed outcome cleanly.
        let submission_id = if let Some(explicit) = req.submission_id.clone() {
            explicit
        } else {
            match self
                .implicit_submission(
                    SubmissionReceiptKey {
                        operation: req.operation.clone(),
                        member_id: req.member_key.clone(),
                        agent_id: req.agent_id.clone(),
                        node_id: req.parent_node_id.clone(),
                        lease_epoch: ctx.leaf.lease_epoch,
                        submission_id: format!("auto_{}", &input.request_digest[..24]),
                    },
                    &input.request_digest,
                    |job| {
                        caller_identity_can_read_job(
                            input.authenticated_member.as_deref(),
                            input.instance_session.as_deref(),
                            input.primary_role.as_deref(),
                            job,
                        )
                    },
                )
                .await?
            {
                ImplicitSubmission::Reserve(key) => key,
                ImplicitSubmission::Replay(existing) => {
                    let already_done = !existing.pending;
                    return self
                        .wait_and_settle_decomposition(
                            *existing,
                            now,
                            already_done,
                            dispatch_started,
                        )
                        .await;
                }
            }
        };

        // 4. Enforce active lease, epoch/version match, attempt budget, and
        //    `hole_dependencies` subset check before burning Lean compile time.
        if ctx.leaf.status != "LEASED"
            || ctx.leaf.claimed_by.as_deref() != Some(req.agent_id.as_str())
            || !ctx.leaf.lease_expires_at.is_some_and(|exp| exp > now)
        {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                req.operation
            )));
        }
        if let Some(expected_epoch) = req.lease_epoch {
            if expected_epoch != ctx.leaf.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }
        if let Some(expected_version) = req.expected_version {
            if expected_version != ctx.leaf.node_version {
                return Err(DomainError::Conflict(
                    "version does not match active node version".into(),
                ));
            }
        }
        if req.operation == "submit_skeleton" {
            let allowed_deps: BTreeSet<&str> =
                ctx.leaf.deps.iter().map(|d| d.node_id.as_str()).collect();
            for child in &req.children {
                for dep in &child.depends_on {
                    if !allowed_deps.contains(dep.as_str()) {
                        return Err(DomainError::Conflict(
                            "hole_dependencies may only select the parent's declared depends_on IDs"
                                .into(),
                        ));
                    }
                }
            }
        }

        // Only new submissions reach this point. Reject no-progress jobs before
        // assembling glue or reserving verifier capacity. Recheck on commit.
        for statement in req
            .children
            .iter()
            .map(|n| &n.statement)
            .chain(ctx.shared_children.iter().map(|n| &n.statement))
        {
            pm_domain::reflector::check_child(&ctx.leaf.statement, statement)
                .map_err(DomainError::BadRequest)?;
        }

        // 5. Assemble standalone Lean 4 glue obligation & require trusted verifier.
        let assembled = assemble_glue_obligation(
            &ctx,
            &req.children,
            &req.glue_proof,
            &req.glue_helpers,
            input.submitted_imports.as_deref(),
        )?;
        let other_bytes = self
            .repo
            .task_other_fragment_bytes(&ctx.leaf.task_id, std::slice::from_ref(&ctx.leaf.node_id))
            .await
            .map_err(DataError::into_domain)?;
        check_decomposition_size(&ctx, req, other_bytes)?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "trusted external verifier is not configured for {}",
                req.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(format!(
                "configured trusted external verifier capability {trusted_cap:?} does not accept Lean L1 glue proofs"
            )));
        }

        // Normalize stored commit request with resolved epoch, version, and
        // authoritative effective imports before persisting into `payload_json`.
        input.commit_req.lease_epoch = Some(ctx.leaf.lease_epoch);
        input.commit_req.expected_version = Some(ctx.leaf.node_version);
        input.commit_req.parent_imports = effective_imports.clone();
        if input.commit_req.operation == "submit_skeleton" && input.submitted_imports.is_none() {
            for child in &mut input.commit_req.children {
                if child.imports.is_empty() {
                    child.imports = effective_imports.clone();
                }
            }
        }
        let payload_json = serde_json::to_string(&input.commit_req).map_err(|err| {
            DomainError::Internal(format!("serialize decomposition payload: {err}"))
        })?;

        let job_id = random_job_id()?;
        let verifier_req = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: format!("pmjob-{}", &job_id[3..]),
            project_id: contract_identifier("task", &ctx.leaf.task_id),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &ctx.leaf.node_id),
            work_version: u64::try_from(ctx.leaf.node_version.max(1)).unwrap_or(1),
            delivery_id: job_id.clone(),
            capability: trusted_cap.to_owned(),
            environment_id: trusted_env.to_owned(),
            content_sha256: assembled.content_sha256,
        };
        let mut req_json = serde_json::to_string(&verifier_req)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        let mut lean_payload = VerifierLeanPayload {
            request: verifier_req,
            source: assembled.source,
            signatures: vec![assembled.signature],
            allowed_imports: assembled.allowed_imports,
            target_module: None,
            allow_sorry: false,
            submitter_member_id: Some(input.commit_req.member_key.clone()),
        };

        // 6. Reserve DB row before sending outbound request to trusted verifier.
        let mut reserved = self
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: job_id.clone(),
                operation: input.commit_req.operation.clone(),
                node_id: ctx.leaf.node_id.clone(),
                task_id: ctx.leaf.task_id.clone(),
                node_version: ctx.leaf.node_version,
                lease_epoch: ctx.leaf.lease_epoch,
                agent_id: input.commit_req.agent_id.clone(),
                member_id: input.commit_req.member_key.clone(),
                authenticated_member: input.authenticated_member.clone(),
                instance_session: input.instance_session.clone(),
                submission_id,
                explicit_submission: input.explicit_submission,
                request_digest: input.request_digest.clone(),
                payload_json,
                verifier_target: "trusted".into(),
                verifier_request_id: format!("pending-{}", &job_id[3..]),
                verifier_request_json: req_json.clone(),
                lease_ttl_seconds: input.commit_req.lease_ttl_seconds,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;

        if !reserved.inserted {
            if !caller_identity_can_read_job(
                input.authenticated_member.as_deref(),
                input.instance_session.as_deref(),
                input.primary_role.as_deref(),
                &reserved.record,
            ) {
                return Err(DomainError::Forbidden(
                    "verification job belongs to another member or session".into(),
                ));
            }
            if reserved.record.request_digest != input.request_digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            let already_done = !reserved.record.pending;
            return self
                .wait_and_settle_decomposition(reserved.record, now, already_done, dispatch_started)
                .await;
        }

        // Only the reservation winner spends draft capacity. Freeze the chosen
        // IDs and formal hash together before any formal request can escape.
        let ids = self.auto_close_candidates(&ctx, &input.commit_req).await;
        if !ids.is_empty() {
            let plan = InlinePlan {
                original: input.commit_req,
                auto_close: ids,
            };
            // Inlining adds helpers and bindings. Keep the already reserved
            // original plan if the optional rewrite exceeds the task budget.
            let candidate = plan.assemble(&ctx).and_then(|(rewritten, candidate)| {
                check_decomposition_size(&ctx, &rewritten, other_bytes)?;
                Ok((rewritten, candidate))
            });
            if let Ok((rewritten, candidate)) = candidate {
                let request = &mut lean_payload.request;
                request.request_id = format!("pminline-{}", &job_id[3..]);
                if rewritten.children.is_empty() && rewritten.shared_child_ids.is_empty() {
                    request.bench_id = crate::verifier::LEAN4_BENCH_ID.into();
                }
                request.content_sha256 = candidate.content_sha256;
                lean_payload.source = candidate.source;
                lean_payload.signatures = vec![candidate.signature];
                lean_payload.allowed_imports = candidate.allowed_imports;
                req_json = json!(request).to_string();
                reserved.record = self
                    .repo
                    .replace_decomposition_plan(
                        &reserved.record,
                        &reserved.record.verifier_request_id,
                        &req_json,
                        &json!(plan).to_string(),
                        now + dispatch_started.elapsed().as_secs_f64(),
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| {
                        DomainError::Conflict("decomposition reservation changed".into())
                    })?;
            }
        }

        // 7. Enqueue on trusted verifier, attach request ID, and inline-poll.
        match self.api.enqueue_trusted_lean(&lean_payload).await {
            Ok(_) => {}
            Err(_) if lean_payload.request.request_id.starts_with("pminline-") => {
                let public = self
                    .settle_inline_plan(
                        &reserved.record,
                        &lean_payload.request,
                        false,
                        None,
                        now + dispatch_started.elapsed().as_secs_f64(),
                    )
                    .await?;
                if !public.pending {
                    return Self::project_settled_decomposition(public, false);
                }
                let current = self
                    .repo
                    .get_external_job(&job_id)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("verification job {job_id}")))?;
                return self
                    .wait_and_settle_decomposition(current, now, false, dispatch_started)
                    .await;
            }
            Err(err) => {
                if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_)) {
                    let _ = self
                        .repo
                        .abort_reserved_external_job(
                            &job_id,
                            &ctx.leaf.node_id,
                            ctx.leaf.lease_epoch,
                        )
                        .await;
                    return Err(err);
                }
                match self.api.poll_trusted_status(&lean_payload.request).await {
                    Ok(_) => {}
                    Err(DomainError::NotFound(_)) => {
                        let _ = self
                            .repo
                            .abort_reserved_external_job(
                                &job_id,
                                &ctx.leaf.node_id,
                                ctx.leaf.lease_epoch,
                            )
                            .await;
                        return Err(err);
                    }
                    Err(probe_err) => {
                        tracing::warn!(
                            job_id = %job_id,
                            enqueue_err = %err,
                            probe_err = %probe_err,
                            "decomposition enqueue failed with ambiguous status; retaining pending reservation for reconciliation"
                        );
                        return Err(err);
                    }
                }
            }
        }
        let updated = self
            .repo
            .attach_external_job_request(
                &job_id,
                &lean_payload.request.request_id,
                &req_json,
                now + dispatch_started.elapsed().as_secs_f64(),
            )
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(reserved.record);
        self.wait_and_settle_decomposition(updated, now, false, dispatch_started)
            .await
    }
}
