//! Phase 4 account, Prover instance, invite/token, admin control, and schema migration domain types.
//!
//! Strictly I/O-free and framework-free; every field and validation rule mirrors the Python
//! contracts in `proofmesh/migrations.py`, `proofmesh/instances.py`, `proofmesh/invites.py`,
//! `proofmesh/github_auth.py`, `proofmesh/broadcasts.py`, and `docs/INTERFACE_CONTRACT.md`.

use crate::DomainError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Schema migration handover contract (proofmesh/migrations.py)
// ---------------------------------------------------------------------------

/// Baseline version recorded when base DDL is installed. Ordered migrations start at 1.
pub const SCHEMA_MIGRATION_BASELINE_VERSION: i32 = 0;
pub const SCHEMA_MIGRATION_BASELINE_NAME: &str = "base-ddl";
pub const SCHEMA_MIGRATION_BASELINE_CHECKSUM: &str = "";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedMigrationRecord {
    pub version: i32,
    pub name: String,
    pub applied_at: f64,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationDefinition {
    pub version: i32,
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MigrationCheckReport {
    pub baseline_recorded: bool,
    pub highest_version: i32,
    pub recorded: Vec<RecordedMigrationRecord>,
    pub adopted_checksums: Vec<i32>,
    pub ahead_versions: Vec<i32>,
    pub missing_versions: Vec<i32>,
}

/// One ordered migration embedded in the Rust schema bundle.
///
/// `checksum` is the Python-compatible `sha256(name + "\0" + sql)` fingerprint;
/// the Rust migrator recomputes it before trusting the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationDefinition {
    pub version: i32,
    pub name: String,
    pub sql: String,
    pub checksum: String,
}

/// The baseline row recorded when the base DDL is installed (version 0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationBaseline {
    pub version: i32,
    pub name: String,
    pub checksum: String,
}

/// Portable snapshot of the PostgreSQL schema and ordered migration history.
/// `pm-schema-bundle` reads `proofmesh/schema/sql/manifest.json` and generates
/// `pm-data/src/schema_bundle.json`, which the Rust Host embeds at compile time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationBundle {
    pub format: u32,
    pub base_schema: String,
    pub triggers: String,
    pub migration_table_sql: String,
    pub migration_table_upgrade_sql: String,
    pub baseline: SchemaMigrationBaseline,
    pub migrations: Vec<SchemaMigrationDefinition>,
}

/// Outcome of one `apply_schema_migrations` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationApplyReport {
    /// Versions applied by this run, in ascending order (empty for a no-op).
    pub applied_versions: Vec<i32>,
    /// Versions whose empty checksum was adopted by this run.
    pub adopted_versions: Vec<i32>,
    /// Highest version recorded after the run.
    pub highest_version: i32,
    /// Whether the baseline row already existed when the run started.
    pub baseline_recorded: bool,
}

// ---------------------------------------------------------------------------
// Prover instances (/api/me/agents/*) — proofmesh/instances.py
// ---------------------------------------------------------------------------

pub const PROVER_MAX_INSTANCES: i32 = 32;
pub const PROVER_HEARTBEAT_TTL_SECS: f64 = 60.0;
pub const PROVER_HANDOFF_COOLDOWN_SECS: f64 = 60.0;
pub const PROVER_SESSION_PREFIX: &str = "pm_agent_";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverInstanceRow {
    pub member_id: String,
    pub slot: i32,
    pub agent_id: String,
    pub enabled: bool,
    pub session_hash: Option<String>,
    pub issuer_hash: Option<String>,
    pub last_seen_at: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverLeaseEntry {
    pub claimed_by: String,
    pub node_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProverSnapshotRaw {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goldbach_points: Option<serde_json::Value>,
    pub instances: Vec<ProverInstanceRow>,
    pub active_leases: Vec<ProverLeaseEntry>,
    pub solved_last_hour: std::collections::BTreeMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverAgentView {
    pub slot: i32,
    pub agent_id: String,
    pub enabled: bool,
    pub status: String,
    pub node_id: Option<String>,
    pub last_seen_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solved_hour: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProverInstancesSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goldbach_points: Option<serde_json::Value>,
    pub desired_count: usize,
    pub max_instances: i32,
    pub lease_limit: i64,
    pub active_leases: usize,
    pub agents: Vec<ProverAgentView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solved_hour: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProverConfigureCommand {
    Count(i32),
    Stop(Vec<i32>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProverAttachResult {
    pub agent_id: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProverPulseResult {
    #[serde(skip)]
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcasts: Option<serde_json::Value>,
    pub stop: bool,
    pub enabled: bool,
    pub node_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Invites & dynamic member tokens — proofmesh/invites.py
// ---------------------------------------------------------------------------

pub const INVITE_PREFIX: &str = "pmi_";
pub const MEMBER_TOKEN_PREFIX: &str = "pm_";
pub const INVITE_REDEEM_NOTICE: &str = "This token is shown only once. Save it in PROOFMESH_TOKEN.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InviteRecord {
    pub invite_id: String,
    pub code_hint: String,
    pub role: String,
    pub roles: Vec<String>,
    pub max_uses: i32,
    pub uses_count: i32,
    pub expires_at: Option<f64>,
    pub created_by: Option<String>,
    pub created_at: f64,
    pub revoked_at: Option<f64>,
    pub note: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateInviteInput {
    pub role: String,
    pub roles: Option<Vec<String>>,
    pub max_uses: i32,
    pub expires_hours: Option<f64>,
    pub note: String,
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertInviteParams {
    pub invite_id: String,
    pub code_hash: String,
    pub code_hint: String,
    pub role: String,
    pub roles: Vec<String>,
    pub max_uses: i32,
    pub expires_at: Option<f64>,
    pub created_by: Option<String>,
    pub created_at: f64,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatedInvite {
    #[serde(flatten)]
    pub invite: InviteRecord,
    pub code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubJoinInput {
    pub member_id: String,
    pub roles: Vec<String>,
    #[serde(default)]
    pub code: String,
}

pub struct GitHubJoinParams {
    /// Account binding accepts raw requested roles (empty inherits the invitation).
    /// The join endpoint supplies normalized roles and permits adding grants.
    pub bind_only: bool,
    pub session_hash: String,
    pub code_hash: Option<String>,
    pub open_registration: bool,
    pub member_id: String,
    pub roles: Vec<String>,
    pub now: f64,
}

#[derive(Serialize)]
pub struct GitHubMembership {
    pub member_id: String,
    pub roles: Vec<String>,
}

/// Planner and admin already imply Prover. Never replace an existing verifier
/// clearance or downgrade a primary role when enrolling another device.
pub fn extend_member_roles(current: &[String], requested: &[String]) -> Vec<String> {
    let mut roles: BTreeSet<_> = current.iter().cloned().collect();
    for role in requested {
        match role.as_str() {
            "planner" if !roles.contains("admin") => {
                roles.remove("prover");
                roles.insert(role.clone());
            }
            "prover" if !roles.contains("planner") && !roles.contains("admin") => {
                roles.insert(role.clone());
            }
            "draft_verifier"
                if !roles.contains("admin") && !roles.iter().any(|role| is_verifier_role(role)) =>
            {
                roles.insert(role.clone());
            }
            _ => {}
        }
    }
    roles.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedeemInviteInput {
    pub code: String,
    pub member_id: String,
    pub roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedeemInviteDbParams {
    pub code_hash: String,
    pub member_id: String,
    pub requested_roles: Option<Vec<String>>,
    pub reserved_members: Vec<String>,
    pub token_id: String,
    pub token_hash: String,
    pub token_hint: String,
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemInviteDbResult {
    pub token_id: String,
    pub token_hint: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub invite_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemedToken {
    pub ok: bool,
    pub token: String,
    pub token_id: String,
    pub token_hint: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub invite_id: String,
    pub trusted_verifier: bool,
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminMemberTokenRecord {
    pub token_id: Option<String>,
    pub token_hint: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub invite_id: Option<String>,
    pub created_at: Option<f64>,
    pub revoked_at: Option<f64>,
    pub last_used_at: Option<f64>,
    pub active: bool,
    pub source: String,
}

// ---------------------------------------------------------------------------
// GitHub OAuth flows, sessions, devices & audit — proofmesh/github_auth.py
// ---------------------------------------------------------------------------

pub const GITHUB_SESSION_COOKIE: &str = "__Host-proofmesh_session";
pub const GITHUB_WEB_TOKEN_PREFIX: &str = "pm_web_";
pub const GITHUB_FLOW_TTL_SECS: f64 = 600.0;
pub const GITHUB_SESSION_TTL_SECS: f64 = 8.0 * 3600.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubDeviceSummary {
    pub id: i64,
    pub name: String,
    pub role: String,
}

// --- GitHub device flow (proofmesh/device_auth.py, #416 E) -------------------

/// Prefix of a role-scoped device credential (`device_auth.PREFIX`).
pub const GITHUB_DEVICE_TOKEN_PREFIX: &str = "pm_device_";
/// Prefix of the one-time high-entropy enrollment bearer (`device_auth.SETUP`).
pub const GITHUB_SETUP_TOKEN_PREFIX: &str = "pm_setup_";
/// Lifetime of a setup session granted by `device/poll` (Python: `now + 900`).
pub const GITHUB_SETUP_SESSION_TTL_SECS: f64 = 900.0;
/// Device-token schema version reported to clients (`device_token_version`).
pub const GITHUB_DEVICE_TOKEN_VERSION: i64 = 1;
/// The two verifier device roles (`device_auth.VERIFIER_DEVICES`); a member may
/// hold at most one of them and enrolling one deletes the opposite same-name row.
pub const VERIFIER_DEVICE_ROLES: [&str; 2] = ["trusted_verifier", "draft_verifier"];
/// Full role universe of `available_roles` (`sorted(roles & {...})`).
pub const DEVICE_ROLE_UNIVERSE: [&str; 4] =
    ["planner", "prover", "trusted_verifier", "draft_verifier"];

/// `POST /auth/github/device/start` reply — a stateless proxy of GitHub's
/// device/code endpoint; the Host stores nothing, GitHub holds the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceStartOutcome {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: i64,
}

/// `POST /auth/github/device/poll` reply — the device-flow state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DevicePollOutcome {
    /// GitHub still waits for the user; the client keeps polling.
    #[serde(rename = "authorization_pending")]
    Pending,
    /// GitHub asks the client to poll less often.
    #[serde(rename = "slow_down")]
    SlowDown,
    /// Authorized: hands out the one-time setup bearer and the token schema version.
    #[serde(rename = "approved")]
    Approved {
        setup_token: String,
        device_token_version: i64,
    },
}

/// One device enrollment item of `POST /auth/github/device/activate`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceActivateSpec {
    pub role: String,
    pub name: String,
}

/// A GitHub device must still exist when its Prover slot is attached.
/// Other issuers include web sessions and static credentials.
#[derive(Clone, Copy)]
pub enum ProverIssuer<'a> {
    Device(&'a str),
    Other(&'a str),
}

/// Device write intent. Only the digest crosses the storage boundary.
pub struct DeviceEnrollment {
    pub name: String,
    pub role: String,
    pub token_hash: String,
}

impl DeviceEnrollment {
    pub fn opposite_verifier(&self) -> Option<&'static str> {
        match self.role.as_str() {
            "trusted_verifier" => Some("draft_verifier"),
            "draft_verifier" => Some("trusted_verifier"),
            _ => None,
        }
    }
}

pub fn available_roles(grants: &[String]) -> Vec<String> {
    let mut roles: BTreeSet<String> = grants.iter().cloned().collect();
    if roles.iter().any(|r| r == "planner" || r == "admin") {
        roles.insert("planner".to_string());
        roles.insert("prover".to_string());
    }
    if roles
        .iter()
        .any(|r| r == "admin" || r == "trusted_verifier" || r == "verifier")
    {
        roles.insert("draft_verifier".to_string());
    }
    if roles.contains("admin") {
        roles.insert("trusted_verifier".to_string());
    }
    roles.retain(|r| DEVICE_ROLE_UNIVERSE.contains(&r.as_str()));
    roles.into_iter().collect()
}

/// One issued device credential, the value of `issued[role]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedDevice {
    pub token: String,
    pub member_id: String,
    pub role: String,
}

/// Legacy credentials keyed only by SHA-256 digest.
pub type LegacyMembers = std::collections::BTreeMap<String, (String, Vec<String>)>;

pub fn migration_roles(roles: &[String]) -> Option<Vec<String>> {
    let (primary, mut roles) = validate_member_roles(roles, None).ok()?;
    if primary == "admin" {
        return None;
    }
    for role in &mut roles {
        if is_verifier_role(role) {
            *role = "draft_verifier".into()
        }
    }
    roles.sort();
    Some(roles)
}

pub fn empty_github_work() -> serde_json::Value {
    serde_json::json!({"active":{"total":0,"nodes":[]},"solved":{"total":0,"nodes":[]}})
}

pub enum GitHubManagement {
    List,
    Start {
        session_hash: String,
    },
    Review {
        uid: i64,
        request_id: String,
        approve: bool,
    },
    Membership {
        uid: i64,
        roles: Option<Vec<String>>,
    },
}

/// Account snapshot returned after reads and writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAccountRead {
    pub work: serde_json::Value,
    pub verifier_history: Vec<serde_json::Value>,
    pub verifier_mode: String,
    pub github_id: i64,
    pub login: String,
    pub member_id: Option<String>,
    pub roles: Vec<String>,
    pub pending: Option<String>,
    pub devices: Vec<GitHubDeviceSummary>,
}

/// Snapshot confirmed by an administrator. The server decides the only allowed change.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromoteGitHubVerifier {
    pub github_id: i64,
    pub member_id: String,
    pub expected_roles: Vec<String>,
}

impl PromoteGitHubVerifier {
    pub fn promoted_roles(&self, current: &[String]) -> Result<Vec<String>, DomainError> {
        if current != self.expected_roles || !current.iter().any(|role| role == "draft_verifier") {
            return Err(DomainError::Conflict(
                "refresh the draft verifier membership".into(),
            ));
        }
        validate_member_roles(current, None)?;
        let mut roles = current.to_vec();
        for role in &mut roles {
            if role == "draft_verifier" {
                *role = "trusted_verifier".into();
            }
        }
        Ok(roles)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubAuditEntry {
    pub id: i64,
    pub actor: String,
    pub action: String,
    pub github_id: Option<i64>,
    pub member_id: Option<String>,
    pub at: f64,
}

// ---------------------------------------------------------------------------
// Global notices (broadcasts.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishNoticeInput {
    pub publisher: String,
    pub request_key: String,
    pub body: String,
    pub audience: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub starts_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishNoticeDbParams {
    pub publisher: String,
    pub request_key: String,
    pub body: String,
    pub audience: String,
    pub level: String,
    pub public: bool,
    pub action: String,
    pub task_id: Option<String>,
    pub starts_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub deadline: Option<f64>,
    pub now: f64,
}

// ---------------------------------------------------------------------------
// Pure contract validators (aligned with proofmesh/invites.py & instances.py)
// ---------------------------------------------------------------------------

/// Validate `member_id` per `invites.py::member_identifier`:
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$` (ASCII, trimmed).
pub fn validate_member_id(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(DomainError::BadRequest(
            "invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)"
                .into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validate a Prover slot number (`1..=32`) per `instances.py::_slot_number`.
pub fn validate_prover_slot(slot: i32) -> Result<i32, DomainError> {
    if !(1..=PROVER_MAX_INSTANCES).contains(&slot) {
        return Err(DomainError::BadRequest(format!(
            "slot must be an integer from 1 to {PROVER_MAX_INSTANCES}"
        )));
    }
    Ok(slot)
}

/// Format a credential hint as `<first 6 chars>…<last 4 chars>`, matching `invites.py::hint`.
pub fn secret_hint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 10 {
        return format!("{secret}…");
    }
    let prefix: String = chars[..6].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// True if `role` is one of the verifier roles (`verifier`, `trusted_verifier`, `draft_verifier`).
pub fn is_verifier_role(role: &str) -> bool {
    matches!(role, "verifier" | "trusted_verifier" | "draft_verifier")
}

/// Validate a set of member roles per `invites.py::member_roles`.
/// Returns `(primary_role, sorted_roles)`.
pub fn validate_member_roles(
    roles: &[String],
    declared_primary: Option<&str>,
) -> Result<(String, Vec<String>), DomainError> {
    if roles.is_empty() {
        return Err(DomainError::BadRequest("invalid member roles".into()));
    }
    let mut unique = BTreeSet::new();
    for r in roles {
        if !matches!(
            r.as_str(),
            "prover" | "planner" | "admin" | "verifier" | "trusted_verifier" | "draft_verifier"
        ) {
            return Err(DomainError::BadRequest("invalid member roles".into()));
        }
        unique.insert(r.clone());
    }
    let verifier_count = unique.iter().filter(|r| is_verifier_role(r)).count();
    let primary_roles: Vec<&String> = unique.iter().filter(|r| !is_verifier_role(r)).collect();
    if verifier_count > 1 {
        return Err(DomainError::BadRequest("conflicting verifier roles".into()));
    }
    if primary_roles.len() > 1 {
        return Err(DomainError::BadRequest("conflicting primary roles".into()));
    }
    let primary = primary_roles
        .first()
        .copied()
        .or_else(|| unique.iter().next())
        .cloned()
        .ok_or_else(|| DomainError::BadRequest("invalid member roles".into()))?;
    if let Some(declared) = declared_primary {
        if declared != primary {
            return Err(DomainError::BadRequest(
                "role must match the primary role".into(),
            ));
        }
    }
    Ok((primary, unique.into_iter().collect()))
}

/// Resolve redeemed roles for an invite per `invites.py::resolve_redeemed_roles`.
pub fn resolve_redeemed_roles(
    invite_role: &str,
    requested_roles: Option<&[String]>,
) -> Result<(String, Vec<String>), DomainError> {
    let Some(requested) = requested_roles else {
        return Ok((invite_role.to_string(), vec![invite_role.to_string()]));
    };
    if requested.is_empty() {
        return Err(DomainError::BadRequest(
            "roles must be a non-empty list of role names".into(),
        ));
    }
    let picked: BTreeSet<&str> = requested.iter().map(String::as_str).collect();
    let (primary, verifier) = if invite_role == "planner" {
        for &r in &picked {
            if !matches!(r, "planner" | "prover" | "verifier") {
                if matches!(r, "admin" | "draft_verifier" | "trusted_verifier") {
                    return Err(DomainError::Forbidden(
                        "invite does not grant requested role".into(),
                    ));
                }
                return Err(DomainError::BadRequest("invalid requested role".into()));
            }
        }
        let primary = if picked.contains("planner") {
            Some("planner")
        } else if picked.contains("prover") {
            Some("prover")
        } else {
            None
        };
        let verifier = picked.contains("verifier").then_some("draft_verifier");
        (primary, verifier)
    } else {
        for &r in &picked {
            if !matches!(r, "prover" | "verifier" | "draft_verifier") {
                if matches!(r, "planner" | "admin" | "trusted_verifier") {
                    return Err(DomainError::Forbidden(
                        "invite does not grant requested role".into(),
                    ));
                }
                return Err(DomainError::BadRequest("invalid requested role".into()));
            }
        }
        let primary = picked.contains("prover").then_some("prover");
        let verifier = (picked.contains("verifier") || picked.contains("draft_verifier"))
            .then_some("draft_verifier");
        (primary, verifier)
    };
    let mut issued = Vec::new();
    if let Some(p) = primary {
        issued.push(p.to_string());
    }
    if let Some(v) = verifier {
        issued.push(v.to_string());
    }
    if issued.is_empty() {
        return Err(DomainError::BadRequest("select at least one role".into()));
    }
    let primary_out = issued[0].clone();
    issued.sort();
    Ok((primary_out, issued))
}

/// Detect whether text contains a ProofMesh credential token pattern (mirrors `invites.py::SECRET_PATTERN`).
pub fn contains_proofmesh_secret(text: &str) -> bool {
    const PREFIXES: &[(&str, usize)] = &[
        ("pmi_", 24),
        ("pm_device_", 43),
        ("pm_dev_", 43),
        ("pm_setup_", 43),
        ("pm_recovery_", 43),
        ("pm_web_", 43),
        ("pm_agent_", 43),
        ("pm_inst_", 43),
        ("pmx_", 43),
        ("pm_", 43),
    ];
    let bytes = text.as_bytes();
    for &(prefix, suffix_len) in PREFIXES {
        let pbytes = prefix.as_bytes();
        let total = pbytes.len() + suffix_len;
        if bytes.len() < total {
            continue;
        }
        let mut idx = 0;
        while idx + total <= bytes.len() {
            if &bytes[idx..idx + pbytes.len()] == pbytes {
                let tail = &bytes[idx + pbytes.len()..idx + total];
                if tail
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return true;
                }
            }
            idx += 1;
        }
    }
    false
}

/// Strip Cc control characters (keeping newlines/tabs) plus invisible bidi/zero-width/tag format characters (#410).
pub fn clean_peer_text(value: &str) -> String {
    value
        .chars()
        .filter(|&c| {
            c == '\n' || c == '\t' || !c.is_control() && !crate::is_unsafe_invisible_char(c)
        })
        .collect()
}

/// Build the `__Host-proofmesh_session` Set-Cookie header value (`github_auth.py::web_cookie`).
pub fn format_github_web_cookie(value: &str, max_age_secs: i64) -> String {
    format!(
        "{GITHUB_SESSION_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goldbach_draft_roles_preserve_the_primary_member_role() {
        let draft = "draft_verifier";
        assert!(is_verifier_role(draft));
        let (primary, roles) = validate_member_roles(&[draft.into()], Some(draft)).unwrap();
        assert_eq!(primary, draft);
        assert_eq!(roles, [draft]);
        let (primary, _) = validate_member_roles(&["prover".into(), draft.into()], None).unwrap();
        assert_eq!(primary, "prover");
        assert!(matches!(
            validate_member_roles(&["verifier".into(), draft.into()], None),
            Err(DomainError::BadRequest(message)) if message == "conflicting verifier roles"
        ));
    }

    #[test]
    fn adding_ordinary_roles_keeps_stronger_grants() {
        let requested = vec!["prover".to_string(), "draft_verifier".to_string()];
        for current in [
            vec!["admin".to_string()],
            vec!["planner".to_string(), "trusted_verifier".to_string()],
            vec!["prover".to_string(), "verifier".to_string()],
        ] {
            assert_eq!(extend_member_roles(&current, &requested), current);
        }
    }

    #[test]
    fn member_id_matches_ascii_32_contract() {
        assert_eq!(validate_member_id("  Ada_01-x.y ").unwrap(), "Ada_01-x.y");
        assert!(validate_member_id("").is_err());
        assert!(validate_member_id("-bad").is_err());
        assert!(validate_member_id(&"a".repeat(33)).is_err());
        assert!(validate_member_id("中文名").is_err());
    }

    #[test]
    fn redeemed_roles_matches_invites_py() {
        let (primary, roles) =
            resolve_redeemed_roles("planner", Some(&["planner".into(), "verifier".into()]))
                .unwrap();
        assert_eq!(primary, "planner");
        assert_eq!(roles, vec!["draft_verifier", "planner"]);

        let err = resolve_redeemed_roles("prover", Some(&["planner".into()])).unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));

        let err =
            resolve_redeemed_roles("planner", Some(&["trusted_verifier".into()])).unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));
    }

    #[test]
    fn secret_pattern_detects_tokens_and_ignores_normal_text() {
        let fake_invite = format!("pmi_{}", "a".repeat(24));
        let fake_agent = format!("pm_agent_{}", "B".repeat(43));
        assert!(contains_proofmesh_secret(&fake_invite));
        assert!(contains_proofmesh_secret(&format!("note: {fake_agent}!")));
        assert!(!contains_proofmesh_secret("pm_short_token"));
    }

    #[test]
    fn secret_hint_matches_python_format() {
        assert_eq!(secret_hint("pmi_1234567890abcdef"), "pmi_12…cdef");
    }
}
