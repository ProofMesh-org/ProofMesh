use super::super::{
    caller_identity_can_read_job, contract_identifier, random_job_id, ImplicitSubmission,
};
use super::{validation::validate_new_submission, ExternalVerifierBridge, InlinePlan};
use crate::metrics::{ImportPath, ImportProfile};
use crate::verifier::{
    assembly::assemble_glue_obligation,
    client::{is_confirmed_unsent, VerifierLeanPayload, VerifierRequestEnvelope},
    is_lean_l1_capability, McpDecompositionDispatchInput, McpDecompositionOutcome,
};
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{CreateExternalVerificationJobRequest, DomainError, SubmissionReceiptKey};
use serde_json::json;
use std::time::Instant;

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(in crate::verifier::reconciler) async fn dispatch_mcp_decomposition_impl(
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
            let did_commit = !outcome.replayed;
            return Ok(McpDecompositionOutcome::Committed {
                outcome: Box::new(outcome),
                did_commit,
            });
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
        validate_new_submission(req, &ctx, now)?;
        // Replay must remain possible even if the policy has changed. New
        // splits fail before reserving verification capacity. Settlement
        // repeats the check under the task lock.
        let first_proof = self
            .repo
            .preflight_first_proof(req)
            .await
            .map_err(DataError::into_domain)?;
        self.repo
            .preflight_split(&ctx.leaf.task_id, req)
            .await
            .map_err(DataError::into_domain)?;

        // 5. Assemble standalone Lean 4 glue obligation & require trusted verifier.
        let assembled = assemble_glue_obligation(
            &ctx,
            &req.children,
            &req.glue_proof,
            &req.glue_helpers,
            input.submitted_imports.as_deref(),
        )?;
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
        self.api.preflight_lean_payload(&lean_payload)?;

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
                now: now + dispatch_started.elapsed().as_secs_f64(),
                ..Default::default()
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
        let mut profile = ImportProfile::classify(&assembled.effective_imports);
        // Semantic admission must see the original children. In particular
        // never let draft auto-close erase a trivial candidate before audit.
        let mut ids = if ctx.leaf.backend == "lean"
            && !input.commit_req.children.is_empty()
            && crate::verifier::assembly::semantic_probe_enabled(&assembled.effective_imports)
        {
            Vec::new()
        } else {
            self.auto_close_candidates(&ctx, &input.commit_req).await
        };
        let req = &input.commit_req;
        // A complete rewrite goes through trusted direct proof verification
        // and creates no children. A partial rewrite must never silently drop
        // the submitter's mandatory first lease, even after a draft hit.
        if first_proof && (!req.shared_child_ids.is_empty() || ids.len() < req.children.len()) {
            ids.retain(|id| req.keep_child_id.as_ref() != Some(id));
        }
        if !ids.is_empty() {
            let plan = InlinePlan {
                original: input.commit_req,
                auto_close: ids,
            };
            // Only replace the reserved original if the rewritten payload also fits.
            let inline = plan.assemble(&ctx).and_then(|(_, candidate)| {
                let mut request = lean_payload.request.clone();
                request.request_id = format!("pminline-{}", &job_id[3..]);
                request.content_sha256 = candidate.content_sha256;
                let payload = VerifierLeanPayload {
                    request,
                    source: candidate.source,
                    signatures: vec![candidate.signature],
                    allowed_imports: candidate.allowed_imports,
                    target_module: None,
                    allow_sorry: false,
                    submitter_member_id: lean_payload.submitter_member_id.clone(),
                };
                self.api.preflight_lean_payload(&payload)?;
                Ok((
                    payload,
                    ImportProfile::classify(&candidate.effective_imports),
                ))
            });
            if let Ok((payload, inline_profile)) = inline {
                lean_payload = payload;
                profile = inline_profile;
                req_json = json!(lean_payload.request).to_string();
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
        self.import_metrics.record(ImportPath::Decompose, profile);
        match self.api.enqueue_trusted_lean(&lean_payload).await {
            Ok(_) => {}
            Err(err)
                if lean_payload.request.request_id.starts_with("pminline-")
                    && (matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                        || is_confirmed_unsent(&err)) =>
            {
                let reconciled = self
                    .settle_inline_plan(
                        &reserved.record,
                        &lean_payload.request,
                        false,
                        None,
                        &pm_domain::VerificationMetrics::default(),
                        now + dispatch_started.elapsed().as_secs_f64(),
                        false,
                    )
                    .await?;
                if !reconciled.record.pending {
                    return Self::project_settled_decomposition(
                        reconciled.record,
                        false,
                        reconciled.did_commit,
                    );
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
                if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                    || is_confirmed_unsent(&err)
                {
                    self.repo
                        .abort_reserved_external_job(
                            &job_id,
                            &ctx.leaf.node_id,
                            ctx.leaf.lease_epoch,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Err(err);
                }
                match self.api.probe_trusted_status(&lean_payload.request).await {
                    Ok(_) => {}
                    Err(probe_err) if is_confirmed_unsent(&probe_err) => {
                        self.complete_permanent_mcp_fault(
                            reserved.record,
                            "decomposition request was not sent",
                            now + dispatch_started.elapsed().as_secs_f64(),
                        )
                        .await?;
                        return Err(probe_err);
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
