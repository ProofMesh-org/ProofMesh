//! Host reservations for proposals and structured planner executions. A
//! completed job is evidence about a glue obligation, never a graph write.
use super::super::{
    build_diagnostic_fields, caller_identity_can_read_job, job_is_retryable_failure, random_job_id,
    DISPATCH_TIMEOUT_SECS,
};
use super::*;
use pm_domain::{
    CreateExternalVerificationJobRequest, ExternalVerificationJobRecord, LeafVerificationContext,
    PublicVerificationJobRecord, ReserveExternalJobOutcome,
};
use serde_json::Value;

// Allow one dispatch grace period for the initial POST and one for an
// authorized replay. A resend near the deadline gets its own RPC grace.
const REPLAN_RECOVERY_SECS: f64 = 2.0 * DISPATCH_TIMEOUT_SECS;

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    fn replan_scope_digest(&self) -> String {
        hex::encode(Sha256::digest(self.api.lean_replay_scope().to_string()))
    }

    pub(super) async fn verify_replan_job(
        &self,
        input: ReplanGlueVerifyInput,
        leaf: &LeafVerificationContext,
        context_digest: String,
        effective_imports: BTreeSet<String>,
        mut payload: VerifierLeanPayload,
        started: Instant,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        // IDs are empty here. The scope includes same-host plan settings and
        // worker identity. The caller and clock are excluded from payload_json.
        let intent = json!({
            "input": input,
            "context_digest": context_digest,
            "scope_digest": self.replan_scope_digest(),
        });
        let key = serde_json::to_vec(&(
            "pm-replan-job-v1",
            &input.actor,
            &input.agent_id,
            &input.instance_session,
            &intent,
            &payload,
        ))
        .map_err(|e| DomainError::Internal(format!("encode replan key: {e}")))?;
        let digest = hex::encode(Sha256::digest(key));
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
            if job.request_digest != digest
                || job.payload_json != intent_json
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
        let result: Value = serde_json::from_str(public.result_json.as_deref().unwrap_or(""))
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
                context_digest,
                job_id: Some(job_id),
            });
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
        let probe_at = now + started.elapsed().as_secs_f64();
        let recover = !reservation.inserted
            && job.verifier_request_id.starts_with("pending-")
            && probe_at - job.created_at > DISPATCH_TIMEOUT_SECS
            && probe_at - job.created_at <= REPLAN_RECOVERY_SECS
            && matches!(
                self.api.probe_trusted_status(&payload.request).await,
                Err(DomainError::NotFound(_))
            )
            && self
                .repo
                .claim_replan_resend(
                    &job,
                    now + started.elapsed().as_secs_f64(),
                    probe_at - DISPATCH_TIMEOUT_SECS,
                )
                .await
                .map_err(DataError::into_domain)?;
        if reservation.inserted || recover {
            self.import_metrics.record(ImportPath::Replan, profile);
            match self.api.enqueue_trusted_lean(payload).await {
                Ok(_) => {}
                Err(err @ (DomainError::BadRequest(_) | DomainError::Conflict(_))) => {
                    self.complete_permanent_mcp_fault(
                        job,
                        "verifier rejected the replan request",
                        now,
                    )
                    .await?;
                    return Err(err);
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
        self.wait_for_glue_job(job, now, started).await
    }

    /// Called by the sweeper, authorized status reads and inline replays. No
    /// caller credentials are replayed here and no graph operations run.
    pub(in crate::verifier::reconciler) async fn reconcile_replan_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let Ok(req) = serde_json::from_str::<VerifierRequestEnvelope>(&job.verifier_request_json)
        else {
            return self
                .complete_corrupt_payload_fault(job, "invalid replan envelope", now)
                .await;
        };
        let unconfirmed = job.verifier_request_id.starts_with("pending-");
        if job.verifier_target != "trusted"
            || !is_lean_l1_capability(&req.capability)
            || (!unconfirmed && job.verifier_request_id != req.request_id)
            || req.project_id != contract_identifier("task", &job.task_id)
            || req.work_id != contract_identifier("node", &job.node_id)
            || req.work_version != job.node_version.max(1) as u64
            || req.request_id != req.delivery_id
            || !req
                .request_id
                .starts_with(&format!("pmreplan-{}-", job.request_digest))
        {
            return self
                .complete_corrupt_payload_fault(job, "invalid replan job binding", now)
                .await;
        }
        let scope_matches = serde_json::from_str::<Value>(&job.payload_json)
            .is_ok_and(|intent| intent["scope_digest"] == self.replan_scope_digest());
        if !scope_matches
            || self.api.trusted_scope()
                != Some((req.capability.as_str(), req.environment_id.as_str()))
        {
            return self
                .complete_permanent_mcp_fault(job, "replan verifier scope changed", now)
                .await;
        }
        let started = Instant::now();
        let probe_at = now;
        // A pre-ack probe must not remove a same-host plan on an early 404.
        let status = if unconfirmed {
            let status = self.api.probe_trusted_status(&req).await;
            if status.is_ok() {
                self.repo
                    .attach_external_job_request(
                        &job.job_id,
                        &req.request_id,
                        &job.verifier_request_json,
                        now,
                    )
                    .await
                    .map_err(DataError::into_domain)?;
            }
            status
        } else {
            self.api.poll_trusted_status(&req).await
        };
        let now = now + started.elapsed().as_secs_f64();
        let (passed, receipt) = match status {
            Err(DomainError::NotFound(_)) if !unconfirmed => {
                return self
                    .complete_permanent_mcp_fault(job, "external replan request expired", now)
                    .await;
            }
            Err(DomainError::NotFound(_)) if probe_at - job.created_at > REPLAN_RECOVERY_SECS => {
                let fault = json!({
                    "ok": false, "verified": false, "trusted": false,
                    "compiler_checked": false, "draft_only": false, "retryable": true,
                    "execution_class": "ENV_FAULT",
                    "error": "unacknowledged replan dispatch missing after recovery window",
                });
                let current = self
                    .repo
                    .expire_missing_replan_job(
                        &job,
                        probe_at - DISPATCH_TIMEOUT_SECS,
                        &fault.to_string(),
                        now,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                if current.pending {
                    self.repo
                        .touch_external_job(&current.job_id, now)
                        .await
                        .map_err(DataError::into_domain)?;
                }
                return Ok(current.to_public());
            }
            Err(DomainError::Internal(_)) => {
                return self
                    .complete_corrupt_payload_fault(job, "invalid replan verifier receipt", now)
                    .await;
            }
            Err(_) | Ok(TrustedJobStatus::Pending { .. }) => {
                self.repo
                    .touch_external_job(&job.job_id, now)
                    .await
                    .map_err(DataError::into_domain)?;
                return Ok(job.to_public());
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                trusted: true,
                verified,
                receipt_json,
                ..
            }) if matches!(
                (outcome.as_str(), verified),
                ("passed", true) | ("failed", false)
            ) =>
            {
                (verified, receipt_json)
            }
            Ok(status) if retryable_terminal(&status) => {
                return self
                    .complete_permanent_mcp_fault(
                        job,
                        "replan verifier exhausted retries or returned no trusted verdict",
                        now,
                    )
                    .await;
            }
            Ok(_) => {
                return self
                    .complete_corrupt_payload_fault(
                        job,
                        "unexpected or untrusted replan verifier receipt",
                        now,
                    )
                    .await;
            }
        };
        let (diagnostic, digest, mut errors, _) = build_diagnostic_fields(
            passed,
            true,
            &job.operation,
            receipt.get("detail").and_then(Value::as_str),
        );
        let mut result = json!({
            "job_id": job.job_id, "node_id": job.node_id, "operation": job.operation,
            "target_version": job.node_version, "verification_only": true,
            "ok": passed, "verified": passed, "trusted": true, "compiler_checked": true,
            "retryable": false, "diagnostic": diagnostic, "lean_error_digest": digest,
            "verifier_worker_id": receipt.get("worker_id").and_then(Value::as_str),
        });
        if passed {
            result["outcome"] = json!("passed");
            result["verifiable_fact"] = json!("Lean compiled the replan glue proof");
            result["next_action"] = json!("retry the original replan operation");
        } else {
            if errors.is_empty() {
                errors.push("glue verification failed".into());
            }
            result["outcome"] = json!("failed");
            result["execution_class"] = json!("PROOF_REJECTED");
            result["error_code"] = json!("COMPILE_ERROR");
            result["error"] = json!("glue verification failed");
            result["errors"] = json!(errors);
            result["verifiable_fact"] = json!("Lean rejected the replan glue proof");
        }
        let settled = self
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
            .ok_or_else(|| DomainError::NotFound(format!("verification job {}", job.job_id)))?;
        Ok(settled.to_public())
    }
}
