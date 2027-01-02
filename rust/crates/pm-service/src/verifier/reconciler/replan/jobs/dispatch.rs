use super::*;
use crate::verifier::client::{known_rejection, lean_rejection_code};
use crate::verifier::reconciler::{
    caller_identity_can_read_job, job_is_retryable_failure, random_job_id,
};
use pm_domain::{
    CreateExternalVerificationJobRequest, DecompositionVerificationContext,
    PublicVerificationJobRecord, ReserveExternalJobOutcome,
};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(in crate::verifier::reconciler::replan) async fn verify_replan_job(
        &self,
        input: ReplanGlueVerifyInput,
        ctx: &DecompositionVerificationContext,
        affected: Option<String>,
        effective_imports: BTreeSet<String>,
        mut payload: VerifierLeanPayload,
        started: Instant,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        let leaf = &ctx.leaf;
        let context_digest = ctx.replan_context_digest()?;
        // IDs are empty here. The scope includes same-host plan settings and
        // worker identity. The caller and clock are excluded from payload_json.
        let mut intent = json!({
            "input": input,
            "context_digest": context_digest,
            "scope_digest": self.replan_scope_digest(),
        });
        if let Some(id) = &input.operation_id {
            intent["operation_id"] = json!(id);
        }
        // Preserve the v4.6.1 job key and its derived proposal ID. The actor
        // already binds the member. Only the Verifier needs the scheduling hint.
        let submitter = payload.submitter_member_id.take();
        let key = serde_json::to_vec(&(
            "pm-replan-job-v1",
            &input.actor,
            &input.agent_id,
            &input.instance_session,
            &intent,
            &payload,
        ))
        .map_err(|e| DomainError::Internal(format!("encode replan key: {e}")))?;
        payload.submitter_member_id = submitter;
        let digest = hex::encode(Sha256::digest(key));
        // A resumed job must see the original pruning decision, not a new
        // verification key whenever an omitted proof has changed.
        // Mark an empty unkeyed baseline explicitly. A pre-upgrade job lacks
        // this field and can only be resumed unchanged when no work is at risk.
        let legacy_empty = (input.operation == "replan_node"
            && input.operation_id.is_none()
            && affected.is_none())
        .then(|| intent.to_string());
        if affected.is_some() || legacy_empty.is_some() {
            intent["affected_work"] = json!(affected);
        }
        let intent_json = intent.to_string();
        let member = input.actor.member_id.as_ref().unwrap_or(&input.actor.role);
        let job_id = random_job_id()?;
        let mut attempt = 0u64;
        let reservation = loop {
            // Only a settled infrastructure fault can advance the attempt.
            // A concurrent retry always competes for the same unique DB key.
            let request_id = format!("pmreplan-{digest}-{attempt}");
            payload.request.request_id = request_id.clone();
            payload.request.delivery_id = request_id;
            self.api.preflight_lean_payload(&payload)?;
            let request_json = json!(payload.request).to_string();
            let reserved = self
                .repo
                .reserve_external_job(&CreateExternalVerificationJobRequest {
                    job_id: job_id.clone(),
                    operation: input.operation.clone(),
                    node_id: leaf.node_id.clone(),
                    task_id: leaf.task_id.clone(),
                    node_version: leaf.node_version,
                    // Lease-free work must not look like an attempt by a Prover.
                    lease_epoch: 0,
                    agent_id: input.agent_id.as_ref().unwrap_or(member).clone(),
                    member_id: member.clone(),
                    authenticated_member: input.actor.member_id.clone(),
                    instance_session: input.instance_session.clone(),
                    submission_id: format!("replan_{digest}_{attempt}"),
                    explicit_submission: false,
                    request_digest: digest.clone(),
                    payload_json: intent_json.clone(),
                    verifier_target: "trusted".into(),
                    verifier_request_id: format!("pending-{}", &job_id[3..]),
                    verifier_request_json: request_json.clone(),
                    lease_ttl_seconds: 0.0,
                    now: input.now + started.elapsed().as_secs_f64(),
                    ..Default::default()
                })
                .await
                .map_err(DataError::into_domain)?;
            let job = &reserved.record;
            if !caller_identity_can_read_job(
                input.actor.member_id.as_deref(),
                input.instance_session.as_deref(),
                Some(&input.actor.role),
                job,
            ) || job.authenticated_member != input.actor.member_id
                || job.instance_session != input.instance_session
            {
                return Err(DomainError::Forbidden("private verification job".into()));
            }
            if job.payload_json != intent_json && legacy_empty.as_ref() != Some(&job.payload_json) {
                return Err(DomainError::Conflict(
                    "replan binding or affected verified proofs changed. Inspect the task and revise the plan.".into(),
                ));
            }
            if job.request_digest != digest
                || job.verifier_request_json != request_json
                || job.node_version != leaf.node_version
                || job.task_id != leaf.task_id
                || job.verifier_target != "trusted"
            {
                return Err(DomainError::Conflict(
                    "replan verification binding changed".into(),
                ));
            }
            if !job_is_retryable_failure(job) {
                break reserved;
            }
            attempt += 1;
        };

        let job_id = reservation.record.job_id.clone();
        let drive = self.drive_replan_job(
            reservation,
            &payload,
            ImportProfile::classify(&effective_imports),
            input.now,
            started,
        );
        let settled = if self.glue_inline_wait.is_zero() {
            drive.await?
        } else {
            let remaining = self.glue_inline_wait.saturating_sub(started.elapsed());
            tokio::time::timeout(remaining, drive)
                .await
                .unwrap_or(Ok(None))?
        };
        let Some(public) = settled else {
            return Ok(ReplanGlueVerifyOutcome::Pending(json!({
                "ok": false, "verified": false, "pending": true, "retryable": true,
                "error_code": "REPLAN_VERIFICATION_PENDING",
                "error": "Poll get_verification_job with job_id, or repeat the original replan operation to resume it. Only the original operation can apply a successful check.",
                "operation": input.operation, "node_id": leaf.node_id,
                "target_version": leaf.node_version, "job_id": job_id,
                "request_id": payload.request.request_id, "retry_after_seconds": 3,
            })));
        };
        let mut result: Value =
            serde_json::from_str(public.result_json.as_deref().unwrap_or(""))
                .map_err(|_| DomainError::Internal("corrupt replan verification result".into()))?;
        if result["ok"] == true
            && result["verified"] == true
            && result["trusted"] == true
            && result["verification_only"] == true
            && result["outcome"] == "passed"
            && result["target_version"] == leaf.node_version
        {
            return Ok(ReplanGlueVerifyOutcome::Passed {
                effective_imports: effective_imports.into_iter().collect(),
                task_id: leaf.task_id.clone(),
                target_version: leaf.node_version,
                context_digest: DecompositionVerificationContext::replan_write_digest(
                    context_digest,
                    affected.as_deref(),
                ),
                job_id: Some(job_id),
            });
        }
        // A fast worker can finish during the initial MCP call. Give the
        // caller the same sanitized evidence as an authorized status poll.
        // Rejected is a tool error and cannot apply or approve the proposal.
        if result["error_code"] == "INVALID_INPUT"
            || (result["verification_only"] == true
                && matches!(
                    result["outcome"].as_str(),
                    Some("infra_fault" | "exhausted")
                ))
        {
            result["job_id"] = json!(job_id);
            return Ok(ReplanGlueVerifyOutcome::Rejected(result));
        }
        if result["error_code"] == "VERIFIER_DISPATCH_REJECTED" {
            let message = format!("verifier rejected the replan request (job_id={job_id})");
            if result["reason"] == "request_conflict" {
                return Err(DomainError::Conflict(message));
            }
            let reason = result["reason"].as_str().and_then(known_rejection);
            return Err(DomainError::BadRequest(match reason {
                Some(code) => format!("{message} ({code})"),
                None => message,
            }));
        }
        if result["execution_class"] != "PROOF_REJECTED" {
            return Err(DomainError::ServiceUnavailable(format!(
                "replan glue verification failed (job_id={job_id}); retry the same operation"
            )));
        }
        Ok(ReplanGlueVerifyOutcome::Rejected(result))
    }

    async fn drive_replan_job(
        &self,
        reservation: ReserveExternalJobOutcome,
        payload: &VerifierLeanPayload,
        profile: ImportProfile,
        now: f64,
        started: Instant,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let mut job = reservation.record;
        if !job.pending {
            return Ok(Some(job.to_public()));
        }
        // Recover a crash between reservation and dispatch only after the RPC
        // grace period, a fresh authorized call, and a definitive remote 404.
        // A lost acknowledgement reuses the original envelope in all cases.
        let mut recover = false;
        if !reservation.inserted && job.verifier_request_id.starts_with("pending-") {
            let probe_at = self
                .repo
                .external_job_clock_now(now + started.elapsed().as_secs_f64())
                .await
                .map_err(DataError::into_domain)?;
            let probe_started = Instant::now();
            if probe_at - job.created_at > DISPATCH_TIMEOUT_SECS
                && probe_at - job.created_at <= REPLAN_RECOVERY_SECS
                && matches!(
                    self.api.probe_trusted_status(&payload.request).await,
                    Err(DomainError::NotFound(_))
                )
            {
                let after_probe = probe_at + probe_started.elapsed().as_secs_f64();
                recover = self
                    .repo
                    .claim_replan_resend(&job, after_probe, probe_at - DISPATCH_TIMEOUT_SECS)
                    .await
                    .map_err(DataError::into_domain)?;
            }
        }
        if reservation.inserted || recover {
            self.import_metrics.record(ImportPath::Replan, profile);
            match self.api.enqueue_trusted_lean(payload).await {
                Ok(_) => {}
                Err(err) if reservation.inserted && is_confirmed_unsent(&err) => {
                    let fault = unsent_replan_fault(&payload.request.request_id);
                    return self
                        .complete_mcp_fault(job, &fault.to_string(), now)
                        .await
                        .map(Some);
                }
                Err(err @ (DomainError::BadRequest(_) | DomainError::Conflict(_))) => {
                    let mut fault = replan_fault(
                        &payload.request.request_id,
                        "dispatch",
                        "VERIFIER_DISPATCH_REJECTED",
                        "verifier rejected the replan request",
                        false,
                    );
                    let reason = match &err {
                        DomainError::Conflict(_) => Some("request_conflict"),
                        DomainError::BadRequest(message) => lean_rejection_code(message),
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        fault["reason"] = json!(reason);
                    }
                    return self
                        .complete_mcp_fault(job, &fault.to_string(), now)
                        .await
                        .map(Some);
                }
                // Neither a connection loss nor an expired RPC proves that
                // the queue rejected the request. Leave it probeable.
                Err(_) => return Ok(None),
            }
            job = self
                .repo
                .attach_external_job_request(
                    &job.job_id,
                    &payload.request.request_id,
                    &job.verifier_request_json,
                    now + started.elapsed().as_secs_f64(),
                )
                .await
                .map_err(DataError::into_domain)?
                .unwrap_or(job);
        }
        self.wait_for_glue_job(job, now, started)
            .await
            .map(|opt| opt.map(|reconciled| reconciled.record))
    }
}
