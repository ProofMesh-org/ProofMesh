//! Phase 2 Verifier control-plane domain models (pure, I/O-free).

use serde::{Deserialize, Serialize};

/// Server-owned execution-axis classification aligned with `proofmesh/verifier_contract.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExecutionClass {
    LeanDiag,
    ResourceLimit,
    EnvFault,
    Transport,
}

impl ExecutionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeanDiag => "LEAN_DIAG",
            Self::ResourceLimit => "RESOURCE_LIMIT",
            Self::EnvFault => "ENV_FAULT",
            Self::Transport => "TRANSPORT",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "LEAN_DIAG" => Some(Self::LeanDiag),
            "RESOURCE_LIMIT" => Some(Self::ResourceLimit),
            "ENV_FAULT" => Some(Self::EnvFault),
            "TRANSPORT" => Some(Self::Transport),
            _ => None,
        }
    }
}

/// Worker/job memory tiers aligned with `MEMORY_TIERS` in `proofmesh/verifier_pool.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MemoryTier {
    #[serde(rename = "8g")]
    Tier8g,
    #[serde(rename = "16g")]
    Tier16g,
    #[serde(rename = "32g")]
    Tier32g,
}

impl MemoryTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tier8g => "8g",
            Self::Tier16g => "16g",
            Self::Tier32g => "32g",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "8g" => Some(Self::Tier8g),
            "16g" => Some(Self::Tier16g),
            "32g" => Some(Self::Tier32g),
            _ => None,
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Tier8g => 1,
            Self::Tier16g => 2,
            Self::Tier32g => 3,
        }
    }

    pub fn default_for_profile(profile: &str) -> Self {
        if profile == "heavy" {
            Self::Tier16g
        } else {
            Self::Tier8g
        }
    }
}

/// Dispatch health state aligned with `proofmesh/verifier_health.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WorkerHealthStatus {
    Healthy,
    Legacy,
    SelfcheckPending,
    SelfcheckFailed,
    SelfcheckStale,
    Cooldown,
}

impl WorkerHealthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "HEALTHY",
            Self::Legacy => "LEGACY",
            Self::SelfcheckPending => "SELFCHECK_PENDING",
            Self::SelfcheckFailed => "SELFCHECK_FAILED",
            Self::SelfcheckStale => "SELFCHECK_STALE",
            Self::Cooldown => "COOLDOWN",
        }
    }
}

/// Scope for operator cooldown operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CooldownScope {
    Worker,
    Member,
}

impl CooldownScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Member => "member",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "worker" => Some(Self::Worker),
            "member" => Some(Self::Member),
            _ => None,
        }
    }
}

/// Caller identity handed by the transport/auth layer into `VerifierService`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCaller {
    pub member_id: Option<String>,
    pub trusted_verifier: bool,
    pub roles: Vec<String>,
}

impl WorkerCaller {
    pub fn is_authenticated(&self) -> bool {
        !self.roles.is_empty()
    }

    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|r| r == "admin")
            || (self.member_id.is_none() && self.roles.iter().any(|r| r == "planner"))
    }

    pub fn has_verifier_access(&self) -> bool {
        self.trusted_verifier
            || self.is_admin()
            || self.roles.iter().any(|r| {
                matches!(
                    r.as_str(),
                    "verifier" | "draft_verifier" | "trusted_verifier"
                )
            })
    }
}

/// Policy knobs for verifier health, leases, and auto-cooldown backoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthPolicyConfig {
    pub env_streak: i32,
    pub cooldown_min_seconds: i64,
    pub cooldown_max_seconds: i64,
    pub worker_stale_seconds: f64,
    pub job_lease_ttl: f64,
    pub build_lease_ttl: f64,
    pub certificate_lease_ttl: f64,
}

impl Default for HealthPolicyConfig {
    fn default() -> Self {
        Self {
            env_streak: 3,
            cooldown_min_seconds: 60,
            cooldown_max_seconds: 1800,
            worker_stale_seconds: 90.0,
            job_lease_ttl: 60.0,
            build_lease_ttl: 3600.0,
            certificate_lease_ttl: 300.0,
        }
    }
}

/// Auto-cooldown escalation decision when consecutive `ENV_FAULT` completions hit `policy.env_streak`.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoCooldownDecision {
    pub until: f64,
    pub reason: String,
    pub level: i32,
    pub event: NewHealthEvent,
}

impl HealthPolicyConfig {
    /// Evaluate after incrementing the persisted ENV_FAULT streak, while
    /// the worker is still locked by the transaction applying the report.
    pub fn env_fault_cooldown(
        &self,
        worker_id: &str,
        now: f64,
        env_streak: i32,
        cooldown_level: i32,
        cooldown_until: Option<f64>,
    ) -> Option<AutoCooldownDecision> {
        if env_streak < self.env_streak {
            return None;
        }
        let shift = cooldown_level.clamp(0, 16) as u32;
        let multiplier = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
        let duration = self
            .cooldown_min_seconds
            .saturating_mul(multiplier)
            .clamp(self.cooldown_min_seconds, self.cooldown_max_seconds);
        let until = (now + duration as f64).max(cooldown_until.unwrap_or_default());
        let next_level = cooldown_level.saturating_add(1);
        let reason = "ENV_FAULT_STREAK".to_string();
        let payload = serde_json::json!({
            "worker_id": worker_id,
            "at": now,
            "event": "WORKER_AUTO_COOLDOWN",
            "reason": reason,
            "cooldown_until": until,
            "previous_cooldown_until": cooldown_until,
            "cooldown_level": next_level,
            "env_streak": env_streak,
        });
        Some(AutoCooldownDecision {
            until,
            reason,
            level: next_level,
            event: NewHealthEvent {
                worker_id: worker_id.to_owned(),
                at: now,
                event: "WORKER_AUTO_COOLDOWN".into(),
                payload_json: payload.to_string(),
            },
        })
    }
}

/// Control-plane view of a registered verifier worker + effective member cooldown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerControlRecord {
    pub worker_id: String,
    pub member_id: Option<String>,
    pub trusted: bool,
    pub backend: String,
    pub worker_version: String,
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub capabilities_json: String,
    pub last_heartbeat_at: f64,
    pub memory_tier: String,
    pub available_memory_bytes: Option<i64>,
    pub hardware: Option<serde_json::Value>,
    pub hardware_at: Option<f64>,
    pub jobs_completed: i32,
    pub jobs_failed: i32,
    pub jobs_failed_env: i32,
    pub jobs_failed_resource: i32,
    pub jobs_failed_transport: i32,
    pub total_compile_ms: i64,
    pub expired_leases: i32,
    pub cooldown_until: Option<f64>,
    pub manual_cooldown_until: Option<f64>,
    pub member_cooldown_until: Option<f64>,
    pub cooldown_reason: Option<String>,
    pub cooldown_note: Option<String>,
    pub cooldown_level: i32,
    pub env_streak: i32,
    pub selfcheck_interval: Option<f64>,
    pub selfcheck_state_json: Option<String>,
}

/// Active admission grant from `verifier_admissions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerAdmissionGrant {
    pub token_hash: String,
    pub member_id: String,
    pub worker_id: String,
    pub tier: String,
    pub baseline_id: String,
    pub expires_at: f64,
}

/// Stored row from `verifier_health_events`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerHealthEventRecord {
    pub id: i64,
    pub worker_id: String,
    pub at: f64,
    pub event: String,
    pub payload_json: String,
}

/// New health event payload to append inside a data-layer transaction.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewHealthEvent {
    pub worker_id: String,
    pub at: f64,
    pub event: String,
    pub payload_json: String,
}

/// Validated data-layer upsert command for worker registration & heartbeat.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsertWorkerHeartbeat {
    pub worker_id: String,
    pub member_id: Option<String>,
    pub trusted: bool,
    pub backend: String,
    pub worker_version: String,
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub memory_tier: String,
    pub available_memory_bytes: Option<i64>,
    pub capabilities_json: String,
    pub hardware: Option<serde_json::Value>,
    pub hardware_at: Option<f64>,
    pub now: f64,
}

/// Data-layer update for worker job outcome counters and optional auto-cooldown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordWorkerOutcome {
    pub worker_id: String,
    pub now: f64,
    pub ok: bool,
    pub execution_class: Option<ExecutionClass>,
    pub duration_ms: i64,
    pub auto_cooldown_until: Option<f64>,
    pub auto_cooldown_reason: Option<String>,
    pub auto_cooldown_level: Option<i32>,
    pub health_event: Option<NewHealthEvent>,
}

impl RecordWorkerOutcome {
    /// Build the automatic transition from the worker row *after* its counter
    /// update. Explicit outcomes from lower-level callers have no policy.
    pub fn apply_env_streak(
        &mut self,
        policy: Option<&HealthPolicyConfig>,
        streak: i32,
        level: i32,
        until: Option<f64>,
    ) -> Option<AutoCooldownDecision> {
        if self.execution_class != Some(ExecutionClass::EnvFault) {
            return None;
        }
        let decision =
            policy?.env_fault_cooldown(&self.worker_id, self.now, streak, level, until)?;
        self.auto_cooldown_until = Some(decision.until);
        self.auto_cooldown_level = Some(decision.level);
        self.auto_cooldown_reason = Some(decision.reason.clone());
        self.health_event = Some(decision.event.clone());
        Some(decision)
    }
}

/// Data-layer command to set or release a worker/member cooldown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyCooldownCommand {
    pub worker_id: String,
    pub member_id: Option<String>,
    pub scope: CooldownScope,
    pub until: Option<f64>,
    pub reason: String,
    pub now: f64,
    pub event: NewHealthEvent,
}

/// Service-level worker heartbeat input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerHeartbeatInput {
    pub worker_id: String,
    pub backend: String,
    pub worker_version: String,
    pub max_concurrency: i32,
    pub active_jobs: i32,
    pub memory_tier: String,
    pub available_memory_bytes: Option<i64>,
    pub capabilities_json: String,
}

/// Bounds shared with `proofmesh.verifier_modules` and the legacy Host.
pub const INVENTORY_FIELDS: [&str; 6] = [
    "modules",
    "l2_modules",
    "certificate_modules",
    "module_builds",
    "l2_module_builds",
    "certificate_module_builds",
];
pub const MAX_INVENTORY_PARTS: u16 = 256;
pub const MAX_STAGED_INVENTORY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryBatch {
    pub id: String,
    pub index: u16,
    pub total: u16,
}

impl InventoryBatch {
    pub fn is_valid(&self) -> bool {
        self.index < self.total
            && self.total <= MAX_INVENTORY_PARTS
            && self.id.len() == 32
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// Service-level worker heartbeat response matching `proofmesh/verifier_pool.py`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerHeartbeatResponse {
    pub ok: bool,
    pub worker_id: String,
    pub server_time: f64,
    pub host_version: String,
    pub update_available: bool,
    pub target_tag: String,
    pub health_status: String,
    pub protocol_version: Option<u64>,
    pub effective_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verification_replay: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_batch: Option<String>,
    #[serde(flatten)]
    pub selfcheck: serde_json::Map<String, serde_json::Value>,
}

/// Raw verification result submitted by a worker on `complete`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VerifyResultReport {
    pub ok: bool,
    pub guard_ok: bool,
    pub backend: String,
    pub compiler_checked: bool,
    pub duration_ms: i64,
    pub peak_rss_mb: Option<f64>,
    pub errors: Vec<String>,
    pub diagnostic: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub execution_class: Option<String>,
    pub compile_cgroup_oom_kill: bool,
    pub result_json: Option<String>,
    pub artifact_sha256: Option<String>,
    pub resource_limits: Option<serde_json::Map<String, serde_json::Value>>,
    pub completion_digest: Option<String>,
}

/// Server-owned classification of a worker's verification report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedOutcome {
    pub effective_ok: bool,
    pub execution_class: Option<ExecutionClass>,
    pub retryable: bool,
    pub counts_toward_job_outcome: bool,
    pub confirmed_oom: bool,
    pub suggested_action: String,
}

/// Service-level verification job claim input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimJobInput {
    #[serde(default)]
    pub only_own: bool,
    pub worker_id: String,
    pub instance_id: Option<String>,
    pub backend: String,
    pub kinds: Vec<String>,
    pub job_classes: Vec<String>,
    pub admission_token_hash: Option<String>,
    pub claim_id: Option<String>,
    pub environment_pin: Option<String>,
    pub lease_ttl_seconds: Option<f64>,
}

/// Service-level verification job completion input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompleteJobInput {
    pub job_id: String,
    pub worker_id: String,
    pub lease_epoch: i32,
    pub report: VerifyResultReport,
}

/// Service-level certificate job claim input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimCertificateInput {
    pub worker_id: String,
    pub instance_id: Option<String>,
    pub baseline_id: String,
    pub admission_token_hash: Option<String>,
    pub image: Option<String>,
    pub lease_ttl_seconds: Option<f64>,
}

/// Service-level certificate job heartbeat input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatCertificateInput {
    pub task_id: String,
    pub worker_id: String,
    pub lease_epoch: i32,
    pub merge_version: i32,
    pub admission_token_hash: String,
    pub lease_ttl_seconds: Option<f64>,
}

/// Service-level module build job claim input.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimBuildInput {
    pub worker_id: String,
    pub instance_id: Option<String>,
    pub backend: String,
    pub baseline_id: Option<String>,
    pub lease_ttl_seconds: Option<f64>,
}

/// Service-level manual cooldown input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetWorkerCooldownInput {
    pub worker_id: String,
    pub scope: CooldownScope,
    pub duration_seconds: Option<i64>,
    pub reason: String,
}

/// Aggregated verifier fleet metrics snapshot for `/metrics` & observability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierPoolMetrics {
    pub total_workers: usize,
    pub online_workers: usize,
    pub cooldown_workers: usize,
    pub busy_slots: i64,
    pub total_slots: i64,
    pub jobs_completed_total: i64,
    pub jobs_failed_total: i64,
    pub jobs_failed_env_total: i64,
    pub jobs_failed_resource_total: i64,
    pub jobs_failed_transport_total: i64,
    pub total_compile_ms: i64,
}
