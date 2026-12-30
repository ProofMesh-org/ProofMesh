use super::*;
use crate::verifier::client::ExhaustionReason;
use crate::verifier::reconciler::build_diagnostic_fields;
use pm_domain::{ExternalVerificationJobRecord, PublicVerificationJobRecord};

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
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
            let fault = replan_fault(
                &req.request_id,
                "scope",
                "VERIFIER_SCOPE_CHANGED",
                "replan verifier scope changed",
                true,
            );
            return self.complete_mcp_fault(job, &fault.to_string(), now).await;
        }
        let started = Instant::now();
        // A pre-ack probe must not remove a same-host plan on an early 404.
        let (probe_at, probe_started, status) = if unconfirmed {
            let probe_at = self
                .repo
                .external_job_clock_now(now)
                .await
                .map_err(DataError::into_domain)?;
            let probe_started = Instant::now();
            let status = self.api.probe_trusted_status(&req).await;
            if status.is_ok() {
                self.repo
                    .attach_external_job_request(
                        &job.job_id,
                        &req.request_id,
                        &job.verifier_request_json,
                        probe_at + probe_started.elapsed().as_secs_f64(),
                    )
                    .await
                    .map_err(DataError::into_domain)?;
            }
            (Some(probe_at), Some(probe_started), status)
        } else {
            (None, None, self.api.poll_trusted_status(&req).await)
        };
        let now = now + started.elapsed().as_secs_f64();
        let (passed, receipt) = match status {
            Err(DomainError::NotFound(_)) if !unconfirmed => {
                let fault = replan_fault(
                    &req.request_id,
                    "status",
                    "VERIFIER_REQUEST_EXPIRED",
                    "external replan request expired",
                    true,
                );
                return self.complete_mcp_fault(job, &fault.to_string(), now).await;
            }
            Err(err)
                if (matches!(err, DomainError::NotFound(_)) || is_confirmed_unsent(&err))
                    && probe_at.is_some_and(|at| at - job.created_at > REPLAN_RECOVERY_SECS) =>
            {
                let probe_at = probe_at.unwrap();
                let after_probe = probe_at + probe_started.unwrap().elapsed().as_secs_f64();
                let fault = if is_confirmed_unsent(&err) {
                    unsent_replan_fault(&req.request_id)
                } else {
                    replan_fault(
                        &req.request_id,
                        "dispatch",
                        "VERIFIER_DISPATCH_MISSING",
                        "unacknowledged replan dispatch missing after recovery window",
                        true,
                    )
                };
                let current = self
                    .repo
                    .expire_missing_replan_job(
                        &job,
                        probe_at - DISPATCH_TIMEOUT_SECS,
                        &fault.to_string(),
                        after_probe,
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
            Ok(TrustedJobStatus::Completed {
                outcome,
                verified: false,
                failure_class,
                receipt_json,
                ..
            }) if outcome == "infra_fault" => {
                let fault = infra_fault(&req.request_id, failure_class.as_deref(), &receipt_json);
                return self.complete_mcp_fault(job, &fault.to_string(), now).await;
            }
            Ok(status) if retryable_terminal(&status) => {
                let (attempts, reason) = match status {
                    TrustedJobStatus::ExhaustedWithDetails { attempts, reason } => {
                        (attempts, reason)
                    }
                    TrustedJobStatus::Exhausted => (None, None),
                    _ => {
                        let fault = replan_fault(
                            &req.request_id,
                            "worker",
                            "VERIFIER_NO_VERDICT",
                            "replan verifier returned no trusted verdict",
                            true,
                        );
                        return self.complete_mcp_fault(job, &fault.to_string(), now).await;
                    }
                };
                let (code, message) = match reason {
                    Some(ExhaustionReason::QueueWaitTimeout) => (
                        "VERIFIER_QUEUE_TIMEOUT",
                        "replan verifier dispatch deadline expired",
                    ),
                    Some(ExhaustionReason::LeaseExpired) => {
                        ("VERIFIER_LEASE_EXPIRED", "replan verifier lease expired")
                    }
                    None => (
                        "VERIFIER_EXHAUSTED",
                        "replan verifier exhausted without a receipt",
                    ),
                };
                let mut fault = replan_fault(&req.request_id, "queue", code, message, true);
                fault["outcome"] = json!("exhausted");
                fault["attempts"] = json!(attempts);
                return self.complete_mcp_fault(job, &fault.to_string(), now).await;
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
