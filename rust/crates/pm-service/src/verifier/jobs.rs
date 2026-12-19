use super::health::is_worker_dispatch_healthy;
use super::selfcheck;
use super::validation::{validate_lease_ttl, validate_worker_identity, MAX_WORKER_CONCURRENCY};
use super::{authorize_verifier, check_worker_ownership, VerifierService};
use pm_data::{DataError, LeaseReclaimer, VerifierQueueRepository, VerifierWorkerRepository};
use pm_domain::{
    CertificateJobOutcome, CheckpointEvent, CheckpointOutcome, ClaimBuildInput,
    ClaimCertificateInput, ClaimCertificateJobRequest, ClaimModuleBuildJobRequest,
    ClaimedCertificateJob, ClaimedModuleBuildJob, CompleteCertificateJobRequest,
    CompleteModuleBuildJobRequest, DomainError, HeartbeatCertificateInput,
    HeartbeatCertificateJobRequest, HeartbeatJobRequest, WorkerCaller, CHECKPOINT_TARGET,
};
use serde_json::json;
use std::time::Instant;

impl<R: VerifierQueueRepository + VerifierWorkerRepository + LeaseReclaimer> VerifierService<R> {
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
        ) || worker.active_jobs >= worker.max_concurrency.min(MAX_WORKER_CONCURRENCY)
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
            || worker.active_jobs >= worker.max_concurrency.min(MAX_WORKER_CONCURRENCY)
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
}
