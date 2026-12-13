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
mod tests {
    use super::*;
    use pm_data::mock::account::{MockGitHubDeviceRow, MockGitHubSessionRow};
    use pm_data::MockAccountRepo;
    use pm_domain::GitHubMemberRecord;

    // -------------------------------------------------------------------------
    // Golden vectors. The first two are verbatim from the cross-repo contract
    // ProofMesh-client/contract/device-token-vectors.json (computed by Python
    // json.dumps + hmac). The remaining four pin the serialization corners the
    // contract file does not cover: non-BMP surrogate pairs, quote/backslash/
    // tab/é escaping, C0 control escaping, and the empty name.
    // -------------------------------------------------------------------------

    #[test]
    fn enrollment_token_matches_python_golden_vectors() {
        // contract/device-token-vectors.json vectors[0]
        assert_eq!(
            enrollment_token("pm_setup_test", "prover", "laptop"),
            "pm_device_-eIdfUYPEaP5PVKkAuXeY-kPdo0EGNhRDxKDn6Z8gF8"
        );
        // contract/device-token-vectors.json vectors[1]
        assert_eq!(
            enrollment_token("pm_setup_test", "draft_verifier", "gpu-box"),
            "pm_device_DVKYNsgvmUlSV-QggTQIg-Ap16xxLmFYMsjh4h-n2Bc"
        );
        // Non-BMP device name: Python escapes it as a UTF-16 surrogate pair.
        assert_eq!(
            enrollment_token("pm_setup_测试密钥abc", "prover", "中文设备🐟"),
            "pm_device_EcBVWAQNoaIvw8rYnF_Yfs157BXs2gIjldPPE2qJHhA"
        );
        // Quote/backslash/tab/latin-1 escaping (lowercase \u00e9).
        assert_eq!(
            enrollment_token("pm_setup_test", "prover", "a\"b\\c\tdé"),
            "pm_device_AjkhTRIE628UHRtUEqxzM24ahnUdXiwQv1uIiQdSnME"
        );
        // C0 control escaping (\n short form, \u0000 for NUL).
        assert_eq!(
            enrollment_token("pm_setup_test", "planner", "x\ny\u{0}z"),
            "pm_device_KeFR8GkC8zUPIb3lCPL8e9hvTF5AnWZ1FEcNJn3izGY"
        );
        // Empty name.
        assert_eq!(
            enrollment_token("pm_setup_test", "prover", ""),
            "pm_device_bv_e0WpeNsn8IWEkfxeQGKwwDFGpCujC9TBmu5QIQP4"
        );
    }

    #[test]
    fn py_dumps_matches_python_json_dumps_contexts() {
        assert_eq!(
            py_dumps_string_list(&["proofmesh-device-v1", "prover", "中文设备🐟"]),
            "[\"proofmesh-device-v1\", \"prover\", \"\\u4e2d\\u6587\\u8bbe\\u5907\\ud83d\\udc1f\"]"
        );
        assert_eq!(
            py_dumps_string_list(&["proofmesh-device-v1", "prover", "a\"b\\c\tdé"]),
            "[\"proofmesh-device-v1\", \"prover\", \"a\\\"b\\\\c\\td\\u00e9\"]"
        );
        assert_eq!(
            py_dumps_string_list(&["proofmesh-device-v1", "planner", "x\ny\u{0}z"]),
            "[\"proofmesh-device-v1\", \"planner\", \"x\\ny\\u0000z\"]"
        );
        assert_eq!(
            py_dumps_string_list(&["proofmesh-device-v1", "prover", ""]),
            "[\"proofmesh-device-v1\", \"prover\", \"\"]"
        );
    }

    #[test]
    fn device_unicode_matches_python_boundaries() {
        assert_eq!(
            py_dumps_string_list(&["\u{ffff}\u{10000}"]),
            r#"["\uffff\ud800\udc00"]"#
        );
        assert!(printable_name("设备 📦"));
        for name in [
            "x\u{7f}",
            "x\u{ffff}",
            "x\u{200b}",
            "x\u{a0}",
            "x\n",
            "x\u{e000}",
        ] {
            assert!(!printable_name(name));
        }
    }

    #[test]
    fn client_rejects_redirects_and_oversized_responses() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = GitHubDeviceHttpClient::new("test").unwrap();
        for redirect in [true, false] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", server.local_addr().unwrap());
            let target = url.clone();
            let worker = std::thread::spawn(move || {
                let (mut conn, _) = server.accept().unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut buf = [0; 4096];
                let n = conn.read(&mut buf).unwrap();
                assert!(n > 0);
                if redirect {
                    write!(conn,"HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    drop(conn);
                    server.set_nonblocking(true).unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    assert!(server.accept().is_err());
                } else {
                    // Valid JSON without a declared length, beyond the streaming limit.
                    let body = serde_json::to_string(&"X".repeat(65536)).unwrap();
                    write!(conn, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").unwrap();
                }
            });
            let result = runtime.block_on(client.post_form(&url, &[("client_id", "test")]));
            worker.join().unwrap();
            assert_eq!(result, Err(GitHubApiError::Unavailable));
        }
    }

    #[test]
    fn available_roles_mirrors_python_set_algebra() {
        let roles = |grants: &[&str]| -> Vec<String> {
            available_roles(&grants.iter().map(|g| g.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(roles(&[]), Vec::<String>::new());
        assert_eq!(roles(&["prover"]), vec!["prover"]);
        assert_eq!(roles(&["planner"]), vec!["planner", "prover"]);
        // admin triggers every branch: planner+prover, draft_verifier, trusted_verifier.
        assert_eq!(
            roles(&["admin"]),
            vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
        );
        // verifier alone grants only draft_verifier; a trusted_verifier grant
        // passes through the intersection untouched (only admin *adds* it).
        assert_eq!(roles(&["verifier"]), vec!["draft_verifier"]);
        assert_eq!(
            roles(&["trusted_verifier"]),
            vec!["draft_verifier", "trusted_verifier"]
        );
        assert_eq!(
            roles(&["admin", "verifier"]),
            vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
        );
        assert_eq!(
            roles(&["prover", "draft_verifier"]),
            vec!["draft_verifier", "prover"]
        );
        // Unknown grants never leak into the output.
        assert_eq!(roles(&["bogus"]), Vec::<String>::new());
    }

    // -------------------------------------------------------------------------
    // Mock GitHub device API + deterministic secrets
    // -------------------------------------------------------------------------

    struct MockGitHubApi {
        code: Result<GitHubDeviceCode, GitHubApiError>,
        exchanges: Mutex<VecDeque<GitHubTokenExchange>>,
        profile: Result<GitHubProfile, GitHubApiError>,
        exchanged: Mutex<Vec<String>>,
    }

    impl Default for MockGitHubApi {
        fn default() -> Self {
            Self {
                code: Ok(GitHubDeviceCode {
                    device_code: String::new(),
                    user_code: String::new(),
                    expires_in: 0,
                    interval: 0,
                }),
                exchanges: Mutex::new(VecDeque::new()),
                profile: Ok(GitHubProfile {
                    id: 0,
                    login: String::new(),
                }),
                exchanged: Mutex::new(Vec::new()),
            }
        }
    }

    impl MockGitHubApi {
        fn approved() -> Self {
            Self {
                code: Ok(GitHubDeviceCode {
                    device_code: "dev-code".into(),
                    user_code: "ABCD-1234".into(),
                    expires_in: 900,
                    interval: 5,
                }),
                exchanges: Mutex::new(VecDeque::new()),
                profile: Ok(GitHubProfile {
                    id: 42,
                    login: "octo".into(),
                }),
                exchanged: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl GitHubDeviceApi for MockGitHubApi {
        async fn device_code(&self) -> Result<GitHubDeviceCode, GitHubApiError> {
            self.code.clone()
        }
        async fn exchange(&self, device_code: &str) -> Result<GitHubTokenExchange, GitHubApiError> {
            self.exchanged.lock().unwrap().push(device_code.to_string());
            Ok(self
                .exchanges
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(GitHubTokenExchange::Denied))
        }
        async fn profile(&self, _access_token: &str) -> Result<GitHubProfile, GitHubApiError> {
            self.profile.clone()
        }
    }

    /// Deterministic setup tokens so tests can derive expected enrollment values.
    struct FixedSecretGenerator;
    impl SecretGenerator for FixedSecretGenerator {
        fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
            Ok(vec![7u8; len])
        }
    }

    fn setup_bearer() -> String {
        format!(
            "{GITHUB_SETUP_TOKEN_PREFIX}{}",
            base64url_no_pad(&[7u8; 32])
        )
    }

    fn seeded_repo(roles: &[&str]) -> MockAccountRepo {
        let repo = MockAccountRepo::new();
        repo.seed(|s| {
            s.github_members.insert(
                42,
                GitHubMemberRecord {
                    github_id: 42,
                    login: "octo".into(),
                    member_id: "Ada".into(),
                    roles: roles.iter().map(|r| r.to_string()).collect(),
                    joined_at: 0.0,
                    legacy_blocked: false,
                },
            );
        });
        repo
    }

    fn prover_repo() -> MockAccountRepo {
        seeded_repo(&["prover"])
    }

    fn service(
        repo: MockAccountRepo,
        github: MockGitHubApi,
    ) -> GitHubDeviceFlowService<MockAccountRepo> {
        GitHubDeviceFlowService::new(repo, Arc::new(github))
            .with_secrets(Arc::new(FixedSecretGenerator))
    }

    fn seed_session(
        repo: &MockAccountRepo,
        bearer: &str,
        github_id: i64,
        login: &str,
        expires_at: f64,
    ) {
        repo.seed(|s| {
            s.github_sessions.insert(
                sha256_hex(bearer),
                MockGitHubSessionRow {
                    session_hash: sha256_hex(bearer),
                    github_id,
                    login: login.to_string(),
                    expires_at,
                },
            );
        });
    }

    fn activate_spec(role: &str, name: &str) -> DeviceActivateSpec {
        DeviceActivateSpec {
            role: role.to_string(),
            name: name.to_string(),
        }
    }

    use std::collections::VecDeque;
    use std::sync::Mutex;

    // -------------------------------------------------------------------------
    // device/start
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn device_start_proxies_github_and_maps_errors() {
        let svc = service(prover_repo(), MockGitHubApi::approved());
        let outcome = svc.device_start().await.expect("start");
        assert_eq!(outcome.device_code, "dev-code");
        assert_eq!(outcome.user_code, "ABCD-1234");
        assert_eq!(outcome.expires_in, 900);
        assert_eq!(outcome.interval, 5);

        let disabled = service(
            prover_repo(),
            MockGitHubApi {
                code: Err(GitHubApiError::DeviceFlowDisabled),
                ..Default::default()
            },
        );
        let err = disabled.device_start().await.unwrap_err();
        assert!(matches!(err, DomainError::BadRequest(_)));
        assert_eq!(err.to_string(), "Enable Device Flow in the Host GitHub App");

        let down = service(
            prover_repo(),
            MockGitHubApi {
                code: Err(GitHubApiError::Unavailable),
                ..Default::default()
            },
        );
        assert!(matches!(
            down.device_start().await.unwrap_err(),
            DomainError::ServiceUnavailable(_)
        ));
    }

    // -------------------------------------------------------------------------
    // device/poll
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn device_poll_passes_pending_and_slow_down_through() {
        let github = MockGitHubApi::approved();
        github
            .exchanges
            .lock()
            .unwrap()
            .push_back(GitHubTokenExchange::Pending);
        let svc = service(prover_repo(), github);
        assert_eq!(
            svc.device_poll("dev-code", 1000.0).await.expect("poll"),
            DevicePollOutcome::Pending
        );

        let github = MockGitHubApi::approved();
        github
            .exchanges
            .lock()
            .unwrap()
            .push_back(GitHubTokenExchange::SlowDown);
        let svc = service(prover_repo(), github);
        assert_eq!(
            svc.device_poll("dev-code", 1000.0).await.expect("poll"),
            DevicePollOutcome::SlowDown
        );
    }

    #[tokio::test]
    async fn device_poll_denied_maps_to_forbidden() {
        let svc = service(prover_repo(), MockGitHubApi::approved());
        let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));
        assert_eq!(err.to_string(), "GitHub authorization expired or denied");
    }

    #[tokio::test]
    async fn device_poll_approved_issues_setup_session() {
        let repo = prover_repo();
        let github = MockGitHubApi::approved();
        github
            .exchanges
            .lock()
            .unwrap()
            .push_back(GitHubTokenExchange::Token("gh-token".into()));
        let svc = service(repo.clone(), github);
        let outcome = svc.device_poll("dev-code", 1000.0).await.expect("poll");
        let DevicePollOutcome::Approved {
            setup_token,
            device_token_version,
        } = outcome
        else {
            panic!("expected approved, got {outcome:?}");
        };
        assert!(setup_token.starts_with(GITHUB_SETUP_TOKEN_PREFIX));
        assert_eq!(device_token_version, GITHUB_DEVICE_TOKEN_VERSION);
        // Session stored under the digest only, expiring at now + 900.
        let stored = repo
            .inspect(|s| s.github_sessions.get(&sha256_hex(&setup_token)).cloned())
            .expect("session row");
        assert_eq!(stored.github_id, 42);
        assert_eq!(stored.login, "octo");
        assert!((stored.expires_at - 1900.0).abs() < 1e-9);
        // Plaintext setup token never lands in storage.
        assert!(!repo.inspect(|s| s.github_sessions.contains_key(&setup_token)));
    }

    #[tokio::test]
    async fn device_poll_rejects_bad_codes_and_profiles() {
        let svc = service(prover_repo(), MockGitHubApi::approved());
        let long = "x".repeat(513);
        for bad in ["", "   ", long.as_str()] {
            let err = svc.device_poll(bad, 1000.0).await.unwrap_err();
            assert!(matches!(err, DomainError::BadRequest(_)), "{bad:?}");
            assert_eq!(err.to_string(), "invalid device_code (maximum 512 bytes)");
        }
        let mut github = MockGitHubApi::approved();
        github
            .exchanges
            .lock()
            .unwrap()
            .push_back(GitHubTokenExchange::Token("t".into()));
        github.profile = Err(GitHubApiError::InvalidProfile);
        let svc = service(prover_repo(), github);
        let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));
        assert_eq!(err.to_string(), "invalid GitHub profile");
    }

    // -------------------------------------------------------------------------
    // device/activate
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn device_activate_enrolls_and_is_single_use() {
        let repo = prover_repo();
        let svc = service(repo.clone(), MockGitHubApi::approved());
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);
        let issued = svc
            .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1500.0)
            .await
            .expect("activate");
        let entry = issued.get("prover").expect("issued prover");
        // Token equals the client-side derivation (golden formula).
        assert_eq!(entry.token, enrollment_token(&bearer, "prover", "laptop"));
        assert_eq!(entry.member_id, "Ada");
        assert_eq!(entry.role, "prover");
        // Storage holds the digest only.
        let rows = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].token_hash, sha256_hex(&entry.token));
        assert_ne!(rows[0].token_hash, entry.token);
        // Audit recorded authorize_device.
        let audits = repo.inspect(|s| s.github_audit.clone());
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "authorize_device");
        assert_eq!(audits[0].actor, "Ada");
        // Setup session deleted (single use).
        assert!(repo.inspect(|s| s.github_sessions.is_empty()));
        // Second activate with the same bearer fails closed.
        let err = svc
            .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1501.0)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));
    }

    #[tokio::test]
    async fn device_activate_gates_bad_bearers_counts_and_roles() {
        let repo = prover_repo();
        let svc = service(repo.clone(), MockGitHubApi::approved());
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);

        // Wrong prefix → 403 before anything else.
        let err = svc
            .activate_devices("pm_web_x", &[activate_spec("prover", "laptop")], 1500.0)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "device sign-in required");
        // Count gate.
        for count in [0usize, 4] {
            let specs: Vec<_> = (0..count)
                .map(|i| activate_spec("prover", &format!("d{i}")))
                .collect();
            let err = svc
                .activate_devices(&bearer, &specs, 1500.0)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "select one to three device roles");
        }
        // Role not granted (member has only "prover").
        let err = svc
            .activate_devices(&bearer, &[activate_spec("planner", "laptop")], 1500.0)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "team membership does not grant the selected role"
        );
        // Duplicate role.
        let err = svc
            .activate_devices(
                &bearer,
                &[activate_spec("prover", "a"), activate_spec("prover", "b")],
                1500.0,
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "duplicate device role");
        // Name shape.
        let long = "x".repeat(129);
        for bad in ["", "  ", long.as_str()] {
            let err = svc
                .activate_devices(&bearer, &[activate_spec("prover", bad)], 1500.0)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "invalid device name (maximum 128 bytes)");
        }
        // Non-printable name → 403 (Python isprintable failure).
        let err = svc
            .activate_devices(&bearer, &[activate_spec("prover", "bad\u{7}name")], 1500.0)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "team membership does not grant the selected role"
        );
        // No writes happened for any rejected request.
        assert!(repo.inspect(|s| s.github_devices.is_empty()));
        // Session still alive (no rejection consumed it).
        assert!(!repo.inspect(|s| s.github_sessions.is_empty()));
    }

    #[tokio::test]
    async fn device_activate_missing_or_unbound_session_is_role_gate_403() {
        // No session at all.
        let repo = prover_repo();
        let svc = service(repo.clone(), MockGitHubApi::approved());
        let err = svc
            .activate_devices(
                &setup_bearer(),
                &[activate_spec("prover", "laptop")],
                1000.0,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "team membership does not grant the selected role"
        );

        // Session without a member row (unbound GitHub user).
        let repo = prover_repo();
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 99, "stranger", 2000.0);
        let svc = service(repo, MockGitHubApi::approved());
        let err = svc
            .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1000.0)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "team membership does not grant the selected role"
        );
    }

    #[tokio::test]
    async fn device_activate_verifier_exclusion_and_replacement_release() {
        let repo = seeded_repo(&["admin"]);
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);
        // Pre-existing opposite verifier device for the same name, plus an
        // instance bound to its token (must be fenced on replacement).
        let old_token = enrollment_token(&bearer, "trusted_verifier", "gpu");
        repo.seed(|s| {
            s.github_devices.insert(
                1,
                MockGitHubDeviceRow {
                    id: 1,
                    github_id: 42,
                    name: "gpu".into(),
                    role: "trusted_verifier".into(),
                    token_hash: sha256_hex(&old_token),
                },
            );
            s.prover_instances.insert(
                ("Ada".to_string(), 1),
                pm_domain::ProverInstanceRow {
                    member_id: "Ada".into(),
                    slot: 1,
                    agent_id: "Ada:prover-1-abcd".into(),
                    enabled: true,
                    session_hash: Some("inst-session".into()),
                    issuer_hash: Some(sha256_hex(&old_token)),
                    last_seen_at: Some(10.0),
                },
            );
        });
        let svc = service(repo.clone(), MockGitHubApi::approved());
        // Enroll trusted_verifier on "gpu": the old trusted_verifier token is
        // replaced in place (same row id) and its instance is fenced.
        svc.activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
            .await
            .expect("activate");
        let devices = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].role, "trusted_verifier");
        assert_eq!(devices[0].id, 1, "replacement keeps the device row id");
        let instance = repo.inspect(|s| s.prover_instances[&("Ada".to_string(), 1)].clone());
        assert_eq!(instance.issuer_hash, None);
        assert_eq!(instance.session_hash, None);
        assert!(repo
            .inspect(|s| s.released_agents.clone())
            .contains(&"Ada:prover-1-abcd".to_string()));
    }

    #[tokio::test]
    async fn device_activate_deletes_opposite_verifier_device() {
        let repo = seeded_repo(&["admin"]);
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);
        // Opposite verifier device for the same name exists.
        repo.seed(|s| {
            s.github_devices.insert(
                7,
                MockGitHubDeviceRow {
                    id: 7,
                    github_id: 42,
                    name: "gpu".into(),
                    role: "draft_verifier".into(),
                    token_hash: "old-draft".into(),
                },
            );
        });
        let svc = service(repo.clone(), MockGitHubApi::approved());
        svc.activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
            .await
            .expect("activate");
        let devices = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].role, "trusted_verifier");
    }

    #[tokio::test]
    async fn device_activate_rejects_two_verifier_roles_in_one_call() {
        let repo = seeded_repo(&["admin"]);
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);
        let svc = service(repo, MockGitHubApi::approved());
        let err = svc
            .activate_devices(
                &bearer,
                &[
                    activate_spec("trusted_verifier", "gpu"),
                    activate_spec("draft_verifier", "cpu"),
                ],
                1500.0,
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "duplicate device role");
    }

    // -------------------------------------------------------------------------
    // account read + device identity
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn account_revoke_is_web_only_and_scoped_to_the_owner() {
        use serde_json::json;
        let repo = prover_repo();
        let svc = service(repo.clone(), MockGitHubApi::approved());
        for token in ["pm_web_test", "pm_setup_test"] {
            seed_session(&repo, token, 42, "octo", 2000.);
        }
        repo.create_github_device(42, "desk", "prover", "hash")
            .await
            .unwrap();
        repo.create_github_device(43, "other", "prover", "other")
            .await
            .unwrap();
        for body in [
            json!({"revoke_device":false}),
            json!({"revoke_device":1.5}),
            json!({"revoke_device":1,"token":"x"}),
        ] {
            assert!(matches!(
                svc.account("pm_web_test", body, 100.).await,
                Err(DomainError::BadRequest(_))
            ));
        }
        let revoke = json!({"revoke_device":1});
        assert!(svc
            .account("pm_setup_test", revoke.clone(), 100.)
            .await
            .is_err());
        assert!(matches!(
            svc.account("pm_web_test", json!({"revoke_device":2}), 100.)
                .await,
            Err(DomainError::NotFound(_))
        ));
        assert!(svc.device_identity("hash").await.unwrap().is_some());
        assert!(svc
            .account("pm_web_test", revoke, 100.)
            .await
            .unwrap()
            .devices
            .is_empty());
        assert!(svc.device_identity("hash").await.unwrap().is_none());
        repo.inspect(|s| {
            assert_eq!(s.github_audit.len(), 1);
            assert!(s.github_devices.contains_key(&2));
        });
    }

    #[tokio::test]
    async fn account_migration_rechecks_deadline_and_preserves_failed_request() {
        use serde_json::json;
        let repo = MockAccountRepo::new();
        seed_session(&repo, "pm_setup_test", 42, "octo", 2000.);
        let svc = service(repo.clone(), MockGitHubApi::approved()).with_account_config(
            BTreeMap::from([
                (
                    sha256_hex("legacy"),
                    ("Ada".into(), vec!["trusted_verifier".into()]),
                ),
                (
                    sha256_hex("privileged"),
                    ("Root".into(), vec!["admin".into()]),
                ),
            ]),
            90.,
        );
        for token in ["privileged", "unknown"] {
            assert!(matches!(
                svc.account("pm_setup_test", json!({"token":token}), 100.)
                    .await,
                Err(DomainError::Forbidden(_))
            ));
        }
        let result = svc
            .account("pm_setup_test", json!({"token":"legacy"}), 100.)
            .await
            .unwrap();
        assert_eq!(result.pending.as_deref(), Some("Ada"));
        let view = svc.manage("Admin", "", json!({}), 100.).await.unwrap();
        let request = &view["requests"][0];
        assert_eq!(request["roles"], r#"["draft_verifier"]"#);
        assert!(request.get("credential_hash").is_none());
        repo.seed(|s| s.github_legacy_deadline = Some(101.));
        let review = |action: &str| json!({"action":action,"github_id":42,"request_id":request["request_id"]});
        assert!(matches!(
            svc.manage("Admin", "", review("approve"), 101.).await,
            Err(DomainError::Forbidden(_))
        ));
        assert_eq!(
            svc.manage("Admin", "", review("reject"), 102.)
                .await
                .unwrap()["requests"],
            json!([])
        );
    }

    #[tokio::test]
    async fn account_read_returns_session_view() {
        let repo = prover_repo();
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 2000.0);
        repo.seed(|s| {
            s.github_requests.insert(42, "Pending".into());
            s.github_devices.insert(
                3,
                MockGitHubDeviceRow {
                    id: 3,
                    github_id: 42,
                    name: "laptop".into(),
                    role: "prover".into(),
                    token_hash: "h".into(),
                },
            );
        });
        let svc = service(repo, MockGitHubApi::approved());
        let account = svc.account_read(&bearer, 1500.0).await.expect("read");
        assert_eq!(account.github_id, 42);
        assert_eq!(account.login, "octo");
        assert_eq!(account.member_id.as_deref(), Some("Ada"));
        assert_eq!(account.roles, vec!["prover"]);
        assert_eq!(account.pending.as_deref(), Some("Pending"));
        assert_eq!(account.devices.len(), 1);
    }

    #[tokio::test]
    async fn account_read_expired_and_removed_membership() {
        let repo = prover_repo();
        let svc = service(repo.clone(), MockGitHubApi::approved());
        // Unknown bearer.
        let err = svc.account_read(&setup_bearer(), 1500.0).await.unwrap_err();
        assert_eq!(err.to_string(), "GitHub session expired");
        // Expired session row.
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 42, "octo", 1000.0);
        let err = svc.account_read(&bearer, 1500.0).await.unwrap_err();
        assert_eq!(err.to_string(), "GitHub session expired");
        // Member with empty roles.
        let bearer2 = format!("{bearer}x");
        repo.seed(|s| {
            s.github_members.insert(
                43,
                GitHubMemberRecord {
                    github_id: 43,
                    login: "ex".into(),
                    member_id: "Ex".into(),
                    roles: Vec::new(),
                    joined_at: 0.0,
                    legacy_blocked: false,
                },
            );
            s.github_sessions.insert(
                sha256_hex(&bearer2),
                MockGitHubSessionRow {
                    session_hash: sha256_hex(&bearer2),
                    github_id: 43,
                    login: "ex".into(),
                    expires_at: 2000.0,
                },
            );
        });
        let err = svc.account_read(&bearer2, 1500.0).await.unwrap_err();
        assert_eq!(err.to_string(), "team membership was removed");
    }

    #[tokio::test]
    async fn account_read_unbound_member_is_allowed() {
        let repo = prover_repo();
        let bearer = setup_bearer();
        seed_session(&repo, &bearer, 99, "stranger", 2000.0);
        let svc = service(repo, MockGitHubApi::approved());
        let account = svc.account_read(&bearer, 1500.0).await.expect("read");
        assert_eq!(account.member_id, None);
        assert_eq!(account.pending, None);
        assert!(account.devices.is_empty());
    }

    #[tokio::test]
    async fn device_identity_checks_current_grants() {
        let repo = prover_repo();
        let token = enrollment_token("pm_setup_x", "prover", "laptop");
        repo.seed(|s| {
            s.github_devices.insert(
                5,
                MockGitHubDeviceRow {
                    id: 5,
                    github_id: 42,
                    name: "laptop".into(),
                    role: "prover".into(),
                    token_hash: sha256_hex(&token),
                },
            );
        });
        let svc = service(repo.clone(), MockGitHubApi::approved());
        let identity = svc
            .device_identity(&sha256_hex(&token))
            .await
            .expect("identity");
        assert_eq!(identity, Some(("prover".to_string(), "Ada".to_string())));
        // Unknown hash.
        assert_eq!(
            svc.device_identity(&sha256_hex("nope"))
                .await
                .expect("identity"),
            None
        );
        // Role removed from the member's grants → device stops authenticating.
        repo.seed(|s| {
            s.github_members.insert(
                42,
                GitHubMemberRecord {
                    github_id: 42,
                    login: "octo".into(),
                    member_id: "Ada".into(),
                    roles: vec!["draft_verifier".to_string()],
                    joined_at: 0.0,
                    legacy_blocked: false,
                },
            );
        });
        assert_eq!(
            svc.device_identity(&sha256_hex(&token))
                .await
                .expect("identity"),
            None
        );
    }
}
