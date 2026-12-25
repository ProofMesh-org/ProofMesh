//! Account, Prover instance, Personal Access Token (`pmt_`), 3-tier role,
//! admin control, and schema migration domain types.
//!
//! Strictly I/O-free and framework-free.

use crate::DomainError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Schema migration handover contract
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
/// `checksum` is the `sha256(name + "\0" + sql)` fingerprint;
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
// Prover instances (/api/me/agents/*)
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
// 3-tier roles & Personal Access Tokens (`pmt_`)
// ---------------------------------------------------------------------------

/// Canonical 3-tier role model (`member` / `maintainer` / `admin`).
///
/// Internally normalized onto the existing authorization tokens
/// (`prover` / `planner` / `admin`) so Verifier, Goldbach, and Projects
/// business logic stay untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalRole {
    Member,
    Maintainer,
    Admin,
}

impl CanonicalRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Maintainer => "maintainer",
            Self::Admin => "admin",
        }
    }

    pub const fn internal_role(self) -> &'static str {
        match self {
            Self::Member => "prover",
            Self::Maintainer => "planner",
            Self::Admin => "admin",
        }
    }

    pub fn from_role_str(role: &str) -> Option<Self> {
        match role {
            "member" | "prover" => Some(Self::Member),
            "maintainer" | "planner" => Some(Self::Maintainer),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn tier_for_roles(roles: &[String]) -> Self {
        if roles.iter().any(|r| r == "admin") {
            Self::Admin
        } else if roles
            .iter()
            .any(|r| matches!(r.as_str(), "planner" | "maintainer"))
        {
            Self::Maintainer
        } else {
            Self::Member
        }
    }
}

/// Normalize external 3-tier role aliases onto internal authorization tokens.
pub fn normalize_role_token(role: &str) -> &str {
    match role {
        "member" => "prover",
        "maintainer" => "planner",
        other => other,
    }
}

/// Returns true when a member holding `member_roles` (normalized internal
/// tokens, with legacy `"verifier"` normalized to `"draft_verifier"`) is
/// permitted to exercise `requested`.
pub fn member_allows_role(member_roles: &BTreeSet<String>, requested: &str) -> bool {
    match normalize_role_token(requested) {
        "admin" => member_roles.contains("admin"),
        "planner" => member_roles.contains("planner") || member_roles.contains("admin"),
        "prover" => {
            member_roles.contains("prover")
                || member_roles.contains("planner")
                || member_roles.contains("admin")
        }
        "trusted_verifier" => {
            member_roles.contains("trusted_verifier") || member_roles.contains("admin")
        }
        "draft_verifier" | "verifier" => {
            member_roles.contains("draft_verifier")
                || member_roles.contains("trusted_verifier")
                || member_roles.contains("admin")
        }
        _ => false,
    }
}

/// Normalizes a slice of raw role strings into the canonical internal role set.
pub fn normalize_role_set(roles: &[String]) -> BTreeSet<String> {
    roles
        .iter()
        .map(|r| {
            let norm = normalize_role_token(r.as_str());
            if norm == "verifier" {
                "draft_verifier".to_string()
            } else {
                norm.to_string()
            }
        })
        .collect()
}

/// Intersects a dynamic token's recorded roles against the member's current
/// effective roles (#1050). Returns an empty vec when the member was removed or
/// no token role remains authorized.
pub fn effective_token_roles(token_roles: &[String], member_roles: &[String]) -> Vec<String> {
    let member_set = normalize_role_set(member_roles);
    if member_set.is_empty() {
        return Vec::new();
    }
    let mut kept = BTreeSet::new();
    for raw in token_roles {
        let norm = normalize_role_token(raw.as_str());
        let canonical = if norm == "verifier" {
            "draft_verifier"
        } else {
            norm
        };
        if member_allows_role(&member_set, canonical) {
            kept.insert(canonical.to_string());
        }
    }
    kept.into_iter().collect()
}

pub const PAT_PREFIX: &str = "pmt_";
pub const PAT_MAX_ACTIVE_PER_MEMBER: i64 = 20;
pub const PAT_CREATE_NOTICE: &str = "This token is shown only once. Save it in PROOFMESH_TOKEN.";

/// Minimal member grants seeded automatically on first GitHub login.
pub const DEFAULT_NEW_MEMBER_GRANTS: &[&str] = &["draft_verifier", "prover"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatePatInput {
    pub label: String,
    pub roles: Option<Vec<String>>,
    pub expires_hours: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertPatParams {
    pub token_id: String,
    pub token_hash: String,
    pub token_hint: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub label: String,
    pub created_by: String,
    pub created_at: f64,
    pub expires_at: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberPatRecord {
    pub token_id: String,
    pub token_hint: String,
    pub label: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub revoked_at: Option<f64>,
    pub last_used_at: Option<f64>,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatedPat {
    #[serde(flatten)]
    pub pat: MemberPatRecord,
    pub token: String,
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminMemberTokenRecord {
    /// Derived participant verifier worker alias (`draft-<12hex>`) for active
    /// verifier PATs. Display/audit correlation only; not an authorization key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_worker_id: Option<String>,
    pub token_id: Option<String>,
    pub token_hint: String,
    pub label: String,
    pub member_id: String,
    pub role: String,
    pub roles: Vec<String>,
    pub created_at: Option<f64>,
    pub expires_at: Option<f64>,
    pub revoked_at: Option<f64>,
    pub last_used_at: Option<f64>,
    pub active: bool,
    pub source: String,
}

// ---------------------------------------------------------------------------
// GitHub Web OAuth flows & sessions
// ---------------------------------------------------------------------------

pub const GITHUB_SESSION_COOKIE: &str = "__Host-proofmesh_session";
pub const GITHUB_WEB_TOKEN_PREFIX: &str = "pm_web_";
pub const GITHUB_FLOW_TTL_SECS: f64 = 600.0;
pub const GITHUB_SESSION_TTL_SECS: f64 = 8.0 * 3600.0;

/// Persistent GitHub CLI Device Flow record stored in `github_device_flows` (`C-021`).
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDeviceFlowRecord {
    pub device_code: String,
    pub roles: Vec<String>,
    pub expires_at: f64,
    pub next_poll_at: f64,
    pub poll_interval: u64,
}

pub fn empty_github_work() -> serde_json::Value {
    serde_json::json!({"active":{"total":0,"nodes":[]},"solved":{"total":0,"nodes":[]}})
}

pub enum GitHubManagement {
    List,
    Membership {
        uid: i64,
        roles: Option<Vec<String>>,
        expected_roles: Option<Vec<String>>,
    },
}

/// Account snapshot returned by `POST /auth/github/account`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAccountRead {
    pub work: serde_json::Value,
    pub verifier_history: Vec<serde_json::Value>,
    pub verifier_mode: String,
    pub github_id: i64,
    pub login: String,
    pub member_id: Option<String>,
    pub tier: Option<CanonicalRole>,
    pub roles: Vec<String>,
    pub pending: Option<String>,
    pub devices: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Global notices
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
// Pure contract validators
// ---------------------------------------------------------------------------

/// Validate `member_id`: `^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$` (ASCII, trimmed).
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

/// Validate a Prover slot number (`1..=32`).
pub fn validate_prover_slot(slot: i32) -> Result<i32, DomainError> {
    if !(1..=PROVER_MAX_INSTANCES).contains(&slot) {
        return Err(DomainError::BadRequest(format!(
            "slot must be an integer from 1 to {PROVER_MAX_INSTANCES}"
        )));
    }
    Ok(slot)
}

/// Format a credential hint as `<first 6 chars>…<last 4 chars>`.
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

/// Validate a set of member roles, accepting both the canonical 3-tier names
/// (`member`, `maintainer`, `admin`) and internal/verifier roles (`prover`,
/// `planner`, `admin`, `verifier`, `trusted_verifier`, `draft_verifier`).
/// Returns `(primary_role, sorted_roles)` normalized onto internal tokens.
pub fn validate_member_roles(
    roles: &[String],
    declared_primary: Option<&str>,
) -> Result<(String, Vec<String>), DomainError> {
    if roles.is_empty() {
        return Err(DomainError::BadRequest("invalid member roles".into()));
    }
    let mut unique = BTreeSet::new();
    for r in roles {
        let normalized = normalize_role_token(r.as_str());
        if !matches!(
            normalized,
            "prover" | "planner" | "admin" | "verifier" | "trusted_verifier" | "draft_verifier"
        ) {
            return Err(DomainError::BadRequest("invalid member roles".into()));
        }
        unique.insert(normalized.to_string());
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
        if normalize_role_token(declared) != primary {
            return Err(DomainError::BadRequest(
                "role must match the primary role".into(),
            ));
        }
    }
    Ok((primary, unique.into_iter().collect()))
}

/// Detect whether text contains a ProofMesh credential token pattern.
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
        ("pmt_", 43),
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

/// Build the `__Host-proofmesh_session` Set-Cookie header value.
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
    fn canonical_three_tier_roles_normalize_cleanly() {
        let (primary, roles) = validate_member_roles(&["member".into()], None).unwrap();
        assert_eq!(primary, "prover");
        assert_eq!(roles, vec!["prover"]);
        assert_eq!(CanonicalRole::tier_for_roles(&roles), CanonicalRole::Member);

        let (primary, roles) = validate_member_roles(&["maintainer".into()], None).unwrap();
        assert_eq!(primary, "planner");
        assert_eq!(roles, vec!["planner"]);
        assert_eq!(
            CanonicalRole::tier_for_roles(&roles),
            CanonicalRole::Maintainer
        );

        let (primary, roles) = validate_member_roles(&["admin".into()], None).unwrap();
        assert_eq!(primary, "admin");
        assert_eq!(roles, vec!["admin"]);
        assert_eq!(CanonicalRole::tier_for_roles(&roles), CanonicalRole::Admin);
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
    fn secret_pattern_detects_tokens_and_ignores_normal_text() {
        let fake_pat = format!("pmt_{}", "a".repeat(43));
        let fake_agent = format!("pm_agent_{}", "B".repeat(43));
        assert!(contains_proofmesh_secret(&fake_pat));
        assert!(contains_proofmesh_secret(&format!("note: {fake_agent}!")));
        assert!(!contains_proofmesh_secret("pmt_short_token"));
        assert!(!contains_proofmesh_secret("pm_short_token"));
    }

    #[test]
    fn secret_hint_matches_format() {
        assert_eq!(secret_hint("pmt_1234567890abcdef"), "pmt_12…cdef");
    }

    #[test]
    fn effective_token_roles_blocks_downgraded_grants_and_preserves_promoted_subsets() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        // Downgraded admin loses admin PAT completely.
        assert!(effective_token_roles(&s(&["admin"]), &s(&["prover"])).is_empty());
        assert!(effective_token_roles(&s(&["admin"]), &s(&["planner"])).is_empty());
        assert!(effective_token_roles(&s(&["admin"]), &s(&[])).is_empty());
        // Downgraded trusted_verifier loses trusted_verifier while keeping prover.
        assert_eq!(
            effective_token_roles(
                &s(&["prover", "trusted_verifier"]),
                &s(&["prover", "draft_verifier"]),
            ),
            s(&["prover"])
        );
        // Promotion preserves least-privilege scoped PATs.
        assert_eq!(
            effective_token_roles(&s(&["prover"]), &s(&["planner"])),
            s(&["prover"])
        );
        assert_eq!(
            effective_token_roles(&s(&["draft_verifier"]), &s(&["trusted_verifier"])),
            s(&["draft_verifier"])
        );
    }
}
