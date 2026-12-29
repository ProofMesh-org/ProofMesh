//! HTTP client, same-host plan writer, and HMAC-SHA256 receipt verifier for
//! external unified `ProofMesh-Verifier` (`pm-verifier-server`).

mod plans;
mod runner;

pub use runner::VerifierRunnerPayload;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
#[cfg(test)]
use plans::{payload_requires_mathlib, write_same_host_lean_plan_sync};
use plans::{
    remove_same_host_plan, same_host_plan_path, scan_stale_same_host_plans_sync,
    write_same_host_lean_plan,
};
use pm_domain::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::BTreeSet,
    fmt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

const SIGNING_DOMAIN: &[u8] = b"pm-verifier-v1\n";
const MAX_RESPONSE_BYTES: usize = 262_144;
/// Matches `pm-worker::service::plan::MAX_PLAN_BYTES` (2 MiB total JSON plan).
pub const MAX_SAME_HOST_PLAN_BYTES: usize = 2 * 1024 * 1024;
const SAME_HOST_PLAN_SIZE_ERROR_PREFIX: &str = "assembled same-host Lean plan is ";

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

fn check_lean_body_size(body: &impl Serialize) -> Result<(), DomainError> {
    let size = serde_json::to_vec(body)
        .map_err(|err| DomainError::Internal(format!("serialize lean payload: {err}")))?
        .len();
    if size > MAX_LEAN_PAYLOAD_BYTES {
        return Err(DomainError::BadRequest(format!(
            "encoded Lean payload is {size} bytes, exceeds {MAX_LEAN_PAYLOAD_BYTES} bytes"
        )));
    }
    Ok(())
}

#[async_trait]
pub trait ExternalVerifierApi: Send + Sync {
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

fn valid_lease_id(value: &str) -> bool {
    value.strip_prefix("lease-").is_some_and(|seq| {
        seq.len() == 16
            && seq
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && seq != "0000000000000000"
    })
}

/// Verifies a `/v1/status` response from `pm-verifier-server` against the
/// expected 11-field request, trusted worker identity, and HMAC-SHA256 signing
/// keys (primary + optional rotated fallback keys).
pub fn verify_signed_status(
    view: &Value,
    expected_request: &VerifierRequestEnvelope,
    keys: &[&str],
    expected_worker_id: &str,
) -> Result<TrustedJobStatus, DomainError> {
    let expected_val = serde_json::to_value(expected_request)
        .map_err(|err| DomainError::Internal(format!("serialize expected request: {err}")))?;
    if view["request"] != expected_val {
        return Err(DomainError::Internal(
            "external verifier status request binding mismatch".into(),
        ));
    }
    let state = view["state"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing state".into()))?;
    match state {
        "queued" | "leased" if view["signed"].is_null() => {
            return Ok(TrustedJobStatus::Pending {
                state: state.to_owned(),
            });
        }
        "exhausted" if view["signed"].is_null() => {
            let attempts = view["attempts"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok());
            // Status omits attempt history. A positive count alone cannot prove lease expiry.
            let reason = match view["scheduling"]["reason"].as_str() {
                Some("queue_wait_timeout") => Some(ExhaustionReason::QueueWaitTimeout),
                Some("lease_expired") => Some(ExhaustionReason::LeaseExpired),
                _ => None,
            };
            return Ok(if attempts.is_some() || reason.is_some() {
                TrustedJobStatus::ExhaustedWithDetails { attempts, reason }
            } else {
                TrustedJobStatus::Exhausted
            });
        }
        "completed" if expected_request.capability == "lean4:l1-draft" => {
            if !view["signed"].is_null() {
                return Err(DomainError::Internal(
                    "draft verification status must never carry a signed receipt".into(),
                ));
            }
            let draft = view["draft_result"].as_object().ok_or_else(|| {
                DomainError::Internal("external verifier missing draft_result".into())
            })?;
            let outcome = draft
                .get("outcome")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    DomainError::Internal("external verifier draft_result missing outcome".into())
                })?
                .to_owned();
            let failure_class = draft
                .get("failure_class")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let detail = draft
                .get("detail")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let worker_id = draft
                .get("worker_id")
                .and_then(Value::as_str)
                .filter(|id| is_valid_verifier_identifier(id))
                .map(ToOwned::to_owned);
            let peak_rss_mb = extract_peak_rss_mb_from_map(draft);
            return Ok(TrustedJobStatus::DraftCompleted {
                outcome,
                failure_class,
                detail,
                worker_id,
                peak_rss_mb,
            });
        }
        "completed" => {}
        _ => {
            return Err(DomainError::Internal(
                "external verifier returned unexpected state".into(),
            ));
        }
    }
    let payload = view["signed"]["payload"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing signed payload".into()))?;
    let mac_hex = view["signed"]["mac"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing signed mac".into()))?;
    let tag = hex::decode(mac_hex)
        .map_err(|_| DomainError::Internal("external verifier returned invalid mac hex".into()))?;

    let authenticated = keys.iter().any(|key| {
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).is_ok_and(|mut mac| {
            mac.update(SIGNING_DOMAIN);
            mac.update(payload.as_bytes());
            mac.verify_slice(&tag).is_ok()
        })
    });
    if !authenticated {
        return Err(DomainError::Internal(
            "external verifier receipt HMAC authentication failed".into(),
        ));
    }

    let receipt: Value = serde_json::from_str(payload).map_err(|_| {
        DomainError::Internal("external verifier signed payload is not JSON".into())
    })?;
    let fields = expected_val
        .as_object()
        .ok_or_else(|| DomainError::Internal("expected request is not an object".into()))?;
    let worker_matches = if expected_worker_id == "*"
        && super::is_lean_l1_capability(&expected_request.capability)
    {
        receipt["worker_id"]
            .as_str()
            .is_some_and(is_valid_verifier_identifier)
    } else {
        receipt["worker_id"].as_str() == Some(expected_worker_id)
    };
    if fields.len() != 11
        || !fields.iter().all(|(k, v)| receipt.get(k) == Some(v))
        || !worker_matches
        || receipt["epoch"].as_u64().unwrap_or(0) == 0
        || !receipt["lease_id"].as_str().is_some_and(valid_lease_id)
        || !matches!(receipt["attempt"].as_u64(), Some(1..=0xffff_ffff))
        || !(receipt["failure_class"].is_null() || receipt["failure_class"].is_string())
        || receipt["attempt"] != view["attempts"]
    {
        return Err(DomainError::Internal(
            "external verifier receipt binding mismatch".into(),
        ));
    }

    let outcome = receipt["outcome"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier receipt missing outcome".into()))?
        .to_owned();
    let trusted = receipt["trusted"]
        .as_bool()
        .ok_or_else(|| DomainError::Internal("external verifier receipt missing trusted".into()))?;
    let failure_class = receipt["failure_class"].as_str().map(ToOwned::to_owned);

    let verified = match (outcome.as_str(), trusted, failure_class.as_deref()) {
        // Lab Runner passes are valid experiment outcomes, not verified proofs.
        ("passed", true, None) => {
            super::is_lean_l1_capability(&expected_request.capability)
                || (expected_request.capability == "lean4:closure-v1"
                    && receipt["detail"]
                        .as_str()
                        .and_then(|d| d.strip_prefix("sha256:"))
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())))
        }
        ("failed", true, Some("proof_rejected")) => false,
        ("not_run", false, None)
        | (
            "infra_fault",
            _,
            Some("resource_limit" | "timeout" | "environment" | "invalid_input"),
        ) => false,
        _ => {
            return Err(DomainError::Internal(
                "external verifier receipt has invalid outcome/trust combination".into(),
            ));
        }
    };

    Ok(TrustedJobStatus::Completed {
        outcome,
        trusted,
        failure_class,
        verified,
        receipt_json: receipt,
    })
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
}

impl HttpExternalVerifier {
    pub fn new(config: ExternalVerifierConfig) -> Result<Self, String> {
        if let Some(cfg) = &config.trusted {
            if cfg.required_modules.len() > 128
                || cfg
                    .required_modules
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    .saturating_add(cfg.required_modules.len().saturating_sub(1))
                    > 8192
                || cfg
                    .required_modules
                    .iter()
                    .any(|name| pm_domain::validate_import_module(name).is_err())
            {
                return Err("invalid required modules".into());
            }
            if !cfg.required_modules.is_empty()
                && (cfg.capability != "lean4:l1" || cfg.same_host_plans.is_some())
            {
                return Err("required modules require data-only lean4:l1 verification".into());
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|err| format!("failed to build external verifier HTTP client: {err}"))?;
        Ok(Self { http, config })
    }

    async fn read_bounded_bytes(
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<Vec<u8>, DomainError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| DomainError::ServiceUnavailable("external verifier read failed".into()))?
        {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(DomainError::ServiceUnavailable(
                    "external verifier response exceeded size limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn read_bounded_json(response: reqwest::Response) -> Result<Value, DomainError> {
        let bytes = Self::read_bounded_bytes(response, MAX_RESPONSE_BYTES).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| DomainError::Internal("external verifier returned invalid JSON".into()))
    }

    fn trusted(&self) -> Result<&TrustedVerifierConfig, DomainError> {
        self.config.trusted.as_ref().ok_or_else(|| {
            DomainError::ServiceUnavailable("trusted external verifier is not configured".into())
        })
    }

    async fn post_json(
        &self,
        url: &str,
        bearer: &str,
        body: &Value,
    ) -> Result<(u16, Value), DomainError> {
        let encoded = serde_json::to_vec(body)
            .map_err(|err| DomainError::Internal(format!("serialize verifier payload: {err}")))?;
        let resp = self
            .http
            .post(url)
            .bearer_auth(bearer)
            .header("content-type", "application/json")
            .body(encoded)
            .send()
            .await
            .map_err(|_| {
                DomainError::ServiceUnavailable("external verifier request failed".into())
            })?;
        let status = resp.status().as_u16();
        if matches!(status, 200..=202) {
            let parsed = Self::read_bounded_json(resp).await?;
            return Ok((status, parsed));
        }
        // A missing job is the normal first lookup for a resumable approval.
        if status == 404 && url.ends_with("/v1/status") {
            return Ok((status, Value::Null));
        }
        // Rejection bodies can echo submitted source or host configuration.
        tracing::warn!(status, "external verifier non-success response");
        Ok((status, Value::Null))
    }

    async fn post_enqueue(
        &self,
        endpoint: &str,
        request: &VerifierRequestEnvelope,
        body: &Value,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        let url = format!("{}/v1/{endpoint}", cfg.url);
        let error = match self.post_json(&url, &cfg.submit_token, body).await {
            Ok((200..=202, reply)) => {
                if let Some(status @ ("enqueued" | "replayed")) = reply["status"].as_str() {
                    if reply["request_id"] == request.request_id {
                        return Ok(status.to_owned());
                    }
                }
                DomainError::ServiceUnavailable("invalid verifier enqueue acknowledgement".into())
            }
            Ok((409, _)) => {
                return Err(DomainError::Conflict(
                    "external verifier request conflict".into(),
                ))
            }
            Ok((400 | 413 | 422, _)) => {
                return Err(DomainError::BadRequest(
                    "external verifier rejected verification request".into(),
                ))
            }
            Ok((status, _)) => {
                let error = DomainError::ServiceUnavailable(format!(
                    "external verifier enqueue failed with HTTP {status}"
                ));
                if status < 500 {
                    return Err(error);
                }
                error
            }
            Err(error) => error,
        };
        // A lost response or proxy failure can hide a successful enqueue. Only
        // acknowledge it if the verifier confirms the original request binding.
        match self.probe_trusted_status(request).await {
            Ok(_) => Ok("enqueued".into()),
            Err(_) => Err(error),
        }
    }
}

#[async_trait]
impl ExternalVerifierApi for HttpExternalVerifier {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.config
            .trusted
            .as_ref()
            .map(|cfg| (cfg.capability.as_str(), cfg.environment_id.as_str()))
    }

    fn preflight_replan_payload(&self, payload: &VerifierLeanPayload) -> Result<(), DomainError> {
        let cfg = self.trusted()?;
        if let Some(local) = &cfg.same_host_plans {
            return plans::encode_same_host_lean_plan(local, payload).map(drop);
        }
        check_lean_body_size(&lean_enqueue_body(cfg, payload)?)
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        // Draft jobs (`lean4:l1-draft`) always travel via data-only `/v1/enqueue-lean`
        // so they enter the unified server's in-memory draft queue instead of disk plans.
        if payload.request.capability != "lean4:l1-draft" {
            if let Some(local_plans) = &cfg.same_host_plans {
                let plan_path = write_same_host_lean_plan(local_plans, payload).await?;
                match self.enqueue_trusted_request(&payload.request).await {
                    Ok(status) => return Ok(status),
                    Err(err) => {
                        // Only delete immediately when the verifier definitively
                        // rejected the request. On ambiguous failure, keep
                        // `plan_path` for worker execution / periodic GC (`C-048`).
                        if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_)) {
                            remove_same_host_plan(plan_path).await;
                        }
                        return Err(err);
                    }
                }
            }
        }
        let body = lean_enqueue_body(cfg, payload)?;
        self.post_enqueue("enqueue-lean", &payload.request, &body)
            .await
    }

    async fn enqueue_trusted_runner(
        &self,
        payload: &VerifierRunnerPayload,
    ) -> Result<String, DomainError> {
        runner::enqueue_trusted_runner(self, payload).await
    }

    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        let body = serde_json::to_value(request)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        self.post_enqueue("enqueue", request, &body).await
    }

    fn lean_replay_scope(&self) -> Value {
        let Some(cfg) = &self.config.trusted else {
            return Value::Null;
        };
        let plan = cfg.same_host_plans.as_ref().map(|p| {
            json!([
                p.revision,
                p.toolchain,
                p.manifest_sha256,
                p.timeout_secs,
                p.memory_mb
            ])
        });
        json!([cfg.worker_id, cfg.required_modules, plan])
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        let result = self.probe_trusted_status(request).await;
        if matches!(result, Err(DomainError::NotFound(_))) {
            if let Some(local_plans) = &self.trusted()?.same_host_plans {
                remove_same_host_plan(same_host_plan_path(
                    &local_plans.plans_dir,
                    &request.request_id,
                ))
                .await;
            }
        }
        result
    }

    async fn probe_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        let cfg = self.trusted()?;
        let (status, reply) = self
            .post_json(
                &format!("{}/v1/status", cfg.url),
                &cfg.submit_token,
                &json!({ "request_id": request.request_id }),
            )
            .await?;
        match status {
            200 => {}
            404 => {
                return Err(DomainError::NotFound(
                    "external verifier request not found".into(),
                ));
            }
            _ => {
                return Err(DomainError::ServiceUnavailable(format!(
                    "external verifier status failed with HTTP {status}"
                )));
            }
        }
        let mut keys = Vec::with_capacity(1 + cfg.fallback_receipt_keys.len());
        keys.push(cfg.receipt_key.as_str());
        for fallback in &cfg.fallback_receipt_keys {
            keys.push(fallback.as_str());
        }
        let parsed = verify_signed_status(&reply, request, &keys, &cfg.worker_id)?;
        if matches!(
            parsed,
            TrustedJobStatus::Completed { .. }
                | TrustedJobStatus::DraftCompleted { .. }
                | TrustedJobStatus::Exhausted
                | TrustedJobStatus::ExhaustedWithDetails { .. }
        ) {
            if let Some(local_plans) = &cfg.same_host_plans {
                remove_same_host_plan(same_host_plan_path(
                    &local_plans.plans_dir,
                    &request.request_id,
                ))
                .await;
            }
        }
        Ok(parsed)
    }

    async fn sweep_stale_same_host_plans(
        &self,
        max_age: Duration,
        protected: BTreeSet<String>,
    ) -> usize {
        let Some(plans_dir) = self
            .config
            .trusted
            .as_ref()
            .and_then(|cfg| cfg.same_host_plans.as_ref())
            .map(|local| local.plans_dir.clone())
        else {
            return 0;
        };
        let scan_dir = plans_dir.clone();
        let Ok((scan, protected)) = tokio::task::spawn_blocking(move || {
            let protected_paths = protected
                .iter()
                .map(|id| same_host_plan_path(&scan_dir, id))
                .collect();
            let scan = scan_stale_same_host_plans_sync(&scan_dir, max_age, &protected_paths);
            (scan, protected)
        })
        .await
        else {
            return 0;
        };
        let mut removed = scan.removed_immediately;
        for (path, request) in scan.candidates {
            // Ignore a mismatched duplicate file too: polling a terminal
            // request can remove the canonical plan as a side effect.
            if protected.contains(&request.request_id) {
                continue;
            }
            let terminal_or_missing = match self.probe_trusted_status(&request).await {
                Err(DomainError::NotFound(_)) => true,
                Ok(
                    TrustedJobStatus::Completed { .. }
                    | TrustedJobStatus::DraftCompleted { .. }
                    | TrustedJobStatus::Exhausted
                    | TrustedJobStatus::ExhaustedWithDetails { .. },
                ) => true,
                Ok(TrustedJobStatus::Pending { .. }) | Err(_) => false,
            };
            if terminal_or_missing {
                let expected = same_host_plan_path(&plans_dir, &request.request_id);
                if path != expected {
                    if remove_same_host_plan(path).await {
                        removed += 1;
                    }
                } else if !path.exists() || remove_same_host_plan(path).await {
                    removed += 1;
                }
            }
        }
        removed
    }
}

#[cfg(test)]
pub(crate) mod tests;
