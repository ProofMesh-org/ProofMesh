//! HTTP client, same-host plan writer, and HMAC-SHA256 receipt verifier for
//! external unified `ProofMesh-Verifier` (`pm-verifier-server`).

pub(super) mod formal;
mod http;
mod plans;
mod receipts;
mod runner;

pub use receipts::{verify_signed_status, verify_signed_status_with_pmev_keys};
pub use runner::VerifierRunnerPayload;

use async_trait::async_trait;
#[cfg(test)]
use hmac::{Hmac, Mac};
#[cfg(test)]
use plans::{payload_requires_mathlib, same_host_plan_path, write_same_host_lean_plan_sync};
use pm_domain::{
    DomainError, MAX_PMEV_DAG_JSON_BYTES, MAX_PMEV_LEAN_JSON_BYTES, PMEV_DAG_L2_CAPABILITY,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

const SIGNING_DOMAIN: &[u8] = b"pm-verifier-v1\n";
/// Matches `pm-worker::service::plan::MAX_PLAN_BYTES` (2 MiB total JSON plan).
pub const MAX_SAME_HOST_PLAN_BYTES: usize = 2 * 1024 * 1024;
const SAME_HOST_PLAN_SIZE_ERROR_PREFIX: &str = "assembled same-host Lean plan is ";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Default,
    ResumablePrimary,
    Pmev,
}

// Only emitted locally on a confirmed pre-send failure or a matching
// negative acknowledgement. Never populated from a remote diagnostic.
pub(super) const UNSENT_UPSTREAM: &str = "external verifier did not accept the request";

pub(super) fn is_confirmed_unsent(error: &DomainError) -> bool {
    pm_domain::is_uncommitted_pmev_unavailable(error)
        || matches!(error, DomainError::ServiceUnavailable(msg) if msg == UNSENT_UPSTREAM)
}

pub(crate) fn is_same_host_plan_size_rejection(error: &DomainError) -> bool {
    matches!(
        error,
        DomainError::BadRequest(message)
            if message.starts_with(SAME_HOST_PLAN_SIZE_ERROR_PREFIX)
    )
}

/// Optional same-host local `PM_VERIFY_PLANS` configuration. When set, the Host
/// writes a complete `LeanPlan` JSON atomically to `plans_dir` and calls
/// `POST /v1/enqueue`; when unset, it calls cross-host data-only
/// `POST /v1/enqueue-lean` (never transmitting executable paths).
#[derive(Clone, PartialEq, Eq)]
pub struct SameHostPlanConfig {
    pub plans_dir: PathBuf,
    pub lean: PathBuf,
    pub lake: Option<PathBuf>,
    pub directory: PathBuf,
    pub revision: String,
    pub toolchain: String,
    pub manifest_sha256: String,
    pub timeout_secs: u64,
    pub memory_mb: u32,
}

impl fmt::Debug for SameHostPlanConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SameHostPlanConfig")
            .field("plans_dir", &self.plans_dir)
            .field("lean", &self.lean)
            .field("lake", &self.lake)
            .field("directory", &self.directory)
            .field("revision", &self.revision)
            .field("toolchain", &self.toolchain)
            .field("manifest_sha256", &self.manifest_sha256)
            .field("timeout_secs", &self.timeout_secs)
            .field("memory_mb", &self.memory_mb)
            .finish()
    }
}

/// Configuration for the trusted `pm-verifier-server` (`:8791`).
#[derive(Clone, PartialEq, Eq)]
pub struct TrustedVerifierConfig {
    pub url: String,
    pub submit_token: String,
    pub receipt_key: String,
    pub fallback_receipt_keys: Vec<String>,
    pub pmev_receipt_keys: Vec<String>,
    pub worker_id: String,
    pub capability: String,
    pub environment_id: String,
    pub required_modules: BTreeSet<String>,
    pub same_host_plans: Option<SameHostPlanConfig>,
}

impl fmt::Debug for TrustedVerifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedVerifierConfig")
            .field("url", &self.url)
            .field("submit_token", &"[REDACTED]")
            .field("receipt_key", &"[REDACTED]")
            .field(
                "fallback_receipt_keys_count",
                &self.fallback_receipt_keys.len(),
            )
            .field("pmev_receipt_keys_count", &self.pmev_receipt_keys.len())
            .field("worker_id", &self.worker_id)
            .field("capability", &self.capability)
            .field("environment_id", &self.environment_id)
            .field("required_modules", &self.required_modules)
            .field("same_host_plans", &self.same_host_plans)
            .finish()
    }
}

/// Combined external verifier configuration held by `HostConfig`.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalVerifierConfig {
    pub trusted: Option<TrustedVerifierConfig>,
    pub reconcile_interval: Duration,
}

impl fmt::Debug for ExternalVerifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalVerifierConfig")
            .field("trusted", &self.trusted)
            .field("reconcile_interval", &self.reconcile_interval)
            .finish()
    }
}

/// 11-field request envelope matching `pm-verifier-contract::protocol::Request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierRequestEnvelope {
    pub schema_version: u8,
    pub request_id: String,
    pub project_id: String,
    pub bench_id: String,
    pub manifest_version: String,
    pub work_id: String,
    pub work_version: u64,
    pub delivery_id: String,
    pub capability: String,
    pub environment_id: String,
    pub content_sha256: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Data-only Lean verification payload sent to `POST /v1/enqueue-lean` or
/// merged with local `SameHostPlanConfig` into `PM_VERIFY_PLANS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierLeanPayload {
    pub request: VerifierRequestEnvelope,
    pub source: String,
    pub signatures: Vec<String>,
    #[serde(default)]
    pub allowed_imports: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_module: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_sorry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_member_id: Option<String>,
}

/// Multi-file Mode-M `lean4:dag-l2` verification payload sent to
/// `POST /v1/enqueue-dag` (`pmev_server::dag_api::Submission`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierDagPayload {
    pub request: VerifierRequestEnvelope,
    pub manifest: String,
    pub sources: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_member_id: Option<String>,
}

/// Reconciled status of a unified `pm-verifier-server` job after HMAC and
/// 11-field binding verification (for formal jobs) or unsigned draft
/// extraction (for `lean4:l1-draft` jobs).
#[derive(Debug, Clone, PartialEq)]
pub enum TrustedJobStatus {
    Pending {
        state: String,
    },
    Completed {
        outcome: String,
        trusted: bool,
        failure_class: Option<String>,
        verified: bool,
        receipt_json: Value,
    },
    /// Unsigned draft elaboration verdict (`capability == "lean4:l1-draft"`).
    /// NEVER carries `verified = true` or HMAC signing authority.
    DraftCompleted {
        outcome: String,
        failure_class: Option<String>,
        detail: Option<String>,
        worker_id: Option<String>,
        peak_rss_mb: Option<f64>,
    },
    Exhausted,
    /// Unsigned scheduling observations. Never use these as a worker verdict.
    ExhaustedWithDetails {
        attempts: Option<u32>,
        reason: Option<ExhaustionReason>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExhaustionReason {
    QueueWaitTimeout,
    LeaseExpired,
}

// pm-verifier-server::payload::MAX_LEAN_PAYLOAD_BYTES, including JSON escaping.
const MAX_LEAN_PAYLOAD_BYTES: usize = 2_621_440;
/// PMEV grayscale single-file `/v1/enqueue-lean` JSON payload ceiling (`12 MiB`).
pub const MAX_PMEV_LEAN_PAYLOAD_BYTES: usize = MAX_PMEV_LEAN_JSON_BYTES;
/// PMEV grayscale multi-file `/v1/enqueue-dag` JSON payload ceiling (`24 MiB`).
pub const MAX_PMEV_DAG_PAYLOAD_BYTES: usize = MAX_PMEV_DAG_JSON_BYTES;

fn check_lean_body_size(body: &impl Serialize) -> Result<(), DomainError> {
    check_json_body_size(body, MAX_LEAN_PAYLOAD_BYTES, "Lean")
}

pub(crate) fn check_pmev_lean_body_size(body: &impl Serialize) -> Result<(), DomainError> {
    check_json_body_size(body, MAX_PMEV_LEAN_PAYLOAD_BYTES, "PMEV Lean")
}

pub(crate) fn check_pmev_dag_body_size(payload: &VerifierDagPayload) -> Result<(), DomainError> {
    if payload.request.capability != PMEV_DAG_L2_CAPABILITY {
        return Err(DomainError::BadRequest(format!(
            "DAG enqueue requires capability {PMEV_DAG_L2_CAPABILITY:?}, got {:?}",
            payload.request.capability
        )));
    }
    let digest = hex::encode(Sha256::digest(payload.manifest.as_bytes()));
    if payload.request.content_sha256 != digest {
        return Err(DomainError::BadRequest(
            "DAG request content_sha256 does not match manifest digest".into(),
        ));
    }
    check_json_body_size(payload, MAX_PMEV_DAG_PAYLOAD_BYTES, "PMEV DAG_L2")
}

fn check_json_body_size(
    body: &impl Serialize,
    max_bytes: usize,
    label: &str,
) -> Result<(), DomainError> {
    let size = serde_json::to_vec(body)
        .map_err(|err| DomainError::Internal(format!("serialize {label} payload: {err}")))?
        .len();
    if size > max_bytes {
        return Err(DomainError::BadRequest(format!(
            "encoded {label} payload is {size} bytes, exceeds {max_bytes} bytes"
        )));
    }
    Ok(())
}

#[async_trait]
pub trait ExternalVerifierApi: Send + Sync {
    fn router_notifications(&self) -> bool {
        false
    }

    async fn record_router_terminal(
        &self,
        _request: &VerifierRequestEnvelope,
        _status: &str,
        _late: bool,
        _refunded: bool,
    ) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable(
            "router notifications disabled".into(),
        ))
    }

    fn trusted_scope(&self) -> Option<(&str, &str)>;

    fn supports_draft(&self) -> bool {
        self.trusted_scope()
            .is_some_and(|(cap, _)| super::is_lean_l1_capability(cap))
    }

    /// Extra execution constraints outside the request envelope. Never include credentials.
    fn lean_replay_scope(&self) -> Value {
        Value::Null
    }

    /// Read before dispatch without deleting a concurrently staged same-host plan on 404.
    async fn probe_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.poll_trusted_status(request).await
    }

    /// Check the final wire body or local plan before reserving a replan job.
    fn preflight_replan_payload(&self, payload: &VerifierLeanPayload) -> Result<(), DomainError> {
        check_lean_body_size(payload)
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError>;

    /// For deterministic, status-first primary jobs only (approval, merge,
    /// closure). A router may permit another attempt on the same binding
    /// after a confirmed zero-byte connect failure.
    async fn enqueue_resumable_primary_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.enqueue_trusted_lean(payload).await
    }

    /// Enqueues a PMEV grayscale single-file Lean payload (`<= 12 MiB` JSON) via
    /// `POST /v1/enqueue-lean` carrying `X-ProofMesh-Verifier-Channel: pmev`.
    async fn enqueue_pmev_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        check_pmev_lean_body_size(payload)?;
        self.enqueue_trusted_lean(payload).await
    }

    /// Enqueues a PMEV grayscale multi-file Mode-M DAG payload (`<= 24 MiB` JSON)
    /// via `POST /v1/enqueue-dag` carrying `X-ProofMesh-Verifier-Channel: pmev`.
    async fn enqueue_trusted_dag(
        &self,
        payload: &VerifierDagPayload,
    ) -> Result<String, DomainError> {
        let _ = payload;
        Err(DomainError::ServiceUnavailable(
            "trusted DAG enqueue is not supported by this verifier client".into(),
        ))
    }

    async fn enqueue_trusted_runner(
        &self,
        payload: &VerifierRunnerPayload,
    ) -> Result<String, DomainError> {
        let _ = payload;
        Err(DomainError::ServiceUnavailable(
            "trusted runner enqueue is not supported by this verifier client".into(),
        ))
    }

    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError>;

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError>;

    /// Sweep stale `PM_VERIFY_PLANS` files after verifying status with the external verifier.
    async fn sweep_stale_same_host_plans(
        &self,
        _max_age: Duration,
        _protected: BTreeSet<String>,
    ) -> usize {
        0
    }
}

pub fn validate_origin(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| format!("invalid verifier URL {raw:?}"))?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "expected HTTPS origin or loopback HTTP for verifier URL {raw:?}"
        ));
    }
    Ok(url.origin().ascii_serialization())
}

pub fn is_valid_verifier_identifier(value: &str) -> bool {
    pm_domain::is_valid_protocol_identifier(value)
}

pub fn is_valid_verifier_secret(value: &str) -> bool {
    value.len() >= 32 && value.bytes().all(|b| b.is_ascii_graphic())
}

pub fn is_safe_abs_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

/// Validates pinned Lean 4 toolchain strings matching `pm-executor::baseline`:
/// `leanprover/lean4:v<major>.<minor>.<patch>[-rc<n>]`.
pub fn is_valid_lean_toolchain(value: &str) -> bool {
    let Some(version) = value.strip_prefix("leanprover/lean4:v") else {
        return false;
    };
    let (core, rc) = match version.split_once("-rc") {
        Some((c, r)) => (c, Some(r)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    match rc {
        Some(r) => !r.is_empty() && r.len() <= 6 && r.bytes().all(|b| b.is_ascii_digit()),
        None => true,
    }
}

pub(crate) fn extract_peak_rss_mb_from_map(map: &serde_json::Map<String, Value>) -> Option<f64> {
    map.get("peak_rss_mb")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| {
            map.get("peak_rss_kb")
                .and_then(Value::as_u64)
                .filter(|&kb| kb > 0)
                .map(|kb| ((kb as f64 / 1024.0) * 100.0).round() / 100.0)
        })
}

pub(crate) fn extract_peak_rss_mb(value: &Value) -> Option<f64> {
    value.as_object().and_then(extract_peak_rss_mb_from_map)
}

/// Attach operator requirements only to the bound trusted lane. The Host assembler
/// emits a sorted sequence of exact `import MODULE\n` lines at the beginning.
fn lean_enqueue_body(
    cfg: &TrustedVerifierConfig,
    payload: &VerifierLeanPayload,
) -> Result<Value, DomainError> {
    let mut body = serde_json::to_value(payload)
        .map_err(|err| DomainError::Internal(format!("serialize lean payload: {err}")))?;
    if cfg.required_modules.is_empty() || payload.request.capability != "lean4:l1" {
        return Ok(body);
    }
    if cfg.capability != "lean4:l1" || payload.request.environment_id != cfg.environment_id {
        return Err(DomainError::Internal(
            "required module environment binding mismatch".into(),
        ));
    }
    let imports: BTreeSet<&str> = payload
        .source
        .split_inclusive('\n')
        .map_while(|line| {
            let module = line.strip_prefix("import ")?.strip_suffix('\n')?;
            pm_domain::validate_import_module(module).ok()?;
            Some(module)
        })
        .collect();
    let required: Vec<&String> = cfg
        .required_modules
        .iter()
        .filter(|module| {
            payload.allowed_imports.contains(*module) && imports.contains(module.as_str())
        })
        .collect();
    if !required.is_empty() {
        body["required_modules"] = json!(required);
    }
    Ok(body)
}

/// Production HTTP client for the unified `pm-verifier-server`.
pub struct HttpExternalVerifier {
    http: reqwest::Client,
    config: ExternalVerifierConfig,
    terminal_token: Option<String>,
}

#[cfg(test)]
pub(crate) mod tests;
