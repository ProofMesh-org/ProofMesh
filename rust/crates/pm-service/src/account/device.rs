//! GitHub device-flow orchestration (`/auth/github/device/*` + account read) —
//! ported from `proofmesh/device_auth.py` (@c290de4^, #416 E).
//!
//! Unlike [`super::GitHubAccountService`] (pure DB + token issuing), the device
//! flow talks to GitHub over HTTP: `device/code` → `oauth/access_token`
//! (device grant) → `api.github.com/user`. The outbound client is injected as
//! [`GitHubDeviceApi`] so tests run against a mock.
//!
//! Security red lines kept from the Python contract:
//! - only digests of tokens are stored (never plaintext);
//! - the setup session is single-use (deleted after a successful activate);
//! - the `available_roles` grant gate cannot be bypassed;
//! - `enrollment_token` is a deterministic HMAC derivation that must match the
//!   client's Python `json.dumps` byte-for-byte (cross-repo contract, pinned by
//!   the golden vectors in `tests` below and by `ProofMesh-client/contract/
//!   device-token-vectors.json`).

#[path = "device_actions.rs"]
mod actions;
use super::{base64url_no_pad, sha256_hex, SecretGenerator, SystemSecretGenerator};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::{
    validate_member_roles, DeviceActivateSpec, DeviceEnrollment, DevicePollOutcome,
    DeviceStartOutcome, DomainError, GitHubAccountRead, IssuedDevice, GITHUB_DEVICE_TOKEN_PREFIX,
    GITHUB_DEVICE_TOKEN_VERSION, GITHUB_SETUP_SESSION_TTL_SECS, GITHUB_SETUP_TOKEN_PREFIX,
    VERIFIER_DEVICE_ROLES,
};
use serde_json::Value;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Python `json.dumps` byte-exact context serialization (the enrollment_token
// critical path: serde_json's default output would break every device login).
// ---------------------------------------------------------------------------

/// Escape one string exactly like CPython `json.dumps(..., ensure_ascii=True)`:
/// `\"` `\\` and the short forms `\b \f \n \r \t`; every other code point below
/// `0x20` and every non-ASCII code point as lowercase `\uXXXX`; non-BMP
/// characters as a UTF-16 surrogate pair (Python escapes code points, not
/// UTF-8 bytes).
fn push_py_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        let cp = ch as u32;
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _c if cp < 0x20 => out.push_str(&format!("\\u{cp:04x}")),
            // Python's ensure_ascii keeps exactly \x20-\x7e raw (0x7f DEL is escaped).
            c if cp < 0x7f => out.push(c),
            _c if cp < 0x10000 => out.push_str(&format!("\\u{cp:04x}")),
            _c => {
                let v = cp - 0x10000;
                let high = 0xd800 + (v >> 10);
                let low = 0xdc00 + (v & 0x3ff);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
}

/// Byte-exact reproduction of `json.dumps(items)` for a list of strings:
/// `", "` item separator (with the space), ASCII-only output with `\uXXXX`
/// escapes, lowercase hex digits.
pub fn py_dumps_string_list(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('"');
        push_py_escaped(&mut out, item);
        out.push('"');
    }
    out.push(']');
    out
}

/// Derive the device secret from the one-time high-entropy enrollment bearer
/// (`device_auth.enrollment_token`): `pm_device_` + urlsafe-base64 (no padding)
/// of `HMAC-SHA256(key=setup, msg=json(["proofmesh-device-v1", role, name]))`.
///
/// The client recomputes the same value locally and compares (cross-repo
/// contract); the context serialization must stay byte-identical to Python
/// `json.dumps`, which is why [`py_dumps_string_list`] exists instead of
/// serde_json.
pub fn enrollment_token(setup: &str, role: &str, name: &str) -> String {
    type HmacSha256 = Hmac<Sha256>;
    let context = py_dumps_string_list(&["proofmesh-device-v1", role, name]);
    let mut mac =
        HmacSha256::new_from_slice(setup.as_bytes()).expect("HMAC accepts any key length");
    mac.update(context.as_bytes());
    let digest = mac.finalize().into_bytes();
    format!("{GITHUB_DEVICE_TOKEN_PREFIX}{}", base64url_no_pad(&digest))
}

/// Roles a member with `grants` may install as devices (`device_auth.available_roles`),
/// sorted. Mirrors the Python set algebra exactly, including the
/// `trusted_verifier`-only-via-admin quirk.
pub use pm_domain::available_roles;

fn printable_name(value: &str) -> bool {
    // Python str.isprintable() excludes Other and Separator except ASCII space.
    static NONPRINTABLE: std::sync::OnceLock<regex_automata::meta::Regex> =
        std::sync::OnceLock::new();
    !NONPRINTABLE
        .get_or_init(|| {
            regex_automata::meta::Regex::new(r"[\p{C}\p{Z}&&[^ ]]").expect("valid category pattern")
        })
        .is_match(value)
}

// ---------------------------------------------------------------------------
// GitHub device API client (outbound; trait-injected for tests)
// ---------------------------------------------------------------------------

/// GitHub's reply to `login/device/code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubDeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: i64,
}

/// GitHub's reply to the device-grant `login/oauth/access_token` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubTokenExchange {
    /// `error: authorization_pending` — keep polling.
    Pending,
    /// `error: slow_down` — poll less often.
    SlowDown,
    /// An access token was issued.
    Token(String),
    /// Anything else without a token (expired, denied, ...).
    Denied,
}

/// A validated `api.github.com/user` profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubProfile {
    pub id: i64,
    pub login: String,
}

/// Outbound failure taxonomy mapped from the Python exception shape:
/// `Unavailable` ← `ConnectionError` (503), `DeviceFlowDisabled` ←
/// `ValueError("Enable Device Flow ...")` (400), `InvalidProfile` ←
/// `PermissionError("invalid GitHub profile")` (403).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubApiError {
    Unavailable,
    DeviceFlowDisabled,
    InvalidProfile,
}

impl fmt::Display for GitHubApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unavailable => "GitHub device authorization unavailable",
            Self::DeviceFlowDisabled => "Enable Device Flow in the Host GitHub App",
            Self::InvalidProfile => "invalid GitHub profile",
        };
        f.write_str(message)
    }
}

impl std::error::Error for GitHubApiError {}

fn map_api_error(error: GitHubApiError) -> DomainError {
    match error {
        GitHubApiError::Unavailable => DomainError::ServiceUnavailable(error.to_string()),
        GitHubApiError::DeviceFlowDisabled => DomainError::BadRequest(error.to_string()),
        GitHubApiError::InvalidProfile => DomainError::Forbidden(error.to_string()),
    }
}

/// The three outbound GitHub calls the device flow needs.
#[async_trait]
pub trait GitHubDeviceApi: Send + Sync {
    /// `POST https://github.com/login/device/code` (client_id only).
    async fn device_code(&self) -> Result<GitHubDeviceCode, GitHubApiError>;
    /// `POST https://github.com/login/oauth/access_token` (device grant).
    async fn exchange(&self, device_code: &str) -> Result<GitHubTokenExchange, GitHubApiError>;
    /// `GET https://api.github.com/user` with a Bearer access token.
    async fn profile(&self, access_token: &str) -> Result<GitHubProfile, GitHubApiError>;
}

/// Production [`GitHubDeviceApi`] over reqwest (rustls), 10s deadline per call
/// mirroring Python's `timeout=10`; any non-2xx, network or parse failure maps
/// to [`GitHubApiError::Unavailable`] exactly like Python's
/// `except (OSError, ValueError) -> ConnectionError`.
pub struct GitHubDeviceHttpClient {
    http: reqwest::Client,
    pub(super) client_id: String,
}

impl GitHubDeviceHttpClient {
    pub fn new(client_id: impl Into<String>) -> Result<Self, GitHubApiError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| GitHubApiError::Unavailable)?;
        Ok(Self {
            http,
            client_id: client_id.into(),
        })
    }

    pub(super) async fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> Result<Value, GitHubApiError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .form(form)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        Self::read_json(response).await
    }

    async fn read_json(mut response: reqwest::Response) -> Result<Value, GitHubApiError> {
        const LIMIT: usize = 64 * 1024;
        if !response.status().is_success()
            || response.content_length().is_some_and(|n| n > LIMIT as u64)
        {
            return Err(GitHubApiError::Unavailable);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?
        {
            if chunk.len() > LIMIT - bytes.len() {
                return Err(GitHubApiError::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| GitHubApiError::Unavailable)
    }
}

#[async_trait]
impl GitHubDeviceApi for GitHubDeviceHttpClient {
    async fn device_code(&self) -> Result<GitHubDeviceCode, GitHubApiError> {
        let value = self
            .post_form(
                "https://github.com/login/device/code",
                &[("client_id", self.client_id.as_str())],
            )
            .await?;
        // Python: all(result.get(k) for k in (...)) — truthy, so empty strings
        // and zero integers count as "Device Flow not enabled".
        let device_code = value
            .get("device_code")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let user_code = value
            .get("user_code")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let expires_in = value
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|value| *value != 0);
        let interval = value
            .get("interval")
            .and_then(Value::as_i64)
            .filter(|value| *value != 0);
        match (device_code, user_code, expires_in, interval) {
            (Some(device_code), Some(user_code), Some(expires_in), Some(interval)) => {
                Ok(GitHubDeviceCode {
                    device_code: device_code.to_string(),
                    user_code: user_code.to_string(),
                    expires_in,
                    interval,
                })
            }
            _ => Err(GitHubApiError::DeviceFlowDisabled),
        }
    }

    async fn exchange(&self, device_code: &str) -> Result<GitHubTokenExchange, GitHubApiError> {
        let value = self
            .post_form(
                "https://github.com/login/oauth/access_token",
                &[
                    ("client_id", self.client_id.as_str()),
                    ("device_code", device_code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )
            .await?;
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            match error {
                "authorization_pending" => return Ok(GitHubTokenExchange::Pending),
                "slow_down" => return Ok(GitHubTokenExchange::SlowDown),
                _ => {}
            }
        }
        match value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            Some(token) => Ok(GitHubTokenExchange::Token(token.to_string())),
            None => Ok(GitHubTokenExchange::Denied),
        }
    }

    async fn profile(&self, access_token: &str) -> Result<GitHubProfile, GitHubApiError> {
        let response = self
            .http
            .get("https://api.github.com/user")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        let value = Self::read_json(response).await?;
        // Python: type(uid) is int and 0 < uid < 2**63 and login is a non-empty str.
        // i64 covers (0, 2^63); as_i64 rejects floats and out-of-range values.
        let id = value.get("id").and_then(Value::as_i64).filter(|id| *id > 0);
        let login = value
            .get("login")
            .and_then(Value::as_str)
            .filter(|login| !login.is_empty());
        match (id, login) {
            (Some(id), Some(login)) => Ok(GitHubProfile {
                id,
                login: login.to_string(),
            }),
            _ => Err(GitHubApiError::InvalidProfile),
        }
    }
}

// ---------------------------------------------------------------------------
// Device-flow orchestration service
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct GitHubDeviceFlowService<R> {
    repo: R,
    members: pm_domain::LegacyMembers,
    stale: f64,
    github: Arc<dyn GitHubDeviceApi>,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R> GitHubDeviceFlowService<R>
where
    R: AccountAdminRepository + AuthRepository,
{
    pub fn new(repo: R, github: Arc<dyn GitHubDeviceApi>) -> Self {
        Self {
            repo,
            members: Default::default(),
            stale: 90.,
            github,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    /// `POST /auth/github/device/start` — stateless proxy of GitHub's
    /// device/code; the Host stores nothing (GitHub holds the device state).
    pub async fn device_start(&self) -> Result<DeviceStartOutcome, DomainError> {
        let code = self.github.device_code().await.map_err(map_api_error)?;
        Ok(DeviceStartOutcome {
            device_code: code.device_code,
            user_code: code.user_code,
            expires_in: code.expires_in,
            interval: code.interval,
        })
    }

    /// `POST /auth/github/device/poll` — device-grant exchange; on approval
    /// issues the one-time `pm_setup_` bearer and stores a 15-minute session.
    pub async fn device_poll(
        &self,
        device_code: &str,
        now: f64,
    ) -> Result<DevicePollOutcome, DomainError> {
        // Python: string(code, "device_code", 512) — non-blank, ≤512 UTF-8 bytes.
        if device_code.trim().is_empty() || device_code.len() > 512 {
            return Err(DomainError::BadRequest(
                "invalid device_code (maximum 512 bytes)".into(),
            ));
        }
        match self
            .github
            .exchange(device_code)
            .await
            .map_err(map_api_error)?
        {
            GitHubTokenExchange::Pending => Ok(DevicePollOutcome::Pending),
            GitHubTokenExchange::SlowDown => Ok(DevicePollOutcome::SlowDown),
            GitHubTokenExchange::Denied => Err(DomainError::Forbidden(
                "GitHub authorization expired or denied".into(),
            )),
            GitHubTokenExchange::Token(access_token) => {
                // The client validates the profile (id in (0, 2^63), non-empty
                // login) and reports InvalidProfile, matching Python's
                // PermissionError("invalid GitHub profile").
                let profile = self
                    .github
                    .profile(&access_token)
                    .await
                    .map_err(map_api_error)?;
                let setup = format!(
                    "{GITHUB_SETUP_TOKEN_PREFIX}{}",
                    self.secrets.token_urlsafe(32)?
                );
                self.repo
                    .create_github_session(
                        &sha256_hex(&setup),
                        profile.id,
                        &profile.login,
                        now,
                        now + GITHUB_SETUP_SESSION_TTL_SECS,
                    )
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(DevicePollOutcome::Approved {
                    setup_token: setup,
                    device_token_version: GITHUB_DEVICE_TOKEN_VERSION,
                })
            }
        }
    }

    /// `POST /auth/github/device/activate` — enroll 1..3 role-scoped devices
    /// with a one-time `pm_setup_` bearer; returns `issued[role]` per device.
    ///
    /// Session consumption, grant recheck, device replacement and audit
    /// commit together. Plaintext credentials stay in this service.
    pub async fn activate_devices(
        &self,
        bearer: &str,
        devices: &[DeviceActivateSpec],
        now: f64,
    ) -> Result<BTreeMap<String, IssuedDevice>, DomainError> {
        // Python raises PermissionError before touching devices.
        if !bearer.starts_with(GITHUB_SETUP_TOKEN_PREFIX) {
            return Err(DomainError::Forbidden("device sign-in required".into()));
        }
        if devices.is_empty() || devices.len() > 3 {
            return Err(DomainError::BadRequest(
                "select one to three device roles".into(),
            ));
        }
        let session_hash = sha256_hex(bearer);
        let session = self
            .repo
            .github_session(&session_hash, now)
            .await
            .map_err(DataError::into_domain)?;
        // Python: identity = github_auth.identity(session_row); a missing or
        // role-less session yields identity None, which the per-spec gate turns
        // into "team membership does not grant the selected role" (403) — NOT
        // "session expired". Invalid role lists raise ValueError (400).
        let identity = session
            .as_ref()
            .and_then(|s| s.member.as_ref())
            .filter(|m| !m.roles.is_empty())
            .map(|m| {
                validate_member_roles(&m.roles, None)
                    .map(|(_primary, roles)| (m.member_id.clone(), roles))
            })
            .transpose()?;

        // Validation pass (mirrors the Python per-spec order: name shape →
        // printability/identity/role gate → duplicate role).
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for spec in devices {
            // Python: string(spec.get("name"), "device name", 128).
            if spec.name.trim().is_empty() || spec.name.len() > 128 {
                return Err(DomainError::BadRequest(
                    "invalid device name (maximum 128 bytes)".into(),
                ));
            }
            let printable = printable_name(&spec.name);
            let granted = identity
                .as_ref()
                .is_some_and(|(_, roles)| available_roles(roles).contains(&spec.role));
            if !printable || !granted {
                return Err(DomainError::Forbidden(
                    "team membership does not grant the selected role".into(),
                ));
            }
            // Python: duplicate role, or a second verifier device alongside
            // the first (the two verifier roles are mutually exclusive).
            let duplicate_verifier = VERIFIER_DEVICE_ROLES.contains(&spec.role.as_str())
                && seen
                    .iter()
                    .any(|r| VERIFIER_DEVICE_ROLES.contains(&r.as_str()));
            if seen.contains(&spec.role) || duplicate_verifier {
                return Err(DomainError::BadRequest("duplicate device role".into()));
            }
            seen.insert(spec.role.clone());
        }

        let (member_id, _) = identity.expect("validated member");
        let member = session
            .as_ref()
            .and_then(|s| s.member.as_ref())
            .expect("validated session");
        let mut issued = BTreeMap::new();
        let mut enrollments = Vec::with_capacity(devices.len());
        for spec in devices {
            let token = enrollment_token(bearer, &spec.role, &spec.name);
            enrollments.push(DeviceEnrollment {
                role: spec.role.clone(),
                name: spec.name.clone(),
                token_hash: sha256_hex(&token),
            });
            issued.insert(
                spec.role.clone(),
                IssuedDevice {
                    token,
                    member_id: member_id.clone(),
                    role: spec.role.clone(),
                },
            );
        }
        self.repo
            .activate_github_devices(&session_hash, member, &enrollments, now)
            .await
            .map_err(|error| match error {
                DataError::InvalidGitHubSession => DomainError::Forbidden(
                    "team membership does not grant the selected role".into(),
                ),
                other => other.into_domain(),
            })?;
        Ok(issued)
    }

    pub async fn account_read(
        &self,
        bearer: &str,
        now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        let session = self
            .repo
            .github_session(&sha256_hex(bearer), now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::Forbidden("GitHub session expired".into()))?;
        // Python: roles == "[]" (raw JSON) → membership removed. An unbound
        // session (no member row) is legal here: member_id stays null and the
        // client offers the join flow.
        let (member_id, roles) = match &session.member {
            None => (None, Vec::new()),
            Some(member) if member.roles.is_empty() => {
                return Err(DomainError::Forbidden("team membership was removed".into()));
            }
            Some(member) => {
                let mut sorted = member.roles.clone();
                sorted.sort();
                (Some(member.member_id.clone()), sorted)
            }
        };
        let pending = self
            .repo
            .github_request_member(session.github_id)
            .await
            .map_err(DataError::into_domain)?;
        let devices = self
            .repo
            .list_github_devices(session.github_id)
            .await
            .map_err(DataError::into_domain)?;
        let (work, verifier_history) = match &member_id {
            Some(member) => self
                .repo
                .github_activity(
                    member,
                    bearer.starts_with(GITHUB_SETUP_TOKEN_PREFIX),
                    now,
                    self.stale,
                )
                .await
                .map_err(DataError::into_domain)?,
            None => (pm_domain::empty_github_work(), vec![]),
        };
        Ok(GitHubAccountRead {
            work,
            verifier_history,
            verifier_mode: "remote".into(),
            github_id: session.github_id,
            login: session.login,
            member_id,
            roles,
            pending,
            devices,
        })
    }

    /// `device_auth.device_identity`: the authentication basis of a
    /// `pm_device_` token (worker heartbeat/claim). Returns
    /// `(role, member_id)` only while the device role is still granted by the
    /// member's current roles; a device whose role left `available_roles`
    /// stops authenticating.
    pub async fn device_identity(
        &self,
        token_hash: &str,
    ) -> Result<Option<(String, String)>, DomainError> {
        let Some(device) = self
            .repo
            .github_device(token_hash)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        // Python LEFT JOINs members and json.loads(row["roles"]); a device
        // without a member row cannot authenticate (fail closed here).
        let Some(member) = device.member else {
            return Ok(None);
        };
        let allowed = available_roles(&member.roles).contains(&device.role);
        Ok(allowed.then_some((device.role, member.member_id)))
    }
}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
