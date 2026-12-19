//! Phase 2 Verifier scheduling and worker control-plane business layer (`pm-service::verifier`).
//!
//! Strictly free of SQL drivers and HTTP types: orchestrates worker registration,
//! admission verification, `SKIP LOCKED` job/certificate/build claim & writeback,
//! fault attribution, and cooldown transitions solely via `pm-data` traits.

mod certificate;
pub mod classification;
pub mod health;
mod selfcheck;
pub mod validation;

pub use certificate::decode_certificate_artifact;

use crate::verifier::{
    classification::classify_verify_result,
    health::{aggregate_pool_metrics, compute_worker_health_status, is_worker_dispatch_healthy},
    validation::{
        effective_worker_kinds, eligible_memory_tiers, validate_capabilities, validate_capacity,
        validate_claim_filters, validate_cooldown_params, validate_lease_ttl,
        validate_worker_identity, validate_worker_version, worker_update_available,
    },
};
use pm_data::{
    DataError, LeaseReclaimer, MetricsRepository, VerifierQueueRepository, VerifierWorkerRepository,
};
use pm_domain::{
    render_prometheus_metrics, sanitize_hardware, ApplyCooldownCommand, CertificateJobOutcome,
    CheckpointEvent, CheckpointOutcome, ClaimBuildInput, ClaimCertificateInput,
    ClaimCertificateJobRequest, ClaimJobInput, ClaimModuleBuildJobRequest,
    ClaimVerificationJobRequest, ClaimedCertificateJob, ClaimedModuleBuildJob,
    ClaimedVerificationJob, CompleteCertificateJobRequest, CompleteJobInput,
    CompleteModuleBuildJobRequest, CompleteVerificationJobRequest, CooldownScope, DomainError,
    ExecutionClass, HealthPolicyConfig, HeartbeatCertificateInput, HeartbeatCertificateJobRequest,
    HeartbeatJobRequest, HostRuntimeMetrics, MemoryTier, NewHealthEvent, ReclaimReport,
    RecordWorkerOutcome, SetWorkerCooldownInput, UpsertWorkerHeartbeat, VerificationTerminalStatus,
    VerifierPoolMetrics, WorkerCaller, WorkerControlRecord, WorkerHealthEventRecord,
    WorkerHeartbeatInput, WorkerHeartbeatResponse, CHECKPOINT_TARGET, HOST_VERSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Instant;

/// Hashes a raw worker admission session token into the SHA-256 hex key stored in
/// `verifier_admissions.token_hash` (matching `proofmesh/admission.py::digest`).
pub fn hash_admission_session(session: &str) -> String {
    hex::encode(Sha256::digest(session.as_bytes()))
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut sorted = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Computes the deterministic SHA-256 hex digest of a completion payload using
/// recursively sorted object keys (aligned with `proofmesh/verifier_pool.py::complete_job`).
pub fn hash_completion_payload(payload: &Value) -> String {
    let canonical = canonicalize_json(payload);
    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

/// Phase 2 Verifier control-plane service.
#[derive(Debug, Clone)]
pub struct VerifierService<R> {
    repo: R,
    backend: String,
    policy: HealthPolicyConfig,
    selfcheck_baseline: Option<selfcheck::ProbeBaseline>,
}

impl<R> VerifierService<R> {
    pub fn new(repo: R, backend: impl Into<String>, policy: HealthPolicyConfig) -> Self {
        Self {
            repo,
            backend: backend.into(),
            policy,
            selfcheck_baseline: None,
        }
    }

    /// Load the same baseline policy JSON used by the Python Worker.
    pub fn with_selfcheck_baseline(mut self, policy: &str) -> Result<Self, String> {
        self.selfcheck_baseline = Some(selfcheck::ProbeBaseline::parse(policy)?);
        Ok(self)
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn policy(&self) -> &HealthPolicyConfig {
        &self.policy
    }
}

fn authorize_verifier(caller: &WorkerCaller) -> Result<(), DomainError> {
    if !caller.is_authenticated() {
        return Err(DomainError::Unauthorized("bearer token required".into()));
    }
    if !caller.has_verifier_access() {
        return Err(DomainError::Forbidden("verifier role required".into()));
    }
    Ok(())
}

fn authorize_admin(caller: &WorkerCaller) -> Result<(), DomainError> {
    if !caller.is_authenticated() {
        return Err(DomainError::Unauthorized("bearer token required".into()));
    }
    if !caller.is_admin() {
        return Err(DomainError::Forbidden("admin role required".into()));
    }
    Ok(())
}

fn check_worker_ownership(
    caller: &WorkerCaller,
    worker: &WorkerControlRecord,
) -> Result<(), DomainError> {
    if caller.is_admin() {
        return Ok(());
    }
    if worker.member_id != caller.member_id {
        return Err(DomainError::Forbidden(
            "worker_id registered to another member".into(),
        ));
    }
    Ok(())
}

/// A `basic` admission may only serve basic-tier work (L1/AXIOMS); `heavy`
/// covers every verification job kind, including L2.
fn admission_tier_allows_job(tier: &str, required_profile: &str, kind: &str) -> bool {
    match tier {
        "heavy" => true,
        "basic" => required_profile != "heavy" && kind != "L2",
        _ => false,
    }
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
    /// Register or refresh a verifier worker heartbeat.
    pub async fn record_heartbeat(
        &self,
        caller: &WorkerCaller,
        input: &WorkerHeartbeatInput,
        now: f64,
    ) -> Result<WorkerHeartbeatResponse, DomainError> {
        let started = Instant::now();
        authorize_verifier(caller)?;
        validate_worker_identity(&input.worker_id, &input.backend)?;
        let version = validate_worker_version(&input.backend, &input.worker_version)?;
        let memory_tier = validate_capacity(
            input.max_concurrency,
            input.active_jobs,
            &input.memory_tier,
            input.available_memory_bytes,
        )?;
        let caps = validate_capabilities(&input.capabilities_json)?;
        let sanitized_hardware = caps
            .hardware
            .as_ref()
            .and_then(|raw| sanitize_hardware(raw, now));

        let trusted = caller.trusted_verifier || caller.is_admin();
        if !trusted && caller.member_id.is_none() {
            return Err(DomainError::Forbidden(
                "draft verifier requires a member identity".into(),
            ));
        }

        if caps.participant_shared_drafts && (input.backend != "lean" || caller.member_id.is_none())
        {
            return Err(DomainError::Forbidden(
                "shared drafts require a member Lean worker".into(),
            ));
        }
        let effective_kinds = effective_worker_kinds(
            &input.backend,
            &version,
            caps.declared_kinds.as_deref(),
            caps.protocol_version,
        );
        let update_available = worker_update_available(&version, caps.protocol_version);

        let mut capabilities: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&caps.sanitized_json)
                .map_err(|err| DomainError::Internal(err.to_string()))?;
        capabilities.remove(pm_domain::LIVE_MODULE_COUNT_KEY);
        capabilities.remove(pm_domain::LIVE_L2_MODULE_COUNT_KEY);
        validation::normalize_inventory_page(&mut capabilities)?;
        let probe = selfcheck::Selfcheck::parse(&mut capabilities)?;
        let (record, mut selfcheck) = self
            .repo
            .transition_worker_heartbeat(
                &UpsertWorkerHeartbeat {
                    worker_id: input.worker_id.clone(),
                    member_id: caller.member_id.clone(),
                    trusted,
                    backend: input.backend.clone(),
                    worker_version: version,
                    max_concurrency: input.max_concurrency,
                    active_jobs: input.active_jobs,
                    memory_tier: memory_tier.as_str().to_string(),
                    available_memory_bytes: input.available_memory_bytes,
                    capabilities_json: serde_json::to_string(&capabilities)
                        .map_err(|err| DomainError::Internal(err.to_string()))?,
                    hardware: sanitized_hardware.as_ref().map(|h| h.value.clone()),
                    hardware_at: sanitized_hardware.as_ref().map(|h| h.collected_at),
                    now,
                },
                probe.instance.as_deref(),
                &|prior| {
                    let merged = prior
                        .published_capabilities_json
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|err| DataError::Decode(err.to_string()))?;
                    let environments = selfcheck::probe_plan(
                        merged.as_ref().unwrap_or(&capabilities),
                        &input.backend,
                        self.selfcheck_baseline.as_ref(),
                    );
                    probe.transition(
                        prior,
                        environments,
                        &input.worker_id,
                        now,
                        self.policy.worker_stale_seconds,
                    )
                },
            )
            .await
            .map_err(DataError::into_domain)?;

        let status = compute_worker_health_status(&record, now);
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.heartbeat.host")
                .outcome(CheckpointOutcome::Ok)
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .worker_id(Some(record.worker_id.as_str()))
                .member_id(record.member_id.as_deref())
                .detail_kv("reported_active", json!(input.active_jobs))
                .detail_kv("max_concurrency", json!(record.max_concurrency))
                .detail_kv("health_status", json!(status.as_str()))
                .detail_kv("trusted", json!(record.trusted))
                .detail_kv("memory_tier", json!(record.memory_tier));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        if caps.participant_shared_drafts {
            selfcheck.insert("participant_shared_drafts".into(), json!(true));
        }
        let inventory_batch = selfcheck
            .remove("inventory_batch")
            .and_then(|id| id.as_str().map(str::to_owned));
        Ok(WorkerHeartbeatResponse {
            ok: true,
            worker_id: record.worker_id,
            server_time: now,
            host_version: HOST_VERSION.to_string(),
            update_available,
            target_tag: format!("v{HOST_VERSION}"),
            health_status: status.as_str().to_string(),
            protocol_version: caps.protocol_version,
            effective_kinds,
            inventory_batch,
            selfcheck,
        })
    }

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
        let mut worker_baseline_id = None;
        let mut worker_admission_tier = None;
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
                || !matches!(grant.tier.as_str(), "basic" | "heavy")
            {
                return Err(DomainError::Forbidden(
                    "verifier admission does not match worker identity".into(),
                ));
            }
            worker_baseline_id = Some(grant.baseline_id.clone());
            worker_admission_tier = Some(grant.tier.clone());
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
            worker_id: worker.worker_id.clone(),
            worker_member_id: worker.member_id.clone(),
            worker_admission: input.admission_token_hash.clone(),
            worker_baseline_id,
            worker_admission_tier,
            claim_id: input.claim_id.clone(),
            backend: input.backend.clone(),
            kinds,
            job_classes: input.job_classes.clone(),
            memory_tiers,
            environment_pin: input.environment_pin.clone(),
            lease_ttl_seconds: ttl,
            now,
        };

        // `claim_id` is the worker's idempotency key: a claim whose response was lost is
        // retried with the same key and must return the job it already leased, even when
        // dispatch health or the slot cap would reject a new claim. It must still be
        // within the caller's current trust and admission scope.
        if input.claim_id.as_deref().is_some_and(|id| !id.is_empty()) {
            if let Some(job) = self
                .repo
                .find_claimed_verification_job(&req)
                .await
                .map_err(DataError::into_domain)?
            {
                let context = self
                    .repo
                    .get_verification_job_context(&job.job_id)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| {
                        DomainError::Conflict("stale or mismatched verification job lease".into())
                    })?;
                let input_token = input
                    .admission_token_hash
                    .as_deref()
                    .filter(|token| !token.is_empty());
                let stored_token = context
                    .worker_admission
                    .as_deref()
                    .filter(|token| !token.is_empty());
                if input_token != stored_token {
                    return Err(DomainError::Forbidden(
                        "verification admission does not match the claimed job".into(),
                    ));
                }
                self.validate_verification_lease_scope(caller, &worker, &context, now)
                    .await?;
                return Ok(Some(job));
            }
        }

        if req.kinds.is_empty() {
            return Ok(None);
        }

        // Respect dispatch health (cooldowns, memory pressure, self-check, staleness) and slot cap.
        if !is_worker_dispatch_healthy(&worker, "L1", now, self.policy.worker_stale_seconds)
            || (participant_shared_drafts
                && !is_worker_dispatch_healthy(
                    &worker,
                    "L1_MATHLIB",
                    now,
                    self.policy.worker_stale_seconds,
                ))
            || worker.active_jobs >= worker.max_concurrency
        {
            return Ok(None);
        }

        let claimed = self
            .repo
            .claim_verification_job(&req)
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

    /// Revalidate the admission/trust scope captured when a verification job
    /// was claimed before allowing a lease renewal or writeback.
    async fn validate_verification_lease_scope(
        &self,
        caller: &WorkerCaller,
        worker: &WorkerControlRecord,
        job: &pm_data::VerificationJobContext,
        now: f64,
    ) -> Result<(), DomainError> {
        if job.trust_tier == "AUTHORITATIVE"
            && !(worker.trusted && (caller.trusted_verifier || caller.is_admin()))
        {
            return Err(DomainError::Forbidden(
                "authoritative verification lease requires a trusted worker and caller".into(),
            ));
        }
        let Some(token_hash) = job
            .worker_admission
            .as_deref()
            .filter(|hash| !hash.is_empty())
        else {
            return Ok(());
        };
        let grant = self
            .repo
            .get_active_admission(token_hash, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::Forbidden("verification admission expired or unknown".into())
            })?;
        if grant.worker_id != worker.worker_id
            || job.worker_id.as_deref() != Some(worker.worker_id.as_str())
            || job.worker_member_id.as_deref() != Some(grant.member_id.as_str())
            || worker.member_id.as_deref() != Some(grant.member_id.as_str())
            || job
                .baseline_id
                .as_deref()
                .is_some_and(|baseline| baseline != grant.baseline_id)
            || !admission_tier_allows_job(&grant.tier, &job.required_profile, &job.kind)
        {
            return Err(DomainError::Forbidden(
                "verification admission does not match the claimed job".into(),
            ));
        }
        Ok(())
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
        let job = self
            .repo
            .get_verification_job_context(job_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::Conflict("stale or mismatched verification job lease".into())
            })?;
        if job.status != "CLAIMED" || job.worker_id.as_deref() != Some(worker.worker_id.as_str()) {
            return Err(DomainError::Conflict(
                "stale or mismatched verification job lease".into(),
            ));
        }
        self.validate_verification_lease_scope(caller, &worker, &job, now)
            .await?;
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
        if job.status != "CLAIMED" || job.worker_id.as_deref() != Some(worker.worker_id.as_str()) {
            return Err(DomainError::Conflict(
                "stale or mismatched verification job lease".into(),
            ));
        }
        self.validate_verification_lease_scope(caller, &worker, &job, now)
            .await?;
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

        self.repo
            .complete_verification_job(&CompleteVerificationJobRequest {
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
            })
            .await
            .map_err(DataError::into_domain)?;

        let worker_id_for_log = worker.worker_id.clone();
        let prev_cooldown_level = worker.cooldown_level;

        let updated_worker = self
            .repo
            .record_worker_outcome_atomic(
                &RecordWorkerOutcome {
                    worker_id: worker.worker_id.clone(),
                    now,
                    ok: classified.effective_ok,
                    execution_class: classified.execution_class,
                    duration_ms: input.report.duration_ms,
                    auto_cooldown_until: None,
                    auto_cooldown_reason: None,
                    auto_cooldown_level: None,
                    health_event: None,
                },
                &self.policy,
            )
            .await
            .unwrap_or_else(|error| {
                // Job and attempt are already committed. Never reject a durable completion.
                tracing::warn!(worker_id=%worker_id_for_log, %error, "worker health update failed after completion");
                worker
            });

        let auto_cd_triggered = classified.execution_class == Some(ExecutionClass::EnvFault)
            && updated_worker.cooldown_level > prev_cooldown_level
            && updated_worker.cooldown_until.is_some_and(|u| u > now);
        let auto_cd_level = auto_cd_triggered.then_some(updated_worker.cooldown_level);
        let auto_cd_reason = auto_cd_triggered
            .then(|| updated_worker.cooldown_reason.clone())
            .flatten();

        if auto_cd_triggered {
            tracing::warn!(
                worker_id = %worker_id_for_log,
                cooldown_until = updated_worker.cooldown_until.unwrap_or(now),
                cooldown_level = updated_worker.cooldown_level,
                reason = %auto_cd_reason.as_deref().unwrap_or("ENV_FAULT_STREAK"),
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
                .worker_id(Some(worker_id_for_log.as_str()))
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

    /// Claim the next certificate job using an active `heavy` admission grant.
    pub async fn claim_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimCertificateInput,
        now: f64,
    ) -> Result<Option<ClaimedCertificateJob>, DomainError> {
        let started = Instant::now();
        authorize_verifier(caller)?;
        validate_worker_identity(&input.worker_id, &self.backend)?;
        let ttl = validate_lease_ttl(
            input
                .lease_ttl_seconds
                .unwrap_or(self.policy.certificate_lease_ttl),
        )?;

        let worker = self
            .repo
            .get_worker(&input.worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {} is not registered", input.worker_id))
            })?;
        check_worker_ownership(caller, &worker)?;
        if !selfcheck::instance_can_claim(&worker, input.instance_id.as_deref())? {
            self.repo
                .check_claim_instance(&input.worker_id, input.instance_id.as_deref())
                .await
                .map_err(DataError::into_domain)?;
            return Ok(None);
        }

        let token_hash = input.admission_token_hash.as_deref().ok_or_else(|| {
            DomainError::Forbidden("certificate claims require heavy admission".into())
        })?;
        let grant = self
            .repo
            .get_active_admission(token_hash, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::Forbidden("certificate admission expired or unknown".into())
            })?;
        let requested_baseline = input.baseline_id.trim();
        if grant.tier != "heavy"
            || grant.worker_id != worker.worker_id
            || worker.member_id.as_deref() != Some(grant.member_id.as_str())
            || caller.member_id.as_deref() != Some(grant.member_id.as_str())
            || (!requested_baseline.is_empty() && grant.baseline_id != requested_baseline)
        {
            return Err(DomainError::Forbidden(
                "heavy admission grant does not match worker, member or baseline".into(),
            ));
        }

        if !is_worker_dispatch_healthy(
            &worker,
            "CERTIFICATE",
            now,
            self.policy.worker_stale_seconds,
        ) || worker.active_jobs >= worker.max_concurrency
        {
            return Ok(None);
        }

        let admission_empty = input
            .admission_token_hash
            .as_deref()
            .is_none_or(str::is_empty);
        let claimed = self
            .repo
            .claim_certificate_job(&ClaimCertificateJobRequest {
                instance_id: input.instance_id.clone(),
                worker_id: worker.worker_id,
                worker_member_id: grant.member_id,
                worker_admission: token_hash.to_string(),
                baseline_id: grant.baseline_id,
                image: input.image.clone(),
                lease_ttl_seconds: ttl,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            if let Some(ref cert) = claimed {
                let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.claim.host")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .worker_id(Some(cert.worker_id.as_str()))
                    .task_id(Some(cert.task_id.as_str()))
                    .lease_epoch(Some(cert.lease_epoch))
                    .transition(Some("QUEUED"), Some("RUNNING"))
                    .anomaly_if(admission_empty, "empty_cert_admission")
                    .detail_kv("queue", json!("certificate"))
                    .detail_kv(
                        "trusted",
                        json!(caller.trusted_verifier || caller.is_admin()),
                    )
                    .detail_kv("baseline_id", json!(cert.baseline_id))
                    .detail_kv("merge_version", json!(cert.merge_version));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
        }
        Ok(claimed)
    }

    pub async fn heartbeat_certificate_job(
        &self,
        caller: &WorkerCaller,
        input: &HeartbeatCertificateInput,
        now: f64,
    ) -> Result<f64, DomainError> {
        let started = Instant::now();
        self.authorize_certificate_lease(
            caller,
            &input.worker_id,
            &input.admission_token_hash,
            now,
        )
        .await?;
        let ttl = validate_lease_ttl(
            input
                .lease_ttl_seconds
                .unwrap_or(self.policy.certificate_lease_ttl),
        )?;
        self.repo
            .heartbeat_certificate_job(&HeartbeatCertificateJobRequest {
                task_id: input.task_id.clone(),
                worker_id: input.worker_id.clone(),
                lease_epoch: input.lease_epoch,
                merge_version: input.merge_version,
                admission_token_hash: input.admission_token_hash.clone(),
                lease_ttl_seconds: ttl,
                now: now + started.elapsed().as_secs_f64(),
            })
            .await
            .map_err(DataError::into_domain)
    }

    async fn authorize_certificate_lease(
        &self,
        caller: &WorkerCaller,
        worker_id: &str,
        admission_token_hash: &str,
        now: f64,
    ) -> Result<(), DomainError> {
        authorize_verifier(caller)?;
        validate_worker_identity(worker_id, &self.backend)?;
        let worker = self
            .repo
            .get_worker(worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {worker_id} is not registered"))
            })?;
        check_worker_ownership(caller, &worker)?;
        let grant = self
            .repo
            .get_active_admission(admission_token_hash, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::Forbidden("certificate admission expired or unknown".into())
            })?;
        if grant.tier != "heavy"
            || grant.worker_id != worker.worker_id
            || worker.member_id.as_deref() != Some(grant.member_id.as_str())
            || caller.member_id.as_deref() != Some(grant.member_id.as_str())
        {
            return Err(DomainError::Forbidden(
                "heavy admission grant does not match worker".into(),
            ));
        }
        Ok(())
    }

    pub async fn complete_certificate_job(
        &self,
        caller: &WorkerCaller,
        mut req: CompleteCertificateJobRequest,
    ) -> Result<(), DomainError> {
        let started = Instant::now();
        self.authorize_certificate_lease(
            caller,
            &req.worker_id,
            &req.admission_token_hash,
            req.now,
        )
        .await?;
        req.now += started.elapsed().as_secs_f64();
        self.repo
            .complete_certificate_job(&req)
            .await
            .map_err(DataError::into_domain)?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ready = matches!(&req.outcome, CertificateJobOutcome::Ready(_));
            let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.complete.host")
                .outcome(if ready {
                    CheckpointOutcome::Ok
                } else {
                    CheckpointOutcome::Error
                })
                .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                .worker_id(Some(req.worker_id.as_str()))
                .task_id(Some(req.task_id.as_str()))
                .lease_epoch(Some(req.lease_epoch))
                .transition(
                    Some("RUNNING"),
                    Some(if ready { "READY" } else { "FAILED" }),
                )
                .detail_kv("queue", json!("certificate"))
                .detail_kv("ok", json!(ready))
                .detail_kv("artifact_present", json!(ready));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        Ok(())
    }

    /// Claim the next module build job; strictly restricted to trusted builders.
    pub async fn claim_module_build_job(
        &self,
        caller: &WorkerCaller,
        input: &ClaimBuildInput,
        now: f64,
    ) -> Result<Option<ClaimedModuleBuildJob>, DomainError> {
        let started = Instant::now();
        authorize_verifier(caller)?;
        validate_worker_identity(&input.worker_id, &input.backend)?;
        if !(caller.trusted_verifier || caller.is_admin()) {
            return Err(DomainError::Forbidden(
                "trusted module builder required".into(),
            ));
        }
        let ttl = validate_lease_ttl(
            input
                .lease_ttl_seconds
                .unwrap_or(self.policy.build_lease_ttl),
        )?;

        let worker = self
            .repo
            .get_worker(&input.worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {} is not registered", input.worker_id))
            })?;
        check_worker_ownership(caller, &worker)?;
        if !selfcheck::instance_can_claim(&worker, input.instance_id.as_deref())? {
            self.repo
                .check_claim_instance(&input.worker_id, input.instance_id.as_deref())
                .await
                .map_err(DataError::into_domain)?;
            return Ok(None);
        }

        if !is_worker_dispatch_healthy(&worker, "L1", now, self.policy.worker_stale_seconds)
            || worker.active_jobs >= worker.max_concurrency
        {
            return Ok(None);
        }

        let claimed = self
            .repo
            .claim_module_build_job(&ClaimModuleBuildJobRequest {
                instance_id: input.instance_id.clone(),
                worker_id: worker.worker_id,
                backend: input.backend.clone(),
                baseline_id: input.baseline_id.clone(),
                lease_ttl_seconds: ttl,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            if let Some(ref build) = claimed {
                let ev = CheckpointEvent::new("service", "verifier_queue", "vjob.claim.host")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .worker_id(Some(build.worker_id.as_str()))
                    .job_id(Some(build.build_key.as_str()))
                    .lease_epoch(Some(build.lease_epoch))
                    .transition(Some("QUEUED"), Some("RUNNING"))
                    .detail_kv("queue", json!("module_build"))
                    .detail_kv("module", json!(build.module))
                    .detail_kv("baseline_id", json!(build.baseline_id));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
        }
        Ok(claimed)
    }

    pub async fn heartbeat_module_build_job(
        &self,
        caller: &WorkerCaller,
        build_key: &str,
        worker_id: &str,
        lease_epoch: i32,
        lease_ttl_seconds: Option<f64>,
        now: f64,
    ) -> Result<f64, DomainError> {
        authorize_verifier(caller)?;
        validate_worker_identity(worker_id, &self.backend)?;
        if !(caller.trusted_verifier || caller.is_admin()) {
            return Err(DomainError::Forbidden(
                "trusted module builder required".into(),
            ));
        }
        let ttl = validate_lease_ttl(lease_ttl_seconds.unwrap_or(self.policy.build_lease_ttl))?;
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
            .heartbeat_module_build_job(&HeartbeatJobRequest {
                job_id: build_key.to_string(),
                worker_id: worker_id.to_string(),
                lease_epoch,
                lease_ttl_seconds: ttl,
                now,
            })
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn complete_module_build_job(
        &self,
        caller: &WorkerCaller,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DomainError> {
        authorize_verifier(caller)?;
        validate_worker_identity(&req.worker_id, &self.backend)?;
        if !(caller.trusted_verifier || caller.is_admin()) {
            return Err(DomainError::Forbidden(
                "trusted module builder required".into(),
            ));
        }
        let worker = self
            .repo
            .get_worker(&req.worker_id, req.now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("worker {} is not registered", req.worker_id))
            })?;
        check_worker_ownership(caller, &worker)?;
        self.repo
            .complete_module_build_job(req)
            .await
            .map_err(DataError::into_domain)
    }

    /// Admin-only manual worker/member cooldown set or release.
    pub async fn set_worker_cooldown(
        &self,
        caller: &WorkerCaller,
        input: &SetWorkerCooldownInput,
        now: f64,
    ) -> Result<WorkerHealthEventRecord, DomainError> {
        authorize_admin(caller)?;
        validate_worker_identity(&input.worker_id, &self.backend)?;
        let reason = validate_cooldown_params(input.duration_seconds, &input.reason)?;

        let worker = self
            .repo
            .get_worker(&input.worker_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(input.worker_id.clone()))?;

        if input.scope == CooldownScope::Member && worker.member_id.is_none() {
            return Err(DomainError::BadRequest(
                "member cooldown requires a member-scoped worker".into(),
            ));
        }

        let until = input.duration_seconds.map(|secs| now + secs as f64);
        let event_name = if until.is_some() {
            "MANUAL_COOLDOWN"
        } else {
            "MANUAL_RELEASE"
        };
        let previous_until = match input.scope {
            CooldownScope::Worker => worker.cooldown_until,
            CooldownScope::Member => worker.member_cooldown_until,
        };
        let actor = caller.member_id.clone().unwrap_or_else(|| "host".into());
        let payload = json!({
            "worker_id": worker.worker_id,
            "at": now,
            "event": event_name,
            "reason": reason,
            "actor": actor,
            "scope": input.scope.as_str(),
            "member_id": worker.member_id,
            "cooldown_until": until,
            "previous_cooldown_until": previous_until,
        });

        let recorded = self
            .repo
            .apply_cooldown(&ApplyCooldownCommand {
                worker_id: worker.worker_id.clone(),
                member_id: worker.member_id,
                scope: input.scope,
                until,
                reason,
                now,
                event: NewHealthEvent {
                    worker_id: worker.worker_id,
                    at: now,
                    event: event_name.into(),
                    payload_json: payload.to_string(),
                },
            })
            .await
            .map_err(DataError::into_domain)?;
        tracing::info!(
            worker_id = %recorded.worker_id,
            event = %recorded.event,
            event_id = recorded.id,
            "verifier cooldown transition recorded"
        );
        Ok(recorded)
    }

    /// Admin-only audit feed of verifier health & cooldown transitions.
    pub async fn list_health_events(
        &self,
        caller: &WorkerCaller,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<WorkerHealthEventRecord>, DomainError> {
        authorize_admin(caller)?;
        if after_id.is_some_and(|id| id < 0) {
            return Err(DomainError::BadRequest(
                "after must be a nonnegative event ID".into(),
            ));
        }
        let clamped_limit = limit.clamp(1, 100);
        self.repo
            .list_health_events(after_id, clamped_limit)
            .await
            .map_err(DataError::into_domain)
    }

    /// Single-active background lease & queue reclaimer entrypoint.
    pub async fn reclaim_expired(&self, now: f64) -> Result<ReclaimReport, DomainError> {
        self.repo
            .reclaim_if_leader(now)
            .await
            .map_err(DataError::into_domain)
    }

    /// Aggregated fleet metrics snapshot for `/metrics` exposition.
    pub async fn pool_metrics(&self, now: f64) -> Result<VerifierPoolMetrics, DomainError> {
        let workers = self
            .repo
            .list_workers(Some(&self.backend), now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(aggregate_pool_metrics(
            &workers,
            now,
            self.policy.worker_stale_seconds,
        ))
    }
}

impl<R: MetricsRepository + VerifierWorkerRepository> VerifierService<R> {
    /// Renders Prometheus text exposition combining durable database metrics,
    /// live verifier pool gauges, and optional host runtime telemetry.
    pub async fn render_prometheus_metrics(
        &self,
        runtime: Option<&HostRuntimeMetrics>,
        now: f64,
    ) -> Result<String, DomainError> {
        let db = self
            .repo
            .metrics_snapshot()
            .await
            .map_err(DataError::into_domain)?;
        let workers = self
            .repo
            .list_workers(Some(&self.backend), now)
            .await
            .map_err(DataError::into_domain)?;
        let pool = aggregate_pool_metrics(&workers, now, self.policy.worker_stale_seconds);
        Ok(render_prometheus_metrics(&db, Some(&pool), runtime))
    }
}
