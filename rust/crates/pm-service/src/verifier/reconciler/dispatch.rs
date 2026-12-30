//! MCP verifier runtime entry points, proof reservation, and idempotent replay.

use super::*;

/// Resolve the effective lease holder for `dispatch_mcp_proof` (`BLIND-J1A-02` / `DEC-17`).
///
/// Final `submit_proof` commits and scoped Prover instance credentials strictly require
/// exact `claimed_by == input.agent_id`. Non-instance human `verify_draft` sessions that
/// omit `agent_id` (so `input.agent_id == input.member_id`) may also compile drafts
/// against their own `<member>:<suffix>` CLI/Prover lease, passing the exact holder into
/// `reserve_external_job` so DB-level `FOR UPDATE` fencing stays unchanged.
fn resolve_effective_lease_agent_id(
    claimed_by: Option<&str>,
    input: &McpProofDispatchInput,
) -> Option<String> {
    let holder = claimed_by?;
    if holder == input.agent_id {
        return Some(input.agent_id.clone());
    }
    let allow_member_prefix = input.operation == "verify_draft"
        && input.instance_session.is_none()
        && !input.explicit_submission
        && input.authenticated_member.as_deref() == Some(input.member_id.as_str())
        && input.agent_id == input.member_id;
    if allow_member_prefix
        && holder
            .strip_prefix(input.member_id.as_str())
            .is_some_and(|rest| rest.starts_with(':'))
    {
        return Some(holder.to_owned());
    }
    None
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    // Return the original advice on an idempotent retry even if the node has
    // since changed. Never re-analyze the current lease for a replay.
    async fn replay_proof(
        &self,
        job: ExternalVerificationJobRecord,
        replay_time: impl FnOnce() -> f64,
    ) -> Result<(PublicVerificationJobRecord, Option<Value>), DomainError> {
        #[derive(serde::Deserialize)]
        struct Advice {
            import_hint: Option<Value>,
        }
        let hint = serde_json::from_str::<Advice>(&job.payload_json)
            .ok()
            .and_then(|a| a.import_hint);
        Ok((self.reconcile_mcp_record(job, replay_time()).await?, hint))
    }
}

#[async_trait]
impl<R: ExternalVerifierRepository> ExternalVerifierRuntime for ExternalVerifierBridge<R> {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        Ok(self.dispatch_mcp_proof_with_hints(input, false).await?.0)
    }

    async fn dispatch_mcp_proof_with_hints(
        &self,
        input: McpProofDispatchInput,
        auto_narrow_init: bool,
    ) -> Result<(PublicVerificationJobRecord, Option<Value>), DomainError> {
        let started = std::time::Instant::now();
        let replay_time = || input.now + started.elapsed().as_secs_f64();
        // Explicit `(lease_epoch, submission_id)` replay runs BEFORE active-lease
        // validation so post-commit disconnect retries return the settled job,
        // and enforces caller authorization BEFORE digest comparison or polling.
        if input.explicit_submission {
            if let (Some(epoch), Some(sub_id)) = (input.lease_epoch, input.submission_id.as_deref())
            {
                if let Some(existing) = self
                    .repo
                    .find_external_job_by_key(
                        &input.operation,
                        &input.member_id,
                        &input.agent_id,
                        &input.node_id,
                        epoch,
                        sub_id,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                {
                    if !caller_can_read_job(&input, &existing) {
                        return Err(DomainError::Forbidden(
                            "verification job belongs to another member or session".into(),
                        ));
                    }
                    if existing.request_digest != input.request_digest {
                        return Err(DomainError::Conflict(
                            "submission_id already used with different payload".into(),
                        ));
                    }
                    return self.replay_proof(existing, replay_time).await;
                }
            }
        }

        let ctx = self
            .repo
            .load_leaf_verification_context(&input.node_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", input.node_id)))?;

        if ctx.backend != "lean" {
            return Err(DomainError::BadRequest(format!(
                "external verifier only supports lean backend tasks (found {})",
                ctx.backend
            )));
        }
        if !input.explicit_submission
            && input.operation == "submit_proof"
            && matches!(ctx.status.as_str(), "OPEN" | "VERIFIED" | "VERIFYING")
        {
            let job = self.frozen_implicit_proof(&input, ctx.lease_epoch).await?;
            return self.replay_proof(job, replay_time).await;
        }
        let Some(effective_agent_id) =
            resolve_effective_lease_agent_id(ctx.claimed_by.as_deref(), &input)
        else {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        };
        let checked_at = replay_time();
        if ctx.status != "LEASED" || !ctx.lease_expires_at.is_some_and(|exp| exp > checked_at) {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        }
        if ctx
            .session_deadline_at
            .is_some_and(|deadline| deadline <= checked_at)
        {
            return Err(DomainError::Conflict(
                "lease session deadline has passed".into(),
            ));
        }
        if let Some(expected_epoch) = input.lease_epoch {
            if expected_epoch != ctx.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }
        let submission_id = if let Some(explicit) = input.submission_id.clone() {
            explicit
        } else {
            match self
                .implicit_submission(
                    SubmissionReceiptKey {
                        operation: input.operation.clone(),
                        member_id: input.member_id.clone(),
                        agent_id: effective_agent_id.clone(),
                        node_id: input.node_id.clone(),
                        lease_epoch: ctx.lease_epoch,
                        submission_id: format!("auto_{}", &input.request_digest[..24]),
                    },
                    &input.request_digest,
                    |job| caller_can_read_job(&input, job),
                )
                .await?
            {
                ImplicitSubmission::Reserve(key) => key,
                ImplicitSubmission::Replay(existing) => {
                    return self.replay_proof(*existing, replay_time).await;
                }
            }
        };

        let (assembled, hint) = assemble_with_hint(&ctx, &input, auto_narrow_init)?;
        let import_hint = hint.map(|h| json!(h));
        let job_id = random_job_id()?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();
        let mut stored_payload: Value =
            serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = stored_payload.as_object_mut() {
            obj.entry("imports")
                .or_insert_with(|| json!(effective_imports));
            if let Some(hint) = &import_hint {
                obj.insert("import_hint".into(), hint.clone());
            }
        }

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "external verifier is not configured for {}",
                input.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(format!(
                "configured external verifier capability {trusted_cap:?} does not accept Lean L1 proofs"
            )));
        }
        let is_draft = input.operation == "verify_draft";
        let req = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: format!("pmjob-{}", &job_id[3..]),
            project_id: contract_identifier("task", &ctx.task_id),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &ctx.node_id),
            work_version: u64::try_from(ctx.node_version.max(1)).unwrap_or(1),
            delivery_id: job_id.clone(),
            capability: if is_draft {
                "lean4:l1-draft".to_owned()
            } else {
                trusted_cap.to_owned()
            },
            environment_id: trusted_env.to_owned(),
            content_sha256: assembled.content_sha256,
        };
        let reserved_req_json = serde_json::to_string(&req)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        let verifier_target = if is_draft {
            "draft".to_owned()
        } else {
            "trusted".to_owned()
        };
        let lean_payload = VerifierLeanPayload {
            request: req,
            source: assembled.source.clone(),
            signatures: vec![assembled.signature.clone()],
            allowed_imports: assembled.allowed_imports.clone(),
            target_module: None,
            allow_sorry: is_draft,
            submitter_member_id: Some(input.member_id.clone()),
        };

        // Reserve the job and draft budget, without renewing the lease, before
        // sending any request to external verifier services.
        let reserved = self
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: job_id.clone(),
                operation: input.operation.clone(),
                node_id: ctx.node_id.clone(),
                task_id: ctx.task_id.clone(),
                node_version: ctx.node_version,
                lease_epoch: ctx.lease_epoch,
                agent_id: effective_agent_id,
                member_id: input.member_id.clone(),
                authenticated_member: input.authenticated_member.clone(),
                instance_session: input.instance_session.clone(),
                submission_id,
                explicit_submission: input.explicit_submission,
                request_digest: input.request_digest.clone(),
                payload_json: stored_payload.to_string(),
                verifier_target,
                verifier_request_id: format!("pending-{}", &job_id[3..]),
                verifier_request_json: reserved_req_json,
                lease_ttl_seconds: input.lease_ttl_seconds,
                // Include lookup, context and assembly once. The repository
                // advances from here through its own transaction and lock waits.
                now: replay_time(),
            })
            .await
            .map_err(DataError::into_domain)?;

        if !reserved.inserted {
            if !caller_can_read_job(&input, &reserved.record) {
                return Err(DomainError::Forbidden(
                    "verification job belongs to another member or session".into(),
                ));
            }
            if reserved.record.request_digest != input.request_digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            return self.replay_proof(reserved.record, replay_time).await;
        }

        let path = if is_draft {
            ImportPath::Draft
        } else {
            ImportPath::SingleNode
        };
        self.import_metrics
            .record(path, ImportProfile::classify(&assembled.effective_imports));
        if let Err(err) = self.api.enqueue_trusted_lean(&lean_payload).await {
            let rejected = matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                || match self.api.probe_trusted_status(&lean_payload.request).await {
                    Ok(_) => false,
                    Err(DomainError::NotFound(_)) if is_draft => true,
                    Err(probe_err) => {
                        tracing::warn!(
                            job_id = %job_id,
                            enqueue_err = %err,
                            probe_err = %probe_err,
                            "enqueue failed with ambiguous status; retaining pending reservation for reconciliation"
                        );
                        return Err(err);
                    }
                };
            if rejected {
                let _ = self
                    .repo
                    .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                    .await;
                return Err(err);
            }
        }
        let updated = self
            .repo
            .attach_external_job_request(
                &job_id,
                &lean_payload.request.request_id,
                &reserved.record.verifier_request_json,
                replay_time(),
            )
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(reserved.record);
        Ok((updated.to_public(), import_hint))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        self.dispatch_mcp_decomposition_impl(input).await
    }

    async fn verify_replan_glue(
        &self,
        input: ReplanGlueVerifyInput,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        self.verify_replan_glue_impl(input).await
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let started = std::time::Instant::now();
        let Some(job) = self
            .repo
            .get_external_job(job_id)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        let now = now + started.elapsed().as_secs_f64();
        Ok(Some(self.reconcile_mcp_record(job, now).await?))
    }
}
