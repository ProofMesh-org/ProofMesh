//! Verification job claims, lease renewals and atomic completion.
use super::*;
use pm_data::{CompletionDisposition, VerificationReport};

/// Computes the deterministic SHA-256 hex digest of a completion payload using
/// recursively sorted object keys (aligned with `proofmesh/verifier_pool.py::complete_job`).
pub fn hash_completion_payload(payload: &Value) -> String {
    let canonical = canonicalize_json(payload);
    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

fn validate_completion_report(
    report: &pm_domain::VerifyResultReport,
    expected_backend: &str,
) -> Result<(), DomainError> {
    if report.backend != expected_backend {
        return Err(DomainError::BadRequest(
            "result does not match requested compiler".into(),
        ));
    }
    if report.ok && expected_backend != "mock" && !report.compiler_checked {
        return Err(DomainError::BadRequest(
            "successful Lean result is missing compiler evidence".into(),
        ));
    }
    Ok(())
}

impl<R: VerifierQueueRepository + VerifierWorkerRepository + LeaseReclaimer> VerifierService<R> {
    /// Claim the next eligible verification job using `FOR UPDATE SKIP LOCKED`.
    pub async fn claim_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimJobInput,
        now: f64,
    ) -> Result<Option<ClaimedVerificationJob>, DomainError> {
        let started = Instant::now();
        authorize_verifier(caller)?;
        validate_worker_identity(&input.worker_id, &input.backend)?;
        validate_claim_filters(&input.kinds, &input.job_classes)?;
        if input
            .claim_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(DomainError::BadRequest("claim_id must be nonempty".into()));
        }
        let ttl = validate_lease_ttl(input.lease_ttl_seconds.unwrap_or(self.policy.job_lease_ttl))?;

        let Some(worker) = self
            .repo
            .get_worker(&input.worker_id, now)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Err(DomainError::NotFound(format!(
                "worker {} is not registered",
                input.worker_id
            )));
        };
        check_worker_ownership(caller, &worker)?;
        if !selfcheck::instance_can_claim(&worker, input.instance_id.as_deref())? {
            self.repo
                .check_claim_instance(&input.worker_id, input.instance_id.as_deref())
                .await
                .map_err(DataError::into_domain)?;
            return Ok(None);
        }

        if worker.backend != input.backend {
            return Err(DomainError::BadRequest(
                "worker backend does not match claim backend".into(),
            ));
        }

        let caps = validate_capabilities(&worker.capabilities_json)?;
        let only_own = input.only_own || caps.only_own;
        let participant_shared_drafts = caps.participant_shared_drafts;
        if (only_own || participant_shared_drafts)
            && (caller.member_id.is_none() || caller.member_id != worker.member_id)
        {
            return Err(DomainError::Forbidden(
                "participant drafts require the worker owner".into(),
            ));
        }
        if participant_shared_drafts
            && (worker.backend != "lean"
                || worker.selfcheck_interval.is_none()
                || input.instance_id.is_none()
                || input.admission_token_hash.is_some())
        {
            return Err(DomainError::Forbidden(
                "shared drafts require participant self-checks".into(),
            ));
        }
        if let Some(ref token_hash) = input.admission_token_hash {
            let grant = self
                .repo
                .get_active_admission(token_hash, now)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| {
                    DomainError::Forbidden("verifier admission expired or unknown".into())
                })?;
            if grant.worker_id != worker.worker_id
                || worker.member_id.as_deref() != Some(grant.member_id.as_str())
            {
                return Err(DomainError::Forbidden(
                    "verifier admission does not match worker identity".into(),
                ));
            }
        } else if worker.backend == "lean"
            && !participant_shared_drafts
            && !(only_own && worker.selfcheck_interval.is_some() && input.instance_id.is_some())
            && !caller.trusted_verifier
            && !caller.is_admin()
        {
            return Err(DomainError::Forbidden(
                "Lean verification claims require verifier admission".into(),
            ));
        }

        // A lost claim reply can leave every slot busy. Re-check the specific
        // grant under the worker lock before deciding whether a new one fits.
        let allow_new = worker.active_jobs < worker.max_concurrency
            && is_worker_dispatch_healthy(&worker, "L1", now, self.policy.worker_stale_seconds)
            && (!participant_shared_drafts
                || is_worker_dispatch_healthy(
                    &worker,
                    "L1_MATHLIB",
                    now,
                    self.policy.worker_stale_seconds,
                ));
        if !allow_new && input.claim_id.is_none() {
            return Ok(None);
        }

        let allowed_kinds = effective_worker_kinds(
            &worker.backend,
            &worker.worker_version,
            caps.declared_kinds.as_deref(),
            caps.protocol_version,
        );
        let kinds = if input.kinds.is_empty() {
            allowed_kinds
        } else {
            input
                .kinds
                .iter()
                .filter(|k| allowed_kinds.iter().any(|allowed| allowed == *k))
                .cloned()
                .collect()
        };
        if kinds.is_empty() {
            return Ok(None);
        }

        let worker_tier = MemoryTier::parse(&worker.memory_tier).unwrap_or(MemoryTier::Tier8g);
        let memory_tiers = eligible_memory_tiers(worker_tier);

        let worker_trusted = worker.trusted;
        let req = ClaimVerificationJobRequest {
            only_own,
            participant_shared_drafts,
            drafts_only: only_own
                || participant_shared_drafts
                || !(worker.trusted && (caller.trusted_verifier || caller.is_admin())),
            caller_trusted: caller.trusted_verifier || caller.is_admin(),
            instance_id: input.instance_id.clone(),
            worker_id: worker.worker_id,
            worker_member_id: worker.member_id,
            worker_admission: input.admission_token_hash.clone(),
            claim_id: input.claim_id.clone(),
            backend: input.backend.clone(),
            kinds,
            job_classes: input.job_classes.clone(),
            memory_tiers,
            environment_pin: input.environment_pin.clone(),
            lease_ttl_seconds: ttl,
            now,
        };
        let claimed = self
            .repo
            .dispatch_verification_job(&req, allow_new)
            .await
            .map_err(DataError::into_domain)?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            if let Some(ref job) = claimed {
                let untrusted_auth = !worker_trusted && job.trust_tier == "AUTHORITATIVE";
                let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.claim.host")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .worker_id(Some(job.worker_id.as_str()))
                    .job_id(Some(job.job_id.as_str()))
                    .claim_id(input.claim_id.as_deref())
                    .task_id(job.task_id.as_deref())
                    .node_id(job.node_id.as_deref())
                    .lease_epoch(Some(job.lease_epoch))
                    .transition(Some("QUEUED"), Some("RUNNING"))
                    .anomaly_if(untrusted_auth, "untrusted_claimed_authoritative")
                    .detail_kv("queue", json!("verification"))
                    .detail_kv("trusted", json!(worker_trusted))
                    .detail_kv("trust_tier", json!(job.trust_tier))
                    .detail_kv("kind", json!(job.kind))
                    .detail_kv("attempts", json!(job.attempts))
                    .detail_kv("max_attempts", json!(job.max_attempts))
                    .detail_kv(
                        "admission_present",
                        json!(input.admission_token_hash.is_some()),
                    );
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
        }
        Ok(claimed)
    }

    /// Renew a claimed verification job lease (fenced by worker_id + lease_epoch + expiry).
    pub async fn heartbeat_verification_job(
        &self,
        caller: &WorkerCaller,
        job_id: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError> {
        authorize_verifier(caller)?;
        validate_worker_identity(worker_id, &self.backend)?;
        let ttl = validate_lease_ttl(lease_ttl_seconds.unwrap_or(self.policy.job_lease_ttl))?;
        let worker = self
            .repo
            .get_worker(worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {worker_id} is not registered"))
            })?;
        check_worker_ownership(caller, &worker)?;
        self.repo
            .heartbeat_verification_job(&HeartbeatJobRequest {
                job_id: job_id.to_string(),
                worker_id: worker_id.to_string(),
                lease_epoch,
                lease_ttl_seconds: ttl,
                now,
            })
            .await
            .map_err(DataError::into_domain)
    }

    /// Classify, fence-complete (or requeue), and record worker fault attribution for a verification job.
    pub async fn complete_verification_job(
        &self,
        caller: &WorkerCaller,
        input: &CompleteJobInput,
        now: f64,
    ) -> Result<pm_domain::ClassifiedOutcome, DomainError> {
        let started = Instant::now();
        authorize_verifier(caller)?;
        validate_worker_identity(&input.worker_id, &self.backend)?;

        let worker = self
            .repo
            .get_worker(&input.worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {} is not registered", input.worker_id))
            })?;
        check_worker_ownership(caller, &worker)?;
        let job = self
            .repo
            .get_verification_job_context(&input.job_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::Conflict("stale or mismatched verification job lease".into())
            })?;
        // The Python verifier always reports Docker for L2, including Lean workers.
        let expected_backend = if job.kind == "L2" {
            "docker"
        } else {
            &job.backend
        };
        validate_completion_report(&input.report, expected_backend)?;

        let classified = classify_verify_result(&input.report);
        // Successful replica votes do not consume the execution retry budget.
        let has_budget = job.attempts.saturating_sub(job.replica_count) < job.max_attempts;
        // A smaller non-L2 job with confirmed OOM requires a tier transition.
        // Do not blindly redispatch it at the same memory limit.
        let needs_escalation = classified.confirmed_oom
            && job.kind != "L2"
            && job.memory_tier != MemoryTier::Tier32g.as_str();
        let should_requeue = classified.retryable && has_budget && !needs_escalation;

        let terminal_status = if classified.effective_ok {
            VerificationTerminalStatus::Done
        } else if should_requeue {
            VerificationTerminalStatus::Requeue
        } else {
            VerificationTerminalStatus::Failed
        };

        let result_json = input.report.result_json.clone().or_else(|| {
            let mut receipt = json!({
                "ok": classified.effective_ok,
                "guard_ok": input.report.guard_ok,
                "backend": input.report.backend,
                "compiler_checked": input.report.compiler_checked,
                "duration_ms": input.report.duration_ms,
                "peak_rss_mb": input.report.peak_rss_mb,
                "errors": input.report.errors,
                "diagnostic": input.report.diagnostic,
                "lean_error_digest": input.report.lean_error_digest,
                "verifiable_fact": input.report.verifiable_fact,
                "resource_limits": input.report.resource_limits,
                "execution_class": classified.execution_class.map(ExecutionClass::as_str),
                "retryable": classified.retryable,
                "counts_toward_job_outcome": classified.counts_toward_job_outcome,
                "suggested_action": classified.suggested_action,
            });
            // The fallback job runner deserializes ordinary drafts as VerifyResult.
            // An extra artifact field, even null, invalidates that receipt.
            if let Some(sha) = &input.report.artifact_sha256 {
                receipt["artifact_sha256"] = json!(sha);
            }
            Some(receipt.to_string())
        });

        let request = CompleteVerificationJobRequest {
            job_id: input.job_id.clone(),
            worker_id: input.worker_id.clone(),
            lease_epoch: input.lease_epoch,
            terminal_status,
            result_json,
            completion_digest: input.report.completion_digest.clone(),
            execution_class: classified.execution_class.map(|c| c.as_str().to_string()),
            retryable: Some(classified.retryable),
            counts_toward_job_outcome: Some(classified.counts_toward_job_outcome),
            now,
        };

        let auto_cd = if classified.execution_class == Some(ExecutionClass::EnvFault) {
            evaluate_env_fault_cooldown(&worker, &self.policy, now)
        } else {
            None
        };

        let auto_cd_triggered = auto_cd.is_some();
        let auto_cd_level = auto_cd.as_ref().map(|d| d.level);
        let auto_cd_reason = auto_cd.as_ref().map(|d| d.reason.clone());
        let outcome = RecordWorkerOutcome {
            worker_id: worker.worker_id.clone(),
            now,
            ok: classified.effective_ok,
            execution_class: classified.execution_class,
            duration_ms: input.report.duration_ms,
            auto_cooldown_until: auto_cd.as_ref().map(|d| d.until),
            auto_cooldown_reason: auto_cd.as_ref().map(|d| d.reason.clone()),
            auto_cooldown_level: auto_cd.as_ref().map(|d| d.level),
            health_event: auto_cd.map(|d| d.event),
        };
        let disposition = self
            .repo
            .commit_verification_report(&VerificationReport {
                request: &request,
                member_id: worker.member_id.as_deref(),
                report: &input.report,
                outcome: &outcome,
            })
            .await
            .map_err(DataError::into_domain)?;
        if disposition == CompletionDisposition::Replayed {
            return Ok(classified);
        }
        if let Some(until) = outcome.auto_cooldown_until {
            tracing::warn!(
                worker_id = %worker.worker_id,
                cooldown_until = until,
                cooldown_level = ?auto_cd_level,
                reason = ?auto_cd_reason,
                "verifier auto-cooldown triggered"
            );
        }

        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let after_state = match terminal_status {
                VerificationTerminalStatus::Done => "DONE",
                VerificationTerminalStatus::Requeue => "QUEUED",
                VerificationTerminalStatus::Failed => "FAILED",
            };
            let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.complete.host")
                .outcome(if classified.effective_ok {
                    CheckpointOutcome::Ok
                } else {
                    CheckpointOutcome::Error
                })
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .worker_id(Some(worker.worker_id.as_str()))
                .job_id(Some(input.job_id.as_str()))
                .lease_epoch(Some(input.lease_epoch))
                .transition(Some("RUNNING"), Some(after_state))
                .anomaly_if(auto_cd_triggered, "auto_cooldown_triggered")
                .anomaly_if(classified.confirmed_oom, "confirmed_oom")
                .detail_kv("queue", json!("verification"))
                .detail_kv("effective_ok", json!(classified.effective_ok))
                .detail_kv(
                    "execution_class",
                    json!(classified.execution_class.map(ExecutionClass::as_str)),
                )
                .detail_kv("retryable", json!(classified.retryable))
                .detail_kv("report_duration_ms", json!(input.report.duration_ms))
                .detail_kv("peak_rss_mb", json!(input.report.peak_rss_mb))
                .detail_kv("auto_cooldown_level", json!(auto_cd_level))
                .detail_kv("auto_cooldown_reason", json!(auto_cd_reason));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }

        Ok(classified)
    }
}
