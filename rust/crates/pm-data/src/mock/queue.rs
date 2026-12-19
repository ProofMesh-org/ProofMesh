//! In-memory `MockQueueRepo` implementing Phase 2 `VerifierQueueRepository`
//! and `LeaseReclaimer` for zero-database unit tests in `pm-service`.

use crate::{DataError, LeaseReclaimer, VerifierQueueRepository};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct MockVerificationJob {
    pub job_id: String,
    pub kind: String,
    pub backend: String,
    pub job_class: String,
    pub memory_tier: String,
    pub source: String,
    pub expected_signature: Option<String>,
    pub allow_sorry: bool,
    pub target_module: Option<String>,
    pub allowed_imports: Vec<String>,
    pub required_imports: Vec<String>,
    pub required_modules: Vec<String>,
    pub overlay_modules: Vec<String>,
    pub overlay_profile: Option<String>,
    pub audit_target: Option<String>,
    pub task_id: Option<String>,
    pub node_id: Option<String>,
    pub status: String,
    pub worker_id: Option<String>,
    pub worker_member_id: Option<String>,
    pub worker_admission: Option<String>,
    pub baseline_id: Option<String>,
    pub required_profile: String,
    pub claim_id: Option<String>,
    pub lease_epoch: i32,
    pub lease_expires_at: Option<f64>,
    pub attempts: i32,
    pub max_attempts: i32,
    pub required_replicas: i32,
    pub replicas: Vec<String>,
    pub replica_members: Vec<String>,
    pub replica_digests: Vec<String>,
    pub quorum_conflict: bool,
    pub priority: i32,
    pub trust_tier: String,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub preferred_member_id: Option<String>,
    pub affinity_until: Option<f64>,
    pub seq: i64,
    pub result_json: Option<String>,
}

impl Default for MockVerificationJob {
    fn default() -> Self {
        Self {
            job_id: String::new(),
            kind: "L1".into(),
            backend: "lean".into(),
            job_class: "SHORT".into(),
            memory_tier: "8g".into(),
            source: String::new(),
            expected_signature: None,
            allow_sorry: false,
            target_module: None,
            allowed_imports: Vec::new(),
            required_imports: Vec::new(),
            required_modules: Vec::new(),
            overlay_modules: Vec::new(),
            overlay_profile: None,
            audit_target: None,
            task_id: None,
            node_id: None,
            status: "QUEUED".into(),
            worker_id: None,
            worker_member_id: None,
            worker_admission: None,
            baseline_id: None,
            required_profile: "basic".into(),
            claim_id: None,
            lease_epoch: 0,
            lease_expires_at: None,
            attempts: 0,
            max_attempts: 3,
            required_replicas: 1,
            replicas: Vec::new(),
            replica_members: Vec::new(),
            replica_digests: Vec::new(),
            quorum_conflict: false,
            priority: 0,
            trust_tier: "AUTHORITATIVE".into(),
            created_at: 0.0,
            expires_at: None,
            preferred_member_id: None,
            affinity_until: None,
            seq: 0,
            result_json: None,
        }
    }
}

fn claimed_from_mock(job: &MockVerificationJob) -> ClaimedVerificationJob {
    ClaimedVerificationJob {
        job_id: job.job_id.clone(),
        kind: job.kind.clone(),
        backend: job.backend.clone(),
        job_class: job.job_class.clone(),
        memory_tier: job.memory_tier.clone(),
        source: job.source.clone(),
        expected_signature: job.expected_signature.clone(),
        allow_sorry: job.allow_sorry,
        target_module: job.target_module.clone(),
        allowed_imports: job.allowed_imports.clone(),
        required_imports: job.required_imports.clone(),
        required_modules: job.required_modules.clone(),
        overlay_modules: job.overlay_modules.clone(),
        overlay_profile: job.overlay_profile.clone(),
        audit_target: job.audit_target.clone(),
        task_id: job.task_id.clone(),
        node_id: job.node_id.clone(),
        worker_id: job.worker_id.clone().unwrap_or_default(),
        lease_epoch: job.lease_epoch,
        lease_expires_at: job.lease_expires_at.unwrap_or_default(),
        attempts: job.attempts,
        max_attempts: job.max_attempts,
        priority: job.priority,
        trust_tier: job.trust_tier.clone(),
    }
}

#[derive(Debug, Clone)]
pub struct MockCertificateJob {
    pub task_id: String,
    pub merge_version: i32,
    pub source_sha256: String,
    pub source: String,
    pub module: String,
    pub statement: String,
    pub allowed_imports: Vec<String>,
    pub overlay_modules: Vec<String>,
    pub required_imports: Vec<String>,
    pub overlay_profile: Option<String>,
    pub required_profile: Option<String>,
    pub required_modules: Vec<String>,
    pub baseline_id: String,
    pub baseline_json: String,
    pub status: String,
    pub created_at: f64,
    pub worker_id: Option<String>,
    pub worker_admission: Option<String>,
    pub lease_epoch: i32,
    pub attempts: i32,
    pub lease_expires_at: Option<f64>,
    pub diagnostic: Option<String>,
    pub artifact: Option<pm_domain::CertificateArtifact>,
}

impl Default for MockCertificateJob {
    fn default() -> Self {
        Self {
            task_id: String::new(),
            merge_version: 1,
            source_sha256: String::new(),
            source: String::new(),
            module: String::new(),
            statement: String::new(),
            allowed_imports: Vec::new(),
            overlay_modules: Vec::new(),
            required_imports: Vec::new(),
            overlay_profile: None,
            required_profile: None,
            required_modules: Vec::new(),
            baseline_id: String::new(),
            baseline_json: "{}".into(),
            status: "QUEUED".into(),
            created_at: 0.0,
            worker_id: None,
            worker_admission: None,
            lease_epoch: 0,
            attempts: 0,
            lease_expires_at: None,
            diagnostic: None,
            artifact: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockModuleBuildJob {
    pub build_key: String,
    pub module: String,
    pub backend: String,
    pub status: String,
    pub assigned_worker: Option<String>,
    pub baseline_id: Option<String>,
    pub image: Option<String>,
    pub inventory_field: Option<String>,
    pub worker_id: Option<String>,
    pub lease_epoch: i32,
    pub lease_expires_at: Option<f64>,
    pub attempts: i32,
    pub created_at: f64,
    pub updated_at: f64,
    pub diagnostic: String,
    pub seq: i64,
}

impl Default for MockModuleBuildJob {
    fn default() -> Self {
        Self {
            build_key: String::new(),
            module: String::new(),
            backend: "lean".into(),
            status: "QUEUED".into(),
            assigned_worker: None,
            baseline_id: None,
            image: None,
            inventory_field: None,
            worker_id: None,
            lease_epoch: 0,
            lease_expires_at: None,
            attempts: 0,
            created_at: 0.0,
            updated_at: 0.0,
            diagnostic: String::new(),
            seq: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockWorkerSlot {
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub last_heartbeat_at: f64,
}

#[derive(Debug, Clone)]
pub struct MockWorkerProfile {
    pub backend: String,
    pub capabilities_json: String,
}

#[derive(Debug, Clone)]
pub struct MockNodeLease {
    pub node_id: String,
    pub status: String,
    pub lease_expires_at: Option<f64>,
}

#[derive(Default)]
pub struct MockQueueState {
    pub verification_jobs: Vec<MockVerificationJob>,
    pub certificate_jobs: Vec<MockCertificateJob>,
    pub module_build_jobs: Vec<MockModuleBuildJob>,
    pub workers: BTreeMap<String, MockWorkerSlot>,
    pub worker_profiles: BTreeMap<String, MockWorkerProfile>,
    pub nodes: Vec<MockNodeLease>,
    pub leader_lock_held_by_other: bool,
    pub emitted_events: Vec<String>,
    fault: Option<DataError>,
}

impl MockQueueState {
    fn has_worker_capacity(&self, worker_id: &str, now: f64) -> bool {
        let Some(worker) = self.workers.get(worker_id) else {
            // Standalone queue fixtures can omit the worker registry.
            return true;
        };
        let live = |owner: Option<&str>, status: &str, expires: Option<f64>| {
            owner == Some(worker_id) && status == "CLAIMED" && expires.is_some_and(|t| t > now)
        };
        let leased = self
            .verification_jobs
            .iter()
            .filter(|j| live(j.worker_id.as_deref(), &j.status, j.lease_expires_at))
            .count()
            + self
                .certificate_jobs
                .iter()
                .filter(|j| live(j.worker_id.as_deref(), &j.status, j.lease_expires_at))
                .count()
            + self
                .module_build_jobs
                .iter()
                .filter(|j| live(j.worker_id.as_deref(), &j.status, j.lease_expires_at))
                .count();
        worker.active_jobs < worker.max_concurrency && leased < worker.max_concurrency as usize
    }

    fn inc_worker_slot(&mut self, worker_id: &str) {
        if let Some(worker) = self.workers.get_mut(worker_id) {
            worker.active_jobs = (worker.active_jobs + 1).min(worker.max_concurrency);
        }
    }

    fn dec_worker_slot(&mut self, worker_id: Option<&str>) {
        if let Some(id) = worker_id {
            if let Some(worker) = self.workers.get_mut(id) {
                worker.active_jobs = (worker.active_jobs - 1).max(0);
            }
        }
    }

    fn worker_supports_imports(
        &self,
        worker_id: &str,
        backend: &str,
        kind: &str,
        required_imports: &[String],
        certificate: bool,
    ) -> bool {
        if required_imports.is_empty() {
            return true;
        }
        let Some(profile) = self.worker_profiles.get(worker_id) else {
            return false;
        };
        let Ok(caps) = serde_json::from_str::<serde_json::Value>(&profile.capabilities_json) else {
            return false;
        };
        let mock_static = caps
            .get("mock_static_imports")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if certificate {
            if profile.backend == "mock" && mock_static {
                return true;
            }
        } else if kind != "L2" && backend == "mock" && profile.backend == "mock" && mock_static {
            return true;
        }
        let separate_cert = certificate
            && caps
                .get("certificate_modules")
                .is_some_and(serde_json::Value::is_array);
        let (names_key, builds_key) = if separate_cert {
            ("certificate_modules", "certificate_module_builds")
        } else if !certificate && kind == "L2" {
            ("l2_modules", "l2_module_builds")
        } else {
            ("modules", "module_builds")
        };
        required_imports.iter().all(|needed| {
            let key = if needed.contains('@') {
                builds_key
            } else {
                names_key
            };
            caps.get(key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item.as_str() == Some(needed.as_str()))
                })
        })
    }
}

#[derive(Clone, Default)]
pub struct MockQueueRepo {
    state: Arc<Mutex<MockQueueState>>,
}

impl MockQueueRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed(&self, edit: impl FnOnce(&mut MockQueueState)) {
        edit(&mut self.state.lock().expect("mock queue lock poisoned"));
    }

    pub fn fail_next(&self, error: DataError) {
        self.seed(|s| s.fault = Some(error));
    }

    pub fn active_jobs(&self, worker_id: &str) -> Option<i32> {
        let state = self.state.lock().expect("mock queue lock poisoned");
        state.workers.get(worker_id).map(|w| w.active_jobs)
    }

    pub fn emitted_events(&self) -> Vec<String> {
        let state = self.state.lock().expect("mock queue lock poisoned");
        state.emitted_events.clone()
    }

    fn with_state<T>(
        &self,
        f: impl FnOnce(&mut MockQueueState) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| DataError::Unavailable("mock queue lock poisoned".into()))?;
        if let Some(err) = state.fault.take() {
            return Err(err);
        }
        f(&mut state)
    }
}

fn stale_lease(kind: &str) -> DataError {
    DataError::Conflict(format!("stale or mismatched {kind} lease"))
}

#[async_trait]
impl VerifierQueueRepository for MockQueueRepo {
    async fn claim_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        self.with_state(|s| {
            if !s.has_worker_capacity(&req.worker_id, req.now) {
                return Ok(None);
            }
            let voter_id = req
                .worker_member_id
                .as_deref()
                .filter(|member| !member.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("worker:{}", req.worker_id));
            let candidate_idx = s
                .verification_jobs
                .iter()
                .enumerate()
                .filter(|(_, j)| {
                    j.status == "QUEUED"
                        && j.backend == req.backend
                        && (!req.drafts_only || j.trust_tier == "DRAFT")
                        // This repository has no task visibility data for cross-member claims.
                        && (!(req.only_own || req.participant_shared_drafts)
                            || (j.trust_tier == "DRAFT"
                                && req.worker_member_id.is_some()
                                && j.preferred_member_id == req.worker_member_id))
                        && (req.kinds.is_empty() || req.kinds.contains(&j.kind))
                        && (req.job_classes.is_empty() || req.job_classes.contains(&j.job_class))
                        && (req.memory_tiers.is_empty()
                            || req.memory_tiers.contains(&j.memory_tier))
                        && (req.worker_baseline_id.as_deref().is_none_or(|baseline| {
                            j.baseline_id
                                .as_deref()
                                .is_none_or(|job_baseline| job_baseline == baseline)
                        }))
                        && (req.worker_admission_tier.as_deref() != Some("basic")
                            || (j.required_profile != "heavy" && j.kind != "L2"))
                        && !j.expires_at.is_some_and(|exp| exp <= req.now)
                        && (!j.affinity_until.is_some_and(|until| until > req.now)
                            || j.preferred_member_id == req.worker_member_id)
                        && (j.required_replicas <= 1 || !j.replica_members.contains(&voter_id))
                        && s.worker_supports_imports(
                            &req.worker_id,
                            &j.backend,
                            &j.kind,
                            &j.required_imports,
                            false,
                        )
                })
                .min_by(|(_, a), (_, b)| {
                    b.priority
                        .cmp(&a.priority)
                        .then_with(|| a.created_at.total_cmp(&b.created_at))
                        .then_with(|| a.seq.cmp(&b.seq))
                })
                .map(|(idx, _)| idx);

            let Some(idx) = candidate_idx else {
                return Ok(None);
            };
            let job = &mut s.verification_jobs[idx];
            job.status = "CLAIMED".into();
            job.worker_id = Some(req.worker_id.clone());
            job.worker_member_id = req.worker_member_id.clone();
            job.worker_admission = req.worker_admission.clone();
            job.claim_id = req.claim_id.clone();
            job.attempts += 1;
            job.lease_epoch += 1;
            job.lease_expires_at = Some(req.now + req.lease_ttl_seconds);
            let claimed = ClaimedVerificationJob {
                job_id: job.job_id.clone(),
                kind: job.kind.clone(),
                backend: job.backend.clone(),
                job_class: job.job_class.clone(),
                memory_tier: job.memory_tier.clone(),
                source: job.source.clone(),
                expected_signature: job.expected_signature.clone(),
                allow_sorry: job.allow_sorry,
                target_module: job.target_module.clone(),
                allowed_imports: job.allowed_imports.clone(),
                required_imports: job.required_imports.clone(),
                required_modules: job.required_modules.clone(),
                overlay_modules: job.overlay_modules.clone(),
                overlay_profile: job.overlay_profile.clone(),
                audit_target: job.audit_target.clone(),
                task_id: job.task_id.clone(),
                node_id: job.node_id.clone(),
                worker_id: req.worker_id.clone(),
                lease_epoch: job.lease_epoch,
                lease_expires_at: req.now + req.lease_ttl_seconds,
                attempts: job.attempts,
                max_attempts: job.max_attempts,
                priority: job.priority,
                trust_tier: job.trust_tier.clone(),
            };
            let event = format!("verification_claimed:{}", claimed.job_id);
            s.inc_worker_slot(&req.worker_id);
            s.emitted_events.push(event);
            Ok(Some(claimed))
        })
    }

    async fn find_claimed_verification_job(
        &self,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        let Some(claim_id) = req.claim_id.as_deref().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        self.with_state(|s| {
            Ok(s.verification_jobs
                .iter()
                .find(|job| {
                    job.status == "CLAIMED"
                        && job.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && job.claim_id.as_deref() == Some(claim_id)
                        && job.lease_expires_at.is_some_and(|exp| exp > req.now)
                })
                .map(claimed_from_mock))
        })
    }

    async fn heartbeat_verification_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        self.with_state(|s| {
            let job = s
                .verification_jobs
                .iter_mut()
                .find(|j| {
                    j.job_id == req.job_id
                        && j.status == "CLAIMED"
                        && j.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && j.lease_epoch == req.lease_epoch
                        && j.lease_expires_at.is_some_and(|exp| exp > req.now)
                })
                .ok_or_else(|| stale_lease("verification job"))?;
            let next_expiry = req.now + req.lease_ttl_seconds;
            job.lease_expires_at = Some(next_expiry);
            Ok(next_expiry)
        })
    }

    async fn complete_verification_job(
        &self,
        req: &CompleteVerificationJobRequest,
    ) -> Result<(), DataError> {
        self.with_state(|s| {
            let idx = s
                .verification_jobs
                .iter()
                .position(|j| {
                    j.job_id == req.job_id
                        && j.status == "CLAIMED"
                        && j.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && j.lease_epoch == req.lease_epoch
                        && j.lease_expires_at.is_some_and(|exp| exp > req.now)
                })
                .ok_or_else(|| stale_lease("verification job"))?;
            let old_worker = s.verification_jobs[idx].worker_id.clone();
            let job = &mut s.verification_jobs[idx];
            if job.required_replicas > 1
                && matches!(
                    req.terminal_status,
                    VerificationTerminalStatus::Done | VerificationTerminalStatus::Failed
                )
            {
                let voter = job
                    .worker_member_id
                    .clone()
                    .filter(|member| !member.is_empty())
                    .unwrap_or_else(|| format!("worker:{}", req.worker_id));
                let mut receipts = job
                    .replicas
                    .iter()
                    .map(|raw| crate::quorum::receipt(Some(raw)))
                    .collect::<Result<Vec<_>, _>>()?;
                if req.counts_toward_job_outcome == Some(true)
                    && !job.replica_members.contains(&voter)
                {
                    let receipt = crate::quorum::receipt(req.result_json.as_deref())?;
                    job.replica_members.push(voter);
                    job.replicas.push(receipt.to_string());
                    receipts.push(receipt);
                    if let Some(digest) = &req.completion_digest {
                        job.replica_digests.push(digest.clone());
                    }
                }
                let quorum_reached = receipts.len() >= job.required_replicas as usize;
                let matching = quorum_reached && crate::quorum::agree(&receipts);
                let conflict = quorum_reached && !matching;
                if conflict {
                    job.status = "FAILED".into();
                    job.quorum_conflict = true;
                    job.source.clear();
                    job.result_json = Some("{\"quorum_conflict\":true}".into());
                } else if matching {
                    job.status = match req.terminal_status {
                        VerificationTerminalStatus::Done => "DONE".into(),
                        VerificationTerminalStatus::Failed => "FAILED".into(),
                        VerificationTerminalStatus::Requeue => unreachable!(),
                    };
                    job.source.clear();
                    job.result_json = req.result_json.clone();
                } else {
                    let retries_used = job
                        .attempts
                        .saturating_sub(job.replica_members.len() as i32);
                    job.status = if retries_used >= job.max_attempts {
                        job.source.clear();
                        "EXPIRED".into()
                    } else {
                        "QUEUED".into()
                    };
                }
                if job.status == "QUEUED" || job.status == "EXPIRED" {
                    job.worker_id = None;
                    job.worker_member_id = None;
                    job.lease_expires_at = None;
                }
                s.dec_worker_slot(old_worker.as_deref());
                s.emitted_events
                    .push(format!("verification_completed:{}", req.job_id));
                return Ok(());
            }
            match req.terminal_status {
                VerificationTerminalStatus::Requeue => {
                    job.status = "QUEUED".into();
                    job.worker_id = None;
                    job.worker_member_id = None;
                    job.lease_expires_at = None;
                }
                VerificationTerminalStatus::Done => {
                    job.status = "DONE".into();
                    job.source.clear();
                    job.result_json = req.result_json.clone();
                }
                VerificationTerminalStatus::Failed => {
                    job.status = "FAILED".into();
                    job.source.clear();
                    job.result_json = req.result_json.clone();
                }
            }
            // Mirrors PG `release_verifier_slot` trigger semantics.
            s.dec_worker_slot(old_worker.as_deref());
            s.emitted_events
                .push(format!("verification_completed:{}", req.job_id));
            Ok(())
        })
    }

    async fn claim_certificate_job(
        &self,
        req: &ClaimCertificateJobRequest,
    ) -> Result<Option<ClaimedCertificateJob>, DataError> {
        self.with_state(|s| {
            if !s.has_worker_capacity(&req.worker_id, req.now) {
                return Ok(None);
            }
            let idx = s
                .certificate_jobs
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    c.status == "QUEUED"
                        && c.baseline_id == req.baseline_id
                        && s.worker_supports_imports(
                            &req.worker_id,
                            "lean",
                            "L1",
                            &c.required_imports,
                            true,
                        )
                })
                .min_by(|(_, a), (_, b)| {
                    a.created_at
                        .total_cmp(&b.created_at)
                        .then_with(|| a.task_id.cmp(&b.task_id))
                })
                .map(|(idx, _)| idx);
            let Some(idx) = idx else {
                return Ok(None);
            };
            let cert = &mut s.certificate_jobs[idx];
            cert.status = "CLAIMED".into();
            cert.worker_id = Some(req.worker_id.clone());
            cert.worker_admission = Some(req.worker_admission.clone());
            cert.lease_epoch += 1;
            cert.attempts += 1;
            cert.lease_expires_at = Some(req.now + req.lease_ttl_seconds);
            let claimed = ClaimedCertificateJob {
                task_id: cert.task_id.clone(),
                merge_version: cert.merge_version,
                source_sha256: cert.source_sha256.clone(),
                source: cert.source.clone(),
                module: cert.module.clone(),
                statement: cert.statement.clone(),
                allowed_imports: cert.allowed_imports.clone(),
                overlay_modules: cert.overlay_modules.clone(),
                required_imports: cert.required_imports.clone(),
                overlay_profile: cert.overlay_profile.clone(),
                required_profile: cert.required_profile.clone(),
                required_modules: cert.required_modules.clone(),
                baseline_id: cert.baseline_id.clone(),
                baseline_json: cert.baseline_json.clone(),
                worker_id: req.worker_id.clone(),
                lease_epoch: cert.lease_epoch,
                lease_expires_at: req.now + req.lease_ttl_seconds,
                attempts: cert.attempts,
            };
            let event = format!("certificate_claimed:{}", claimed.task_id);
            s.inc_worker_slot(&req.worker_id);
            s.emitted_events.push(event);
            Ok(Some(claimed))
        })
    }

    async fn heartbeat_certificate_job(
        &self,
        req: &HeartbeatCertificateJobRequest,
    ) -> Result<f64, DataError> {
        self.with_state(|s| {
            let cert = s
                .certificate_jobs
                .iter_mut()
                .find(|c| {
                    c.task_id == req.task_id
                        && c.status == "CLAIMED"
                        && c.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && c.merge_version == req.merge_version
                        && c.lease_epoch == req.lease_epoch
                        && c.lease_expires_at.is_some_and(|exp| exp > req.now)
                        && c.worker_admission.as_deref() == Some(req.admission_token_hash.as_str())
                })
                .ok_or_else(|| stale_lease("certificate job"))?;
            let next_expiry = req.now + req.lease_ttl_seconds;
            cert.lease_expires_at = Some(next_expiry);
            Ok(next_expiry)
        })
    }

    async fn complete_certificate_job(
        &self,
        req: &CompleteCertificateJobRequest,
    ) -> Result<(), DataError> {
        self.with_state(|s| {
            let idx = s
                .certificate_jobs
                .iter()
                .position(|c| {
                    c.task_id == req.task_id
                        && c.status == "CLAIMED"
                        && c.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && c.merge_version == req.merge_version
                        && c.lease_epoch == req.lease_epoch
                        && c.lease_expires_at.is_some_and(|exp| exp > req.now)
                        && c.worker_admission.as_deref() == Some(req.admission_token_hash.as_str())
                })
                .ok_or_else(|| stale_lease("certificate job"))?;
            let old_worker = s.certificate_jobs[idx].worker_id.clone();
            let cert = &mut s.certificate_jobs[idx];
            match &req.outcome {
                pm_domain::CertificateJobOutcome::Ready(artifact) => {
                    if artifact.source_sha256 != cert.source_sha256 {
                        return Err(stale_lease("certificate job"));
                    }
                    cert.status = "READY".into();
                    cert.diagnostic = None;
                    cert.artifact = Some(artifact.clone());
                }
                pm_domain::CertificateJobOutcome::Failed(diagnostic) => {
                    cert.status = "FAILED".into();
                    cert.diagnostic = diagnostic.clone();
                    cert.artifact = None;
                }
            }
            s.dec_worker_slot(old_worker.as_deref());
            s.emitted_events
                .push(format!("certificate_completed:{}", req.task_id));
            Ok(())
        })
    }

    async fn claim_module_build_job(
        &self,
        req: &ClaimModuleBuildJobRequest,
    ) -> Result<Option<ClaimedModuleBuildJob>, DataError> {
        self.with_state(|s| {
            if !s.has_worker_capacity(&req.worker_id, req.now) {
                return Ok(None);
            }
            let idx = s
                .module_build_jobs
                .iter()
                .enumerate()
                .filter(|(_, b)| {
                    b.status == "QUEUED"
                        && b.backend == req.backend
                        && !req
                            .baseline_id
                            .as_ref()
                            .is_some_and(|id| b.baseline_id.as_ref() != Some(id))
                        && !b
                            .assigned_worker
                            .as_deref()
                            .is_some_and(|w| w != req.worker_id)
                })
                .min_by(|(_, a), (_, b)| {
                    a.created_at
                        .total_cmp(&b.created_at)
                        .then_with(|| a.seq.cmp(&b.seq))
                })
                .map(|(idx, _)| idx);
            let Some(idx) = idx else {
                return Ok(None);
            };
            let build = &mut s.module_build_jobs[idx];
            build.status = "CLAIMED".into();
            build.worker_id = Some(req.worker_id.clone());
            build.lease_epoch += 1;
            build.attempts += 1;
            build.lease_expires_at = Some(req.now + req.lease_ttl_seconds);
            build.updated_at = req.now;
            let claimed = ClaimedModuleBuildJob {
                build_key: build.build_key.clone(),
                module: build.module.clone(),
                backend: build.backend.clone(),
                baseline_id: build.baseline_id.clone(),
                image: build.image.clone(),
                inventory_field: build.inventory_field.clone(),
                worker_id: req.worker_id.clone(),
                lease_epoch: build.lease_epoch,
                lease_expires_at: req.now + req.lease_ttl_seconds,
                attempts: build.attempts,
            };
            let event = format!("build_claimed:{}", claimed.build_key);
            s.inc_worker_slot(&req.worker_id);
            s.emitted_events.push(event);
            Ok(Some(claimed))
        })
    }

    async fn heartbeat_module_build_job(
        &self,
        req: &HeartbeatJobRequest,
    ) -> Result<f64, DataError> {
        self.with_state(|s| {
            let build = s
                .module_build_jobs
                .iter_mut()
                .find(|b| {
                    b.build_key == req.job_id
                        && b.status == "CLAIMED"
                        && b.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && b.lease_epoch == req.lease_epoch
                        && b.lease_expires_at.is_some_and(|exp| exp > req.now)
                })
                .ok_or_else(|| stale_lease("module build"))?;
            let next_expiry = req.now + req.lease_ttl_seconds;
            build.lease_expires_at = Some(next_expiry);
            Ok(next_expiry)
        })
    }

    async fn complete_module_build_job(
        &self,
        req: &CompleteModuleBuildJobRequest,
    ) -> Result<(), DataError> {
        self.with_state(|s| {
            let idx = s
                .module_build_jobs
                .iter()
                .position(|b| {
                    b.build_key == req.build_key
                        && b.status == "CLAIMED"
                        && b.worker_id.as_deref() == Some(req.worker_id.as_str())
                        && b.lease_epoch == req.lease_epoch
                        && b.lease_expires_at.is_some_and(|exp| exp > req.now)
                })
                .ok_or_else(|| stale_lease("module build"))?;
            let old_worker = s.module_build_jobs[idx].worker_id.clone();
            let build = &mut s.module_build_jobs[idx];
            build.status = if req.ok {
                "DONE".into()
            } else if build.attempts < 3 {
                "QUEUED".into()
            } else {
                "FAILED".into()
            };
            build.worker_id = None;
            build.lease_expires_at = None;
            build.diagnostic = req.diagnostic.clone();
            build.updated_at = req.now;
            s.dec_worker_slot(old_worker.as_deref());
            s.emitted_events
                .push(format!("build_completed:{}", req.build_key));
            Ok(())
        })
    }

    async fn touch_worker_heartbeat(&self, worker_id: &str, now: f64) -> Result<(), DataError> {
        self.with_state(|s| {
            let worker = s
                .workers
                .get_mut(worker_id)
                .ok_or_else(|| DataError::NotFound(format!("worker {worker_id}")))?;
            worker.last_heartbeat_at = now;
            Ok(())
        })
    }
}

#[async_trait]
impl LeaseReclaimer for MockQueueRepo {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        self.with_state(|s| {
            if s.leader_lock_held_by_other {
                return Ok(ReclaimReport {
                    acquired_lock: false,
                    ..Default::default()
                });
            }
            let mut report = ReclaimReport {
                acquired_lock: true,
                ..Default::default()
            };
            for node in &mut s.nodes {
                if node.status == "LEASED" && node.lease_expires_at.is_some_and(|exp| exp <= now) {
                    node.status = "OPEN".into();
                    node.lease_expires_at = None;
                    report.expired_nodes += 1;
                }
            }
            let mut released_workers = Vec::new();
            for job in &mut s.verification_jobs {
                if job.status == "CLAIMED" && job.lease_expires_at.is_some_and(|exp| exp <= now) {
                    if let Some(worker) = job.worker_id.take() {
                        released_workers.push(worker);
                    }
                    job.worker_member_id = None;
                    job.lease_expires_at = None;
                    if job.attempts < job.max_attempts {
                        job.status = "QUEUED".into();
                        report.retried_verification_jobs += 1;
                    } else {
                        job.status = "EXPIRED".into();
                        job.source.clear();
                        report.expired_verification_jobs += 1;
                    }
                } else if job.status == "QUEUED" && job.expires_at.is_some_and(|exp| exp <= now) {
                    job.status = "EXPIRED".into();
                    job.source.clear();
                    report.expired_verification_jobs += 1;
                }
            }
            for cert in &mut s.certificate_jobs {
                if cert.status == "CLAIMED" && cert.lease_expires_at.is_some_and(|exp| exp <= now) {
                    if let Some(worker) = cert.worker_id.take() {
                        released_workers.push(worker);
                    }
                    cert.worker_admission = None;
                    cert.lease_expires_at = None;
                    cert.status = if cert.attempts >= 3 {
                        "FAILED".into()
                    } else {
                        "QUEUED".into()
                    };
                    report.expired_certificate_jobs += 1;
                }
            }
            for build in &mut s.module_build_jobs {
                if build.status == "CLAIMED" && build.lease_expires_at.is_some_and(|exp| exp <= now)
                {
                    if let Some(worker) = build.worker_id.take() {
                        released_workers.push(worker);
                    }
                    build.lease_expires_at = None;
                    build.updated_at = now;
                    if build.attempts < 3 {
                        build.status = "QUEUED".into();
                        report.retried_build_jobs += 1;
                    } else {
                        build.status = "FAILED".into();
                        report.failed_build_jobs += 1;
                    }
                }
            }
            for worker in released_workers {
                s.dec_worker_slot(Some(&worker));
            }
            if report.total_reclaimed() > 0 {
                s.emitted_events.push("reclaimed".into());
            }
            Ok(report)
        })
    }
}
