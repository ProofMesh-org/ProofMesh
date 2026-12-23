//! HTTP client, same-host plan writer, and HMAC-SHA256 receipt verifier for
//! external `ProofMesh-Verifier` (`pm-verifier-server` + `pm-draft-server`).

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use pm_domain::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SIGNING_DOMAIN: &[u8] = b"pm-verifier-v1\n";
const MAX_RESPONSE_BYTES: usize = 262_144;
/// Matches `pm-worker::service::plan::MAX_PLAN_BYTES` (2 MiB total JSON plan).
pub const MAX_SAME_HOST_PLAN_BYTES: usize = 2 * 1024 * 1024;
/// Conservative source cap leaving headroom under `pm-draft-server`'s 128 KiB
/// `DefaultBodyLimit` after JSON escaping and `signatures` framing.
pub const DRAFT_MAX_SOURCE_BYTES: usize = 110 * 1024;
static PLAN_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
            .field("same_host_plans", &self.same_host_plans)
            .finish()
    }
}

/// Configuration for the loopback volunteer `pm-draft-server` (`:8792`).
#[derive(Clone, PartialEq, Eq)]
pub struct DraftVerifierConfig {
    pub url: String,
    pub submit_token: String,
}

impl fmt::Debug for DraftVerifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DraftVerifierConfig")
            .field("url", &self.url)
            .field("submit_token", &"[REDACTED]")
            .finish()
    }
}

/// Combined external verifier configuration held by `HostConfig`.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalVerifierConfig {
    pub trusted: Option<TrustedVerifierConfig>,
    pub draft: Option<DraftVerifierConfig>,
    pub reconcile_interval: Duration,
}

impl fmt::Debug for ExternalVerifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalVerifierConfig")
            .field("trusted", &self.trusted)
            .field("draft", &self.draft)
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
}

/// Reconciled status of a trusted `pm-verifier-server` job after HMAC and
/// 11-field binding verification.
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
    Exhausted,
}

/// Reconciled status of a transient `pm-draft-server` volunteer job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftJobStatus {
    Pending,
    Completed {
        outcome: String,
        failure_class: Option<String>,
        detail: Option<String>,
    },
    ExpiredOrLost,
}

#[async_trait]
pub trait ExternalVerifierApi: Send + Sync {
    fn trusted_scope(&self) -> Option<(&str, &str)>;
    fn has_draft(&self) -> bool;

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError>;

    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError>;

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError>;

    async fn submit_draft(
        &self,
        source: &str,
        signatures: &[String],
        allow_sorry: bool,
    ) -> Result<String, DomainError>;

    async fn poll_draft_status(&self, request_id: &str) -> Result<DraftJobStatus, DomainError>;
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

/// Validates loopback-only HTTP origins required for `pm-draft-server`
/// (`/internal/drafts` must never transmit `PM_DRAFT_SUBMIT_TOKEN` off-host).
pub fn validate_loopback_http_origin(raw: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(raw).map_err(|_| format!("invalid draft verifier URL {raw:?}"))?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if url.scheme() != "http"
        || !local
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "PM_DRAFT_URL must be a loopback HTTP origin (http://127.0.0.1:... or http://[::1]:...), got {raw:?}"
        ));
    }
    Ok(url.origin().ascii_serialization())
}

pub fn is_valid_verifier_identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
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
        "exhausted" if view["signed"].is_null() => return Ok(TrustedJobStatus::Exhausted),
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
    if fields.len() != 11
        || !fields.iter().all(|(k, v)| receipt.get(k) == Some(v))
        || receipt["worker_id"].as_str() != Some(expected_worker_id)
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
        ("passed", true, None) => super::is_lean_l1_capability(&expected_request.capability),
        ("failed", true, Some("proof_rejected")) => false,
        ("not_run", false, None)
        | ("infra_fault", _, Some("resource_limit" | "timeout" | "environment")) => false,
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

fn same_host_plan_path(plans_dir: &Path, request_id: &str) -> PathBuf {
    let file_name = format!(
        "{}.json",
        hex::encode(Sha256::digest(request_id.as_bytes()))
    );
    plans_dir.join(file_name)
}

fn write_same_host_lean_plan_sync(
    cfg: &SameHostPlanConfig,
    payload: &VerifierLeanPayload,
) -> Result<PathBuf, DomainError> {
    if !is_safe_abs_path(&cfg.plans_dir) {
        return Err(DomainError::Internal(
            "invalid same-host plans directory".into(),
        ));
    }
    const MATHLIB_MIN_MEMORY_MB: u32 = 8192;
    let requires_mathlib = payload
        .allowed_imports
        .iter()
        .any(|m| m == "Mathlib" || m.starts_with("Mathlib."));
    let memory_mb = if requires_mathlib {
        cfg.memory_mb.max(MATHLIB_MIN_MEMORY_MB)
    } else {
        cfg.memory_mb
    };
    let mut plan = json!({
        "request": payload.request,
        "source": payload.source,
        "signatures": payload.signatures,
        "allowed_imports": payload.allowed_imports,
        "lean": cfg.lean,
        "directory": cfg.directory,
        "revision": cfg.revision,
        "toolchain": cfg.toolchain,
        "manifest_sha256": cfg.manifest_sha256,
        "timeout_secs": cfg.timeout_secs,
        "memory_mb": memory_mb,
    });
    if let Some(lake) = &cfg.lake {
        plan["lake"] = json!(lake);
    }
    if let Some(target_module) = &payload.target_module {
        plan["target_module"] = json!(target_module);
    }
    let mut bytes = serde_json::to_vec(&plan)
        .map_err(|err| DomainError::Internal(format!("serialize lean plan: {err}")))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_SAME_HOST_PLAN_BYTES {
        return Err(DomainError::BadRequest(format!(
            "assembled same-host Lean plan exceeds {MAX_SAME_HOST_PLAN_BYTES} bytes"
        )));
    }

    let final_path = same_host_plan_path(&cfg.plans_dir, &payload.request.request_id);
    let file_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("plan.json");
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (temp_path, mut file) = loop {
        let seq = PLAN_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = cfg
            .plans_dir
            .join(format!(".{file_name}.tmp-{pid}-{nanos}-{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o640);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(DomainError::ServiceUnavailable(format!(
                    "failed to stage same-host plan: {err}"
                )));
            }
        }
    };
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(DomainError::ServiceUnavailable(format!(
            "failed to write same-host plan: {err}"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Apply 0o640 explicitly so a restrictive process umask (e.g. systemd
        // `UMask=0077`) does not block a shared-group `pm-worker` UID from
        // reading the staged plan file.
        if let Err(err) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o640)) {
            let _ = fs::remove_file(&temp_path);
            return Err(DomainError::ServiceUnavailable(format!(
                "failed to set same-host plan permissions: {err}"
            )));
        }
    }
    if let Err(err) = fs::rename(&temp_path, &final_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(DomainError::ServiceUnavailable(format!(
            "failed to commit same-host plan: {err}"
        )));
    }
    Ok(final_path)
}

async fn write_same_host_lean_plan(
    cfg: &SameHostPlanConfig,
    payload: &VerifierLeanPayload,
) -> Result<PathBuf, DomainError> {
    let cfg = cfg.clone();
    let payload = payload.clone();
    tokio::task::spawn_blocking(move || write_same_host_lean_plan_sync(&cfg, &payload))
        .await
        .map_err(|err| DomainError::Internal(format!("same-host plan task failed: {err}")))?
}

async fn remove_same_host_plan(path: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = fs::remove_file(path);
    })
    .await;
}

/// Production HTTP client for `pm-verifier-server` and `pm-draft-server`.
pub struct HttpExternalVerifier {
    http: reqwest::Client,
    config: ExternalVerifierConfig,
}

impl HttpExternalVerifier {
    pub fn new(config: ExternalVerifierConfig) -> Result<Self, String> {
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

    fn draft(&self) -> Result<&DraftVerifierConfig, DomainError> {
        self.config.draft.as_ref().ok_or_else(|| {
            DomainError::ServiceUnavailable("volunteer draft verifier is not configured".into())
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
        if let Ok(err_bytes) = Self::read_bounded_bytes(resp, 4096).await {
            let snippet = String::from_utf8_lossy(&err_bytes);
            tracing::warn!(status, body = %snippet.chars().take(256).collect::<String>(), "external verifier non-success response");
        }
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
        match self.poll_trusted_status(request).await {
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

    fn has_draft(&self) -> bool {
        self.config.draft.is_some()
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        if let Some(local_plans) = &cfg.same_host_plans {
            let plan_path = write_same_host_lean_plan(local_plans, payload).await?;
            match self.enqueue_trusted_request(&payload.request).await {
                Ok(status) => return Ok(status),
                Err(err) => {
                    remove_same_host_plan(plan_path).await;
                    return Err(err);
                }
            }
        }
        let body = serde_json::to_value(payload)
            .map_err(|err| DomainError::Internal(format!("serialize lean payload: {err}")))?;
        self.post_enqueue("enqueue-lean", &payload.request, &body)
            .await
    }

    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        let body = serde_json::to_value(request)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        self.post_enqueue("enqueue", request, &body).await
    }

    async fn poll_trusted_status(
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
                if let Some(local_plans) = &cfg.same_host_plans {
                    remove_same_host_plan(same_host_plan_path(
                        &local_plans.plans_dir,
                        &request.request_id,
                    ))
                    .await;
                }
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
            TrustedJobStatus::Completed { .. } | TrustedJobStatus::Exhausted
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

    async fn submit_draft(
        &self,
        source: &str,
        signatures: &[String],
        allow_sorry: bool,
    ) -> Result<String, DomainError> {
        let cfg = self.draft()?;
        let body = json!({
            "source": source,
            "signatures": signatures,
            "allow_sorry": allow_sorry,
        });
        let (status, reply) = self
            .post_json(
                &format!("{}/internal/drafts", cfg.url),
                &cfg.submit_token,
                &body,
            )
            .await?;
        match status {
            200..=202 => reply["request_id"]
                .as_str()
                .filter(|id| is_valid_verifier_identifier(id))
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    DomainError::Internal("draft verifier returned invalid request_id".into())
                }),
            400 | 413 | 422 => Err(DomainError::BadRequest(format!(
                "volunteer draft verifier rejected draft (HTTP {status})"
            ))),
            _ => Err(DomainError::ServiceUnavailable(format!(
                "volunteer draft verifier submit failed with HTTP {status}"
            ))),
        }
    }

    async fn poll_draft_status(&self, request_id: &str) -> Result<DraftJobStatus, DomainError> {
        if !is_valid_verifier_identifier(request_id) {
            return Err(DomainError::Internal(
                "invalid stored draft request_id".into(),
            ));
        }
        let cfg = self.draft()?;
        let resp = self
            .http
            .get(format!("{}/internal/drafts/{request_id}", cfg.url))
            .bearer_auth(&cfg.submit_token)
            .send()
            .await
            .map_err(|_| {
                DomainError::ServiceUnavailable("volunteer draft verifier unreachable".into())
            })?;
        match resp.status().as_u16() {
            200 => {
                let body = Self::read_bounded_json(resp).await?;
                if body["pending"].as_bool() == Some(true) {
                    Ok(DraftJobStatus::Pending)
                } else if let Some(outcome) = body["outcome"].as_str() {
                    let failure_class = body["failure_class"].as_str().map(ToOwned::to_owned);
                    let detail = body["detail"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    Ok(DraftJobStatus::Completed {
                        outcome: outcome.to_owned(),
                        failure_class,
                        detail,
                    })
                } else {
                    Err(DomainError::Internal(
                        "volunteer draft verifier returned unexpected status body".into(),
                    ))
                }
            }
            404 => Ok(DraftJobStatus::ExpiredOrLost),
            code => Err(DomainError::ServiceUnavailable(format!(
                "volunteer draft verifier status failed with HTTP {code}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
