//! MCP verifier runtime entry points, proof reservation, and idempotent replay.

use super::*;
use crate::verifier::assembly::AssembledLeanLeaf;
use crate::verifier::client::{formal::PREFIX as FORMAL_PREFIX, is_confirmed_unsent};
use pm_domain::{LeafVerificationContext, MAX_PMEV_SIGNATURE_BYTES};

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

fn check_proof_lease(
    ctx: &LeafVerificationContext,
    input: &McpProofDispatchInput,
    checked_at: f64,
) -> Result<String, DomainError> {
    let agent_id = resolve_effective_lease_agent_id(ctx.claimed_by.as_deref(), input)
        .filter(|_| {
            ctx.status == "LEASED" && ctx.lease_expires_at.is_some_and(|exp| exp > checked_at)
        })
        .ok_or_else(|| {
            DomainError::Conflict(format!("stale or inactive lease for {}", input.operation))
        })?;
    if ctx
        .session_deadline_at
        .is_some_and(|deadline| deadline <= checked_at)
    {
        return Err(DomainError::Conflict(
            "lease session deadline has passed".into(),
        ));
    }
    if input
        .lease_epoch
        .is_some_and(|epoch| epoch != ctx.lease_epoch)
    {
        return Err(DomainError::Conflict(
            "lease_epoch does not match active node lease".into(),
        ));
    }
    Ok(agent_id)
}

fn explicit_pmev_key(input: &McpProofDispatchInput) -> Option<SubmissionReceiptKey> {
    if !input.explicit_submission
        || input.operation != "submit_proof"
        || input.verifier_channel != VerifierChannel::Pmev
        || input.modules.is_some()
    {
        return None;
    }
    Some(SubmissionReceiptKey {
        operation: input.operation.clone(),
        member_id: input.member_id.clone(),
        agent_id: input.agent_id.clone(),
        node_id: input.node_id.clone(),
        lease_epoch: input.lease_epoch?,
        submission_id: input.submission_id.clone()?,
    })
}

fn check_pmev_leaf_limits(
    assembled: &AssembledLeanLeaf,
    formal_limit: Option<usize>,
) -> Result<(), DomainError> {
    // Measure the final declaration, including any dependency binders.
    let signature_bytes = assembled.signature.len();
    let limit_bytes = formal_limit.unwrap_or(MAX_PMEV_SIGNATURE_BYTES);
    if signature_bytes > limit_bytes {
        let message = if formal_limit.is_some() {
            format!(
                "PMEV_SIGNATURE_TOO_LARGE: signature_bytes={signature_bytes}, \
                 limit_bytes={limit_bytes}"
            )
        } else {
            format!("PMEV signature is {signature_bytes} bytes (maximum {limit_bytes} bytes)")
        };
        return Err(DomainError::BadRequest(message));
    }
    // Assembly combines the node, task and dependency lists. Edge bounds
    // both the distinct set and each name, even for a formal submission.
    if assembled.allowed_imports.len() > 256 {
        return Err(DomainError::BadRequest(format!(
            "PMEV allowed_imports has {} modules (maximum 256)",
            assembled.allowed_imports.len()
        )));
    }
    if let Some(name) = assembled.allowed_imports.iter().find(|m| m.len() > 256) {
        return Err(DomainError::BadRequest(format!(
            "PMEV allowed_imports module is {} bytes (maximum 256 bytes)",
            name.len()
        )));
    }
    Ok(())
}

fn check_proof_replay(
    input: &McpProofDispatchInput,
    job: &ExternalVerificationJobRecord,
) -> Result<(), DomainError> {
    if !caller_can_read_job(input, job) {
        return Err(DomainError::Forbidden(
            "verification job belongs to another member or session".into(),
        ));
    }
    if job.request_digest != input.request_digest {
        return Err(DomainError::Conflict(
            "submission_id already used with different payload".into(),
        ));
    }
    Ok(())
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    // The caller must authorize before comparing a digest or polling the verifier.
    async fn find_explicit_proof(
        &self,
        input: &McpProofDispatchInput,
    ) -> Result<Option<ExternalVerificationJobRecord>, DomainError> {
        let (true, Some(epoch), Some(sub_id)) = (
            input.explicit_submission,
            input.lease_epoch,
            input.submission_id.as_deref(),
        ) else {
            return Ok(None);
        };
        self.repo
            .find_external_job_by_key(
                &input.operation,
                &input.member_id,
                &input.agent_id,
                &input.node_id,
                epoch,
                sub_id,
            )
            .await
            .map_err(DataError::into_domain)
    }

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
        if let Some(existing) = self.find_explicit_proof(&input).await? {
            check_proof_replay(&input, &existing)?;
            return self.replay_proof(existing, replay_time).await;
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
        let effective_agent_id = match check_proof_lease(&ctx, &input, replay_time()) {
            Ok(agent_id) => agent_id,
            Err(error) => {
                // A peer may have reserved the original key and changed the lease
                // after our first lookup. Only a frozen pilot can bypass this conflict.
                let Some(key) = explicit_pmev_key(&input) else {
                    return Err(error);
                };
                let Some(existing) = self
                    .repo
                    .find_external_job_before_rejection(&key)
                    .await
                    .map_err(DataError::into_domain)?
                    .filter(super::fault::is_formal_pilot)
                else {
                    return Err(error);
                };
                check_proof_replay(&input, &existing)?;
                return self.replay_proof(existing, replay_time).await;
            }
        };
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

        let job_id = random_job_id()?;
        let is_draft = input.operation == "verify_draft";
        let verifier_target = if is_draft {
            "draft".to_owned()
        } else {
            "trusted".to_owned()
        };

        enum OutboundDispatch {
            DefaultLean(VerifierLeanPayload),
            PmevLean(VerifierLeanPayload),
            PmevDag(VerifierDagPayload),
        }

        let (
            outbound,
            import_hint,
            effective_imports_set,
            stored_payload,
            verifier_channel_str,
            payload_zst,
            payload_meta,
            reserved_req_json,
        ) = if let Some(ref raw_modules) = input.modules {
            let packaged = package_pmev_dag_modules(
                &ctx,
                raw_modules,
                &input.proof_body,
                &input.helpers,
                input.imports.as_deref(),
            )?;
            let req = VerifierRequestEnvelope {
                schema_version: 1,
                request_id: format!("pmjob-{}", &job_id[3..]),
                project_id: contract_identifier("task", &ctx.task_id),
                bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
                manifest_version: "1".into(),
                work_id: contract_identifier("node", &ctx.node_id),
                work_version: u64::try_from(ctx.node_version.max(1)).unwrap_or(1),
                delivery_id: job_id.clone(),
                capability: PMEV_DAG_L2_CAPABILITY.to_owned(),
                environment_id: trusted_env.to_owned(),
                content_sha256: packaged.manifest_sha256.clone(),
            };
            let reserved_req_json = serde_json::to_string(&req)
                .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
            let dag_payload = VerifierDagPayload {
                request: req,
                manifest: packaged.manifest_json.clone(),
                sources: packaged.sources.clone(),
                submitter_member_id: Some(input.member_id.clone()),
            };
            check_pmev_dag_body_size(&dag_payload)?;

            let effective_vec: Vec<String> = packaged.effective_imports.iter().cloned().collect();
            let proof_sha = hex::encode(Sha256::digest(packaged.settled_proof_body.as_bytes()));
            let helpers_sha = hex::encode(Sha256::digest(packaged.settled_helpers.as_bytes()));

            let mut stored_payload: Value =
                serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
            if let Some(obj) = stored_payload.as_object_mut() {
                obj.remove("modules");
                obj.remove("proof_body");
                obj.remove("helpers");
                obj.insert("verifier_channel".into(), json!("pmev"));
                obj.insert("is_multifile".into(), json!(true));
                obj.insert("proof_body_in_zst".into(), json!(true));
                obj.insert("proof_body_sha256".into(), json!(proof_sha));
                obj.insert("helpers_sha256".into(), json!(helpers_sha));
                obj.insert("imports".into(), json!(effective_vec));
                obj.insert("manifest_sha256".into(), json!(packaged.manifest_sha256));
                obj.insert("root_module".into(), json!(packaged.root_module));
                obj.insert("user_root_module".into(), json!(packaged.user_root_module));
                obj.insert("modules_summary".into(), json!(packaged.modules_summary));
            }

            let zst_bytes = encode_pmev_zst(&PmevZstEnvelope::Dag {
                dag_payload: dag_payload.clone(),
                commit_proof_body: (!is_draft).then(|| packaged.settled_proof_body.clone()),
                commit_helpers: (!is_draft).then(|| packaged.settled_helpers.clone()),
            })?;
            let meta = json!({
                "is_multifile": true,
                "is_large_job": true,
                "module_count": packaged.user_module_count,
                "manifest_module_count": packaged.manifest_module_count,
                "raw_total_bytes": packaged.raw_total_bytes,
                "definitions_bytes": packaged.definitions_bytes,
                "assembled_bytes": packaged.assembled_bytes,
                "root_module": packaged.root_module,
                "user_root_module": packaged.user_root_module,
                "manifest_sha256": packaged.manifest_sha256,
                "split_hints": packaged.split_hints,
            });
            (
                OutboundDispatch::PmevDag(dag_payload),
                None,
                packaged.effective_imports,
                stored_payload,
                "pmev".to_owned(),
                Some(zst_bytes),
                Some(meta),
                reserved_req_json,
            )
        } else {
            let (assembled, hint) = assemble_with_hint(&ctx, &input, auto_narrow_init)?;
            let import_hint = hint.map(|h| json!(h));
            let effective_imports: Vec<String> =
                assembled.effective_imports.iter().cloned().collect();
            let mut stored_payload: Value =
                serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
            if let Some(obj) = stored_payload.as_object_mut() {
                obj.entry("imports")
                    .or_insert_with(|| json!(effective_imports));
                if let Some(hint) = &import_hint {
                    obj.insert("import_hint".into(), hint.clone());
                }
            }
            let mut req = VerifierRequestEnvelope {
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
                content_sha256: assembled.content_sha256.clone(),
            };
            let mut formal_limit = None;
            if input.operation == "submit_proof"
                && input.verifier_channel == VerifierChannel::Pmev
                && assembled.source.len() < 256 * 1024
            {
                if let Some(formal) = self.formal.as_ref().filter(|f| {
                    f.accepts(
                        &assembled.effective_imports,
                        input.authenticated_member.as_deref(),
                    )
                }) {
                    formal.mark(&mut req, &mut stored_payload, &input.member_id);
                    if req.request_id.starts_with(FORMAL_PREFIX) {
                        formal_limit = Some(formal.signature_max_bytes);
                    }
                }
            }
            let lean_payload = VerifierLeanPayload {
                request: req,
                source: assembled.source.clone(),
                signatures: vec![assembled.signature.clone()],
                allowed_imports: assembled.allowed_imports.clone(),
                target_module: None,
                allow_sorry: is_draft,
                submitter_member_id: Some(input.member_id.clone()),
            };
            if input.verifier_channel == VerifierChannel::Pmev {
                let preflight = check_pmev_leaf_limits(&assembled, formal_limit)
                    .and_then(|()| check_pmev_lean_body_size(&lean_payload));
                if let Err(error) = preflight {
                    // A peer with a higher limit may have reserved the final key
                    // (including an implicit retry) during assembly.
                    let key = SubmissionReceiptKey {
                        operation: input.operation.clone(),
                        member_id: input.member_id.clone(),
                        agent_id: effective_agent_id,
                        node_id: ctx.node_id.clone(),
                        lease_epoch: ctx.lease_epoch,
                        submission_id,
                    };
                    let Some(existing) = self
                        .repo
                        .find_external_job_before_rejection(&key)
                        .await
                        .map_err(DataError::into_domain)?
                    else {
                        return Err(error);
                    };
                    check_proof_replay(&input, &existing)?;
                    return self.replay_proof(existing, replay_time).await;
                }
            }
            let reserved_req_json = serde_json::to_string(&lean_payload.request)
                .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;

            match input.verifier_channel {
                VerifierChannel::Default => (
                    OutboundDispatch::DefaultLean(lean_payload),
                    import_hint,
                    assembled.effective_imports,
                    stored_payload,
                    "default".to_owned(),
                    None,
                    None,
                    reserved_req_json,
                ),
                VerifierChannel::Pmev => {
                    let is_large = assembled.source.len() > MAX_DEFAULT_SINGLE_FILE_BYTES;
                    let raw_bytes = input.proof_body.len().saturating_add(input.helpers.len());
                    if raw_bytes > INLINE_PROOF_JSON_THRESHOLD_BYTES {
                        if let Some(obj) = stored_payload.as_object_mut() {
                            obj.remove("proof_body");
                            obj.remove("helpers");
                            obj.insert("verifier_channel".into(), json!("pmev"));
                            obj.insert("proof_body_in_zst".into(), json!(true));
                            obj.insert(
                                "proof_body_sha256".into(),
                                json!(hex::encode(Sha256::digest(input.proof_body.as_bytes()))),
                            );
                            obj.insert(
                                "helpers_sha256".into(),
                                json!(hex::encode(Sha256::digest(input.helpers.as_bytes()))),
                            );
                        }
                    }
                    let zst_bytes = encode_pmev_zst(&PmevZstEnvelope::SingleFile {
                        lean_payload: lean_payload.clone(),
                        commit_proof_body: (!is_draft).then(|| input.proof_body.clone()),
                        commit_helpers: (!is_draft).then(|| input.helpers.clone()),
                    })?;
                    let meta = json!({
                        "is_multifile": false,
                        "is_large_job": is_large,
                        "module_count": 1,
                        "raw_total_bytes": raw_bytes,
                        "definitions_bytes": 0,
                        "assembled_bytes": assembled.source.len(),
                        "root_module": Value::Null,
                        "manifest_sha256": assembled.content_sha256,
                    });
                    (
                        OutboundDispatch::PmevLean(lean_payload),
                        import_hint,
                        assembled.effective_imports,
                        stored_payload,
                        "pmev".to_owned(),
                        Some(zst_bytes),
                        Some(meta),
                        reserved_req_json,
                    )
                }
            }
        };

        // Freeze follow-up policy at dispatch. A restart or feature toggle
        // must not silently change existing jobs or adopt a direct verifier.
        let mut payload_meta = payload_meta;
        let pilot = matches!(&outbound, OutboundDispatch::PmevLean(payload)
            if payload.request.request_id.starts_with(FORMAL_PREFIX));
        if self.api.router_notifications() || pilot {
            payload_meta.get_or_insert_with(|| json!({}))["router_notifications"] = json!(true);
        }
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
                verifier_channel: verifier_channel_str,
                payload_zst,
                payload_meta,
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
            check_proof_replay(&input, &reserved.record)?;
            return self.replay_proof(reserved.record, replay_time).await;
        }

        let path = if is_draft {
            ImportPath::Draft
        } else {
            ImportPath::SingleNode
        };
        self.import_metrics
            .record(path, ImportProfile::classify(&effective_imports_set));

        let routed = is_draft || !matches!(outbound, OutboundDispatch::DefaultLean(_));
        let (outbound_request, enqueue_res) = match &outbound {
            OutboundDispatch::DefaultLean(lp) => {
                (&lp.request, self.api.enqueue_trusted_lean(lp).await)
            }
            OutboundDispatch::PmevLean(lp) => (&lp.request, self.api.enqueue_pmev_lean(lp).await),
            OutboundDispatch::PmevDag(dp) => (&dp.request, self.api.enqueue_trusted_dag(dp).await),
        };
        if let Err(err) = enqueue_res {
            // A conflict may indicate an existing owner. Retain the reservation.
            if routed && matches!(err, DomainError::Conflict(_)) {
                tracing::warn!(job_id = %job_id, "verifier route conflict; retaining original reservation");
                return Err(err);
            }
            let rejection = if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                || is_confirmed_unsent(&err)
            {
                Some(err)
            } else {
                match self.api.probe_trusted_status(outbound_request).await {
                    Ok(_) => None,
                    Err(probe_err) if is_confirmed_unsent(&probe_err) => Some(probe_err),
                    Err(probe_err) => {
                        // The write may still be in progress even after a 404.
                        tracing::warn!(
                            job_id = %job_id,
                            enqueue_err = %err,
                            probe_err = %probe_err,
                            "enqueue failed with ambiguous status; retaining pending reservation for reconciliation"
                        );
                        if is_draft {
                            return Ok((reserved.record.to_public(), import_hint));
                        }
                        return Err(err);
                    }
                }
            };
            if let Some(err) = rejection {
                self.repo
                    .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                    .await
                    .map_err(DataError::into_domain)?;
                return Err(err);
            }
        }
        let updated = self
            .repo
            .attach_external_job_request(
                &job_id,
                &outbound_request.request_id,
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
