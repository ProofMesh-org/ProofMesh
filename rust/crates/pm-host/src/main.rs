//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together, and the only crate allowed to depend on an HTTP client.

mod fallback;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{
    DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery, HOST_VERSION, SERVICE_NAME,
};
use pm_router::{
    build_router, now_seconds, AppState, FallbackHandler, ReadService, RouteGroup, RuntimeFlags,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute, StaticMember, StaticTokenConfig};
use pm_service::live::tiers::{canonical_model_name, TierConfig, TierRules};
use pm_service::live::LiveSnapshot;
use pm_service::ServiceRegistry;
use serde_json::Value;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::fallback::{ProxyFallback, Upstream};

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Mirrors Python's `public_live_cache_seconds`: anonymous `/api/cluster/live`
/// snapshots are reused for this long.
const DEFAULT_PUBLIC_LIVE_CACHE_SECS: u64 = 2;
const DEFAULT_L1_SANDBOX: &str = "remote";

/// A static member credential declared on the command line/environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMemberToken {
    pub member_id: String,
    pub token: String,
    pub roles: Vec<String>,
}

/// Values the Python Host exposes from verifier configuration but that the
/// Phase 1 `pm-service` health payload does not carry yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthExtras {
    pub l1_sandbox: String,
    pub unsafe_host_l1: bool,
    pub metacognition: bool,
}

/// Host configuration resolved from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub fallback_upstream: Option<String>,
    pub routes: BTreeSet<RouteGroup>,
    pub timeout: Duration,
    /// Router deadline for forwarded requests; `None` means no router deadline.
    pub fallback_timeout: Option<Duration>,
    pub public_live_cache: Duration,
    pub l1_sandbox: String,
    pub unsafe_host_l1: bool,
    pub tier_overrides: TierRules,
    pub member_tier_overrides: BTreeMap<String, TierRules>,
    pub allow_unwired: bool,
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    pub github_login: bool,
    pub github_enforced: bool,
    pub public_dashboard: bool,
    pub host_token: Option<String>,
    pub member_tokens: Vec<StaticMemberToken>,
    pub pg_schema: Option<String>,
    pub pg_max_connections: u32,
    pub pg_statement_timeout: Option<Duration>,
}

impl HostConfig {
    /// Reads the configuration from the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads the configuration through an injectable lookup (used by tests).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let bind_raw = lookup("PROOFMESH_RUST_BIND")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BIND_ADDR.to_string());
        let bind = bind_raw
            .parse::<SocketAddr>()
            .map_err(|error| format!("invalid PROOFMESH_RUST_BIND {bind_raw:?}: {error}"))?;

        let allow_public_bind = flag(&lookup, "PROOFMESH_RUST_ALLOW_PUBLIC_BIND");
        if !bind.ip().is_loopback() && !allow_public_bind {
            return Err(format!(
                "PROOFMESH_RUST_BIND {bind} is not loopback; set \
                 PROOFMESH_RUST_ALLOW_PUBLIC_BIND=1 to serve a public interface"
            ));
        }

        let database_url =
            lookup("PROOFMESH_DATABASE_URL").filter(|value| !value.trim().is_empty());
        let fallback_upstream =
            lookup("PROOFMESH_FALLBACK_UPSTREAM").filter(|value| !value.trim().is_empty());
        if let Some(raw) = &fallback_upstream {
            let url = Upstream::validate(raw)
                .map_err(|error| format!("invalid PROOFMESH_FALLBACK_UPSTREAM {raw:?}: {error}"))?;
            let host = url.host_str().unwrap_or_default();
            if !is_loopback_host(host) && !flag(&lookup, "PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM") {
                return Err(format!(
                    "PROOFMESH_FALLBACK_UPSTREAM {raw:?} is not loopback; the proxy forwards \
                     member credentials, set PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM=1 to allow it"
                ));
            }
        }

        let timeout_secs = match lookup("PROOFMESH_RUST_TIMEOUT_SECS") {
            Some(raw) => raw
                .trim()
                .parse::<u64>()
                .map_err(|error| format!("invalid PROOFMESH_RUST_TIMEOUT_SECS {raw:?}: {error}"))?,
            None => DEFAULT_TIMEOUT_SECS,
        };
        if timeout_secs == 0 {
            return Err("PROOFMESH_RUST_TIMEOUT_SECS must be positive".into());
        }

        let public_live_cache_secs = match lookup("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<f64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS {raw:?}: {error}")
                })?;
                if !value.is_finite() || !(0.0..=3600.0).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS {raw:?} must be between 0 and 3600"
                    ));
                }
                value
            }
            None => DEFAULT_PUBLIC_LIVE_CACHE_SECS as f64,
        };

        let l1_sandbox = match lookup("PROOFMESH_RUST_L1_SANDBOX")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(value) => {
                if !matches!(
                    value.as_str(),
                    "auto" | "docker" | "bwrap" | "none" | "remote"
                ) {
                    return Err(format!(
                        "invalid PROOFMESH_RUST_L1_SANDBOX {value:?}; \
                         expected auto, docker, bwrap, none or remote"
                    ));
                }
                value
            }
            None => DEFAULT_L1_SANDBOX.to_string(),
        };
        let tier_overrides = match lookup("PROOFMESH_RUST_TIER_OVERRIDES") {
            Some(raw) => parse_tier_rules(&raw, "PROOFMESH_RUST_TIER_OVERRIDES", ';')?,
            None => Vec::new(),
        };
        let member_tier_overrides = match lookup("PROOFMESH_RUST_MEMBER_TIER_OVERRIDES") {
            Some(raw) => parse_member_tier_rules(&raw)?,
            None => BTreeMap::new(),
        };

        // `PROOFMESH_RUST_TAKEOVER` stays supported as the pre-#316 spelling.
        let routes = match (
            lookup("PROOFMESH_RUST_ROUTES"),
            lookup("PROOFMESH_RUST_TAKEOVER"),
        ) {
            (Some(raw), Some(_)) => {
                tracing::warn!(
                    "PROOFMESH_RUST_TAKEOVER is deprecated; PROOFMESH_RUST_ROUTES takes precedence"
                );
                parse_routes(&raw, "PROOFMESH_RUST_ROUTES", false)?
            }
            (Some(raw), None) => parse_routes(&raw, "PROOFMESH_RUST_ROUTES", false)?,
            (None, Some(raw)) => parse_routes(&raw, "PROOFMESH_RUST_TAKEOVER", true)?,
            (None, None) => RouteGroup::ALL.into_iter().collect(),
        };

        let allow_unwired = flag(&lookup, "PROOFMESH_RUST_ALLOW_UNWIRED");
        if database_url.is_none() && !allow_unwired {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }

        let host_token = lookup("PROOFMESH_RUST_HOST_TOKEN")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let member_tokens = match lookup("PROOFMESH_RUST_MEMBER_TOKENS") {
            Some(raw) => parse_member_tokens(&raw)?,
            None => load_python_member_tokens(&lookup)?,
        };
        let github_login = flag(&lookup, "PROOFMESH_RUST_GITHUB_LOGIN");
        let github_enforced = flag(&lookup, "PROOFMESH_RUST_GITHUB_ENFORCED");
        let fallback_timeout = match lookup("PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS {raw:?}: {error}")
                })?;
                // `0` leaves the fallback path without a router deadline.
                (value > 0).then(|| Duration::from_secs(value))
            }
            None => None,
        };
        let pg_schema = lookup("PROOFMESH_RUST_PG_SCHEMA")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let pg_max_connections = match lookup("PROOFMESH_RUST_PG_MAX_CONNECTIONS") {
            Some(raw) => raw.trim().parse::<u32>().map_err(|error| {
                format!("invalid PROOFMESH_RUST_PG_MAX_CONNECTIONS {raw:?}: {error}")
            })?,
            None => 8,
        };
        let pg_statement_timeout = match lookup("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS") {
            Some(raw) => {
                let millis = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS {raw:?}: {error}")
                })?;
                (millis > 0).then(|| Duration::from_millis(millis))
            }
            None => None,
        };
        // A GitHub-login deployment authenticates against PostgreSQL, so static
        // tokens are optional there; with no credential source at all every
        // authenticated route would answer 401.
        if host_token.is_none() && member_tokens.is_empty() && !allow_unwired && !github_login {
            return Err(
                "configure PROOFMESH_RUST_HOST_TOKEN, PROOFMESH_RUST_MEMBER_TOKENS or \
                 PROOFMESH_TOKENS, or enable PROOFMESH_RUST_GITHUB_LOGIN, otherwise every \
                 authenticated route stays unreachable"
                    .into(),
            );
        }

        Ok(Self {
            bind,
            database_url,
            fallback_upstream,
            routes,
            timeout: Duration::from_secs(timeout_secs),
            fallback_timeout,
            public_live_cache: Duration::from_secs_f64(public_live_cache_secs),
            l1_sandbox,
            unsafe_host_l1: flag(&lookup, "PROOFMESH_RUST_UNSAFE_HOST_L1"),
            tier_overrides,
            member_tier_overrides,
            allow_unwired,
            metacognition: flag(&lookup, "PROOFMESH_RUST_METACOGNITION"),
            client_artifacts_hosted: flag(&lookup, "PROOFMESH_RUST_CLIENT_ARTIFACTS"),
            github_login,
            github_enforced,
            public_dashboard: match lookup("PROOFMESH_RUST_PUBLIC_DASHBOARD")
                .map(|value| value.trim().to_lowercase())
            {
                None => true,
                Some(value) => match value.as_str() {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => {
                        return Err(format!(
                            "invalid PROOFMESH_RUST_PUBLIC_DASHBOARD {value:?}; \
                             expected 1/0, true/false, yes/no or on/off"
                        ))
                    }
                },
            },
            host_token,
            member_tokens,
            pg_schema,
            pg_max_connections,
            pg_statement_timeout,
        })
    }
}

fn flag(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    lookup(key).is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // `Url::host_str()` keeps the brackets around IPv6 literals.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_routes(
    raw: &str,
    source: &str,
    allow_empty: bool,
) -> Result<BTreeSet<RouteGroup>, String> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("none") {
        return Ok(BTreeSet::new());
    }
    if raw.is_empty() {
        if allow_empty {
            return Ok(BTreeSet::new());
        }
        return Err(format!(
            "{source} is empty; set `none` to hand every route back"
        ));
    }
    let parts: Vec<&str> = raw.split(',').collect();
    let mut routes = BTreeSet::new();
    for (index, part) in parts.iter().enumerate() {
        let part = part.trim();
        if part.is_empty() {
            // A trailing comma is a common template artefact; empty entries in
            // the middle are configuration mistakes.
            if index + 1 == parts.len() {
                continue;
            }
            return Err(format!("invalid {source} {raw:?}; empty route name"));
        }
        routes.insert(RouteGroup::parse(part)?);
    }
    Ok(routes)
}

/// `PROOFMESH_RUST_MEMBER_TOKENS` format: `member_id:token:role[,role];...`.
fn parse_member_tokens(raw: &str) -> Result<Vec<StaticMemberToken>, String> {
    let mut members = Vec::new();
    for entry in raw.split(';').filter(|entry| !entry.trim().is_empty()) {
        // `member_id:token:roles`; a token may itself contain ':' so peel the
        // role list off the right and the member id off the left.
        let (left, roles_raw) = entry.trim().rsplit_once(':').ok_or_else(|| {
            format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; expected member_id:token:roles"
            )
        })?;
        let (member_id, token) = left.split_once(':').ok_or_else(|| {
            format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; expected member_id:token:roles"
            )
        })?;
        let member_id = member_id.trim();
        let token = token.trim();
        if member_id.is_empty() || token.is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; member_id and token must not be empty"
            ));
        }
        let roles: Vec<String> = roles_raw
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .map(str::to_string)
            .collect();
        if roles.is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; roles must not be empty"
            ));
        }
        members.push(StaticMemberToken {
            member_id: member_id.to_string(),
            token: token.to_string(),
            roles,
        });
    }
    Ok(members)
}

/// Loads the Python Host's static roster from `PROOFMESH_TOKENS` (JSON on the
/// environment) or `PROOFMESH_TOKENS_FILE`, so one roster can serve both hosts.
fn load_python_member_tokens(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<StaticMemberToken>, String> {
    if let Some(raw) = lookup("PROOFMESH_TOKENS") {
        return parse_python_tokens(&raw, "PROOFMESH_TOKENS");
    }
    match lookup("PROOFMESH_TOKENS_FILE") {
        Some(path) => {
            let raw = std::fs::read_to_string(&path)
                .map_err(|error| format!("cannot read PROOFMESH_TOKENS_FILE {path:?}: {error}"))?;
            parse_python_tokens(&raw, "PROOFMESH_TOKENS_FILE")
        }
        None => Ok(Vec::new()),
    }
}

/// Parses the Python Host's `PROOFMESH_TOKENS` JSON map:
/// `{"secret": {"member_id": "...", "role": "prover", "roles": [...]}}`.
fn parse_python_tokens(raw: &str, source: &str) -> Result<Vec<StaticMemberToken>, String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| format!("invalid {source} JSON: {error}"))?;
    let Some(map) = value.as_object() else {
        return Err(format!("{source} must be a JSON object of secret -> identity"));
    };
    let mut members = Vec::with_capacity(map.len());
    for (secret, identity) in map {
        let Some(identity) = identity.as_object() else {
            return Err(format!("{source} entry {secret:?} must be an object"));
        };
        let member_id = identity
            .get("member_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{source} entry {secret:?} needs a member_id"))?;
        let mut roles: Vec<String> = match identity.get("roles") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|role| !role.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        if roles.is_empty() {
            if let Some(role) = identity.get("role").and_then(Value::as_str) {
                let role = role.trim();
                if !role.is_empty() {
                    roles.push(role.to_string());
                }
            }
        }
        if roles.is_empty() {
            return Err(format!("{source} entry {secret:?} needs role or roles"));
        }
        if !valid_member_id(member_id) {
            return Err(format!("{source} entry {secret:?} has an invalid member_id"));
        }
        members.push(StaticMemberToken {
            member_id: member_id.to_string(),
            token: secret.clone(),
            roles,
        });
    }
    Ok(members)
}

/// Mirrors `model_tiers._ALIASES` so override keys resolve like the Python host.
const TIER_ALIASES: &[(&str, &str)] = &[
    ("gemini-neon", "gemini-4-neon"),
    ("big-fat-fish-v4.1-flash", "deepseek-v4.1-flash"),
    ("k3.1-pro", "kimi-k3.1-pro"),
    ("tencent-hunyuan-hy", "hy4"),
    ("hy4-preview", "hy4"),
    ("deepseek-flash", "deepseek-v4.1-flash"),
    ("gpt-6.2astra", "gpt-6.2-astra"),
];

/// Mirrors `model_tiers._normalize_name`: lowercase, collapse whitespace and
/// underscores, strip gateway prefixes and normalise `claude-x-1.2`.
fn normalize_model_form(value: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for ch in value.trim().to_lowercase().chars() {
        if ch == '_' || ch.is_whitespace() {
            separator = true;
            continue;
        }
        if separator {
            out.push('-');
        }
        separator = false;
        out.push(ch);
    }
    for prefix in [
        "openai/",
        "codex/",
        "anthropic/",
        "google/",
        "deepseek/",
        "moonshot/",
        "minimax/",
    ] {
        while let Some(stripped) = out.strip_prefix(prefix) {
            out = stripped.to_string();
        }
    }
    if separator {
        out.push('-');
    }
    // `claude-sonnet-4.6` -> `claude-sonnet-4-6`; `claude-4.6` stays as-is,
    // exactly like `model_tiers.canonical_model_name`.
    if let Some((head, tail)) = out.split_once('.') {
        let mut parts = head.split('-');
        if parts.next() == Some("claude") {
            let family: Vec<&str> = parts.collect();
            if family.len() == 2
                && !family[0].is_empty()
                && family[0].chars().all(|ch| ch.is_ascii_lowercase())
                && !family[1].is_empty()
                && family[1].chars().all(|ch| ch.is_ascii_digit())
                && !tail.is_empty()
                && tail.chars().all(|ch| ch.is_ascii_digit())
            {
                return format!("{head}-{tail}");
            }
        }
    }
    out
}

fn apply_tier_alias(name: &str) -> String {
    TIER_ALIASES
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
        .unwrap_or_else(|| name.to_string())
}

/// Mirrors `model_tiers.override_pattern`: canonicalises the key but keeps
/// effort suffixes, so `deepseek-*-max` keeps matching only that variant.
fn override_pattern(value: &str) -> String {
    apply_tier_alias(&normalize_model_form(value))
}

/// `[a-z0-9*?][a-z0-9.*?+:/-]{0,95}`.
fn valid_override_pattern(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit() || first == '*' || first == '?') {
        return false;
    }
    if pattern.chars().count() > 96 {
        return false;
    }
    chars.all(|ch| {
        ch.is_ascii_lowercase()
            || ch.is_ascii_digit()
            || matches!(ch, '.' | '*' | '?' | '+' | ':' | '/' | '-')
    })
}

/// `[A-Za-z0-9][A-Za-z0-9._-]{0,31}`.
fn valid_member_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || value.chars().count() > 32 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// `PROOFMESH_RUST_TIER_OVERRIDES` format: `pattern=tier;pattern=tier`.
///
/// Mirrors `model_tiers.validate_tier_overrides`: canonical keys, `S/A/B/C`
/// tiers, no duplicates, and exact keys must already be canonical.
fn parse_tier_rules(raw: &str, source: &str, separator: char) -> Result<TierRules, String> {
    if raw.trim().is_empty() {
        return Err(format!(
            "{source} is empty; omit it to keep the built-in catalogue"
        ));
    }
    let mut rules: TierRules = Vec::new();
    for entry in raw
        .split(separator)
        .filter(|entry| !entry.trim().is_empty())
    {
        let (pattern, tier) = entry
            .split_once('=')
            .ok_or_else(|| format!("invalid {source} entry {entry:?}; expected pattern=tier"))?;
        let pattern = override_pattern(pattern.trim());
        let tier = tier.trim();
        if !matches!(tier, "S" | "A" | "B" | "C") {
            return Err(format!(
                "invalid {source} entry {entry:?}; tier must be S, A, B or C"
            ));
        }
        if !valid_override_pattern(&pattern) {
            return Err(format!(
                "invalid {source} entry {entry:?}; invalid model pattern {pattern:?}"
            ));
        }
        if rules.iter().any(|(existing, _)| existing == &pattern) {
            return Err(format!(
                "invalid {source} entry {entry:?}; duplicate model pattern {pattern:?}"
            ));
        }
        let has_glob = pattern.contains(['*', '?']);
        if !has_glob && canonical_model_name(&pattern) != pattern {
            return Err(format!(
                "invalid {source} entry {entry:?}; {pattern:?} is not a canonical model \
                 name and would never match; drop the effort suffix"
            ));
        }
        rules.push((pattern, tier.to_string()));
    }
    if rules.is_empty() {
        return Err(format!(
            "{source} has no rules; remove it to keep the built-in catalogue"
        ));
    }
    Ok(rules)
}

/// `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` format: `member:rule|rule;member:...`.
///
/// Mirrors `model_tiers.validate_member_tier_overrides`: bounded member ids,
/// at most 1024 members, and exact model names only.
fn parse_member_tier_rules(raw: &str) -> Result<BTreeMap<String, TierRules>, String> {
    if raw.trim().is_empty() {
        return Err("PROOFMESH_RUST_MEMBER_TIER_OVERRIDES is empty; omit it instead".into());
    }
    let mut overrides: BTreeMap<String, TierRules> = BTreeMap::new();
    for entry in raw.split(';').filter(|entry| !entry.trim().is_empty()) {
        let (member, rules_raw) = entry.split_once(':').ok_or_else(|| {
            format!(
                "invalid PROOFMESH_RUST_MEMBER_TIER_OVERRIDES entry {entry:?}; expected member:pattern=tier"
            )
        })?;
        let member = member.trim();
        if !valid_member_id(member) {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TIER_OVERRIDES entry {entry:?}; invalid member id"
            ));
        }
        if rules_raw.trim().is_empty() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TIER_OVERRIDES entry {entry:?}; \
                 at least one pattern=tier rule is required"
            ));
        }
        let rules = parse_tier_rules(rules_raw, "PROOFMESH_RUST_MEMBER_TIER_OVERRIDES", '|')?;
        if rules
            .iter()
            .any(|(pattern, _)| pattern.contains(['*', '?']))
        {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TIER_OVERRIDES entry {entry:?}; \
                 member rules require exact model names"
            ));
        }
        if overrides.insert(member.to_string(), rules).is_some() {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TIER_OVERRIDES entry {entry:?}; \
                 duplicate member {member:?}"
            ));
        }
    }
    if overrides.len() > 1024 {
        return Err("PROOFMESH_RUST_MEMBER_TIER_OVERRIDES accepts at most 1024 members".into());
    }
    Ok(overrides)
}

fn runtime_info(config: &HostConfig) -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: config.public_dashboard,
        auth_required: true,
        github_login: config.github_login,
        endpoints: RuntimeEndpoints::default(),
    }
}

fn token_config(config: &HostConfig) -> StaticTokenConfig {
    let members = config
        .member_tokens
        .iter()
        .map(|entry| {
            (
                entry.token.clone(),
                StaticMember {
                    member_id: entry.member_id.clone(),
                    roles: entry.roles.clone(),
                },
            )
        })
        .collect();
    StaticTokenConfig {
        host_token: config.host_token.clone(),
        members,
        public_dashboard: config.public_dashboard,
        github_login: config.github_login,
        github_enforced: config.github_enforced,
    }
}

/// Adapter from the composition root's `ServiceRegistry` to the router's
/// [`ReadService`] boundary.
pub struct RegistryService<R, S> {
    registry: Arc<ServiceRegistry<R, S>>,
    /// Short-lived cache for the anonymous public snapshot; the Python host
    /// serves the same snapshot for `public_live_cache_seconds`.
    public_live_cache: SnapshotCache,
    health_extras: HealthExtras,
}

/// Anonymous public snapshot cache mirroring Python's `public_live_cache_seconds`.
struct SnapshotCache {
    ttl: Duration,
    slot: tokio::sync::Mutex<Option<(std::time::Instant, LiveSnapshot)>>,
}

impl SnapshotCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            slot: tokio::sync::Mutex::new(None),
        }
    }

    async fn cached(&self) -> Option<LiveSnapshot> {
        let guard = self.slot.lock().await;
        let (stored_at, snapshot) = guard.as_ref()?;
        (stored_at.elapsed() < self.ttl).then(|| snapshot.clone())
    }

    async fn store(&self, snapshot: LiveSnapshot) {
        *self.slot.lock().await = Some((std::time::Instant::now(), snapshot));
    }
}

impl<R, S> RegistryService<R, S> {
    pub fn new(
        registry: Arc<ServiceRegistry<R, S>>,
        public_live_cache_ttl: Duration,
        health_extras: HealthExtras,
    ) -> Self {
        Self {
            registry,
            public_live_cache: SnapshotCache::new(public_live_cache_ttl),
            health_extras,
        }
    }
}

#[async_trait]
impl<R, S> ReadService for RegistryService<R, S>
where
    R: Clone
        + pm_data::AuthRepository
        + pm_data::TaskRepository
        + pm_data::ClusterRepository
        + Send
        + Sync
        + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.registry.live.runtime()
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.registry.auth.authorize(credentials, route, now).await
    }

    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        let mut payload = self.registry.live.health_for(auth).await?;
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "l1_sandbox".to_string(),
                Value::String(self.health_extras.l1_sandbox.clone()),
            );
            object.insert(
                "unsafe_host_l1".to_string(),
                Value::Bool(self.health_extras.unsafe_host_l1),
            );
            object.insert(
                "metacognition".to_string(),
                Value::Bool(self.health_extras.metacognition),
            );
        }
        Ok(payload)
    }

    fn model_tiers(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry.live.model_tiers_for(auth, model_id)
    }

    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        let cacheable = public && !auth.authenticated();
        if cacheable {
            if let Some(snapshot) = self.public_live_cache.cached().await {
                return Ok(snapshot);
            }
        }
        let snapshot = self
            .registry
            .live
            .cluster_live(auth, now, public, host_started_at, online_window_seconds)
            .await?;
        if cacheable {
            self.public_live_cache.store(snapshot.clone()).await;
        }
        Ok(snapshot)
    }

    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.registry
            .live
            .notice_page(auth, now, true, after_id, unread)
            .await
    }

    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.registry.workbench.list_tasks(auth, now, query).await
    }
}

/// Fail-closed service used when the host is started without PostgreSQL.
pub struct UnwiredReadService;

fn unwired() -> DomainError {
    DomainError::ServiceUnavailable("PostgreSQL repository is not wired".into())
}

#[async_trait]
impl ReadService for UnwiredReadService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        Err(unwired())
    }

    async fn authorize(
        &self,
        _credentials: Credentials<'_>,
        _route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        Err(unwired())
    }

    async fn health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Err(unwired())
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        _model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        Err(unwired())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(unwired())
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Err(unwired())
    }
}

/// Builds the PostgreSQL pool configuration from the environment overrides.
fn pool_config(config: &HostConfig, dsn: &str) -> PgPoolConfig {
    let mut pool = PgPoolConfig::new(dsn);
    if let Some(schema) = &config.pg_schema {
        pool = pool.with_schema(schema);
    }
    pool.max_connections = config.pg_max_connections;
    pool.statement_timeout = config.pg_statement_timeout;
    pool
}

/// Builds the real service graph: PostgreSQL pool → `pm-data` → `pm-service`.
///
/// The pool is opened eagerly, so an unreachable database fails startup
/// instead of leaving a host that reports itself as wired while serving 503s.
pub async fn build_host_service(config: &HostConfig) -> Result<Arc<dyn ReadService>, String> {
    match &config.database_url {
        Some(dsn) => {
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let repositories = PgRepositories::new(pool.clone());
            let system = PgSystemRepository::new(pool, runtime_info(config));
            let registry = ServiceRegistry::new(
                repositories,
                system,
                token_config(config),
                TierConfig {
                    tier_overrides: config.tier_overrides.clone(),
                    member_tier_overrides: config.member_tier_overrides.clone(),
                },
            );
            Ok(Arc::new(RegistryService::new(
                Arc::new(registry),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            )))
        }
        None if config.allow_unwired => Ok(Arc::new(UnwiredReadService)),
        None => {
            Err("PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into())
        }
    }
}

/// Builds the fully wired router used by both `main` and the host tests.
///
/// Every `RouteGroup` has a handler in this build (`pm_router::WIRED_GROUPS`
/// equals `RouteGroup::ALL`); adding a seventh group means adding its handler
/// and its `WIRED_GROUPS` entry together, and
/// `every_wired_group_is_registered_by_build_router` in `pm-router` fails if
/// the handler is missing.
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    // Validate the upstream before opening a pool so a typo cannot cost a
    // database connection attempt first.
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let service = build_host_service(config).await?;
    let state = AppState::new(service)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_fallback_timeout(config.fallback_timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(build_router(state))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = HostConfig::from_env().map_err(|error| format!("configuration error: {error}"))?;
    let router = build_host_router(&config).await?;
    let listener = TcpListener::bind(config.bind).await?;
    tracing::info!(
        addr = %config.bind,
        routes = ?config.routes.iter().map(|group| group.as_str()).collect::<Vec<_>>(),
        fallback = ?config.fallback_upstream,
        db_wired = config.database_url.is_some(),
        timeout_secs = config.timeout.as_secs(),
        public_dashboard = config.public_dashboard,
        github_login = config.github_login,
        metacognition = config.metacognition,
        client_artifacts_hosted = config.client_artifacts_hosted,
        public_live_cache_secs = config.public_live_cache.as_secs(),
        "pm-host listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        }
    }

    fn unwired_config() -> HostConfig {
        HostConfig {
            bind: "127.0.0.1:0".parse().expect("bind"),
            database_url: None,
            fallback_upstream: None,
            routes: RouteGroup::ALL.into_iter().collect(),
            timeout: Duration::from_secs(5),
            fallback_timeout: None,
            public_live_cache: Duration::from_secs(2),
            l1_sandbox: "remote".to_string(),
            unsafe_host_l1: false,
            tier_overrides: Vec::new(),
            member_tier_overrides: BTreeMap::new(),
            allow_unwired: true,
            metacognition: false,
            client_artifacts_hosted: false,
            github_login: false,
            github_enforced: false,
            public_dashboard: true,
            host_token: None,
            member_tokens: Vec::new(),
            pg_schema: None,
            pg_max_connections: 8,
            pg_statement_timeout: None,
        }
    }

    fn prover_auth() -> AuthContext {
        AuthContext {
            member_id: Some("Ada".to_string()),
            roles: ["prover".to_string()].into_iter().collect(),
            primary_role: Some("prover".to_string()),
            trusted_verifier: false,
            instance_enabled: None,
            agent_id: None,
        }
    }

    fn mock_registry_service(
        ttl: Duration,
        health_extras: HealthExtras,
    ) -> Arc<RegistryService<pm_data::MockRepo, pm_data::MockSystemRepository>> {
        let info = runtime_info(&unwired_config());
        let registry = ServiceRegistry::new(
            pm_data::MockRepo::new(info.clone()),
            pm_data::MockSystemRepository::new(info),
            token_config(&unwired_config()),
            TierConfig::default(),
        );
        Arc::new(RegistryService::new(Arc::new(registry), ttl, health_extras))
    }

    #[tokio::test]
    async fn health_reports_verifier_extras() {
        let service = mock_registry_service(
            Duration::from_secs(2),
            HealthExtras {
                l1_sandbox: "docker".to_string(),
                unsafe_host_l1: true,
                metacognition: true,
            },
        );
        let payload = service
            .health(&prover_auth())
            .await
            .expect("health payload");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["member_id"], "Ada");
        assert_eq!(payload["l1_sandbox"], "docker");
        assert_eq!(payload["unsafe_host_l1"], true);
        assert_eq!(payload["metacognition"], true);
    }

    #[tokio::test]
    async fn anonymous_live_snapshot_cache_honours_ttl() {
        let cache = SnapshotCache::new(Duration::from_secs(60));
        assert!(cache.cached().await.is_none());
        cache
            .store(LiveSnapshot {
                payload: serde_json::json!({"online": {"total_nodes": 0}}),
                etag: "W/\"cached\"".to_string(),
            })
            .await;
        assert!(cache.cached().await.is_some());

        let disabled = SnapshotCache::new(Duration::ZERO);
        disabled
            .store(LiveSnapshot {
                payload: serde_json::json!({}),
                etag: "W/\"disabled\"".to_string(),
            })
            .await;
        assert!(disabled.cached().await.is_none());
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    async fn call(
        router: Router,
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, headers, bytes.to_vec())
    }

    async fn spawn_upstream() -> String {
        let app = Router::new().fallback(|request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let query = request.uri().query().unwrap_or_default().to_string();
            let method = request.method().as_str().to_string();
            let probe = request
                .headers()
                .get("x-probe")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .expect("upstream body");
            let payload = serde_json::json!({
                "method": method,
                "path": path,
                "query": query,
                "body_len": bytes.len(),
                "probe": probe,
            });
            Response::builder()
                .status(StatusCode::IM_A_TEAPOT)
                .header("x-upstream", "python")
                .header("set-cookie", "a=1")
                .header("set-cookie", "b=2")
                // Expires values contain a comma; a merging proxy would corrupt them.
                .header("set-cookie", "c=3; Expires=Wed, 21 Oct 2026 07:28:00 GMT")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .expect("upstream response")
        });
        spawn(app).await
    }

    async fn spawn_redirecting_upstream() -> String {
        use axum::routing::get;
        let app = Router::new()
            .route(
                "/start",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header("location", "/elsewhere")
                        .body(Body::empty())
                        .expect("redirect response")
                }),
            )
            .route(
                "/elsewhere",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from("landed"))
                        .expect("landing response")
                }),
            );
        spawn(app).await
    }

    async fn spawn_slow_upstream() -> String {
        let app = Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::from("late"))
                .expect("slow response")
        });
        spawn(app).await
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn closed_upstream() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        format!("http://{addr}")
    }

    fn proxy_config(upstream: String, routes: BTreeSet<RouteGroup>) -> HostConfig {
        let mut config = unwired_config();
        config.fallback_upstream = Some(upstream);
        config.routes = routes;
        config
    }

    #[test]
    fn configuration_defaults_apply_when_nothing_is_set() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
        ]))
        .expect("config");
        assert_eq!(config.bind.to_string(), "127.0.0.1:8787");
        assert_eq!(config.timeout, Duration::from_secs(30));
        assert_eq!(
            config.routes.iter().copied().collect::<Vec<_>>(),
            RouteGroup::ALL.to_vec()
        );
        assert_eq!(config.host_token.as_deref(), Some("host-key"));
        assert!(config.public_dashboard);
        assert!(!config.allow_unwired);
        assert!(!config.metacognition);
        assert!(!config.client_artifacts_hosted);
        assert!(!config.github_login);
        assert_eq!(config.l1_sandbox, "remote");
        assert_eq!(config.public_live_cache, Duration::from_secs(2));
        assert!(!config.unsafe_host_l1);
        assert!(config.tier_overrides.is_empty());
        assert!(config.member_tier_overrides.is_empty());
    }

    #[test]
    fn tier_overrides_and_verifier_flags_are_parsed() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_RUST_TIER_OVERRIDES",
                "claude-*=S; deepseek-v4.1-flash=A",
            ),
            (
                "PROOFMESH_RUST_MEMBER_TIER_OVERRIDES",
                "Ada:claude-sonnet-4-6=S",
            ),
            ("PROOFMESH_RUST_L1_SANDBOX", "docker"),
            ("PROOFMESH_RUST_UNSAFE_HOST_L1", "1"),
        ]))
        .expect("config");
        assert_eq!(
            config.tier_overrides,
            vec![
                ("claude-*".to_string(), "S".to_string()),
                ("deepseek-v4.1-flash".to_string(), "A".to_string()),
            ]
        );
        assert_eq!(
            config.member_tier_overrides.get("Ada").map(Vec::as_slice),
            Some(&[("claude-sonnet-4-6".to_string(), "S".to_string())][..])
        );
        assert_eq!(config.l1_sandbox, "docker");
        assert!(config.unsafe_host_l1);

        for raw in [
            "claude",
            "=S",
            "claude=",
            "",
            "claude-*=Z",
            "claude-*=S;Claude-*=A",
            "deepseek-v4.1-flash-max=S",
        ] {
            let rejected = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
                ("PROOFMESH_RUST_TIER_OVERRIDES", raw),
            ]));
            assert!(rejected.is_err(), "{raw:?} should be rejected");
        }
    }

    #[test]
    fn route_selection_supports_partial_and_disabled_sets() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_ROUTES", "runtime,health"),
        ]))
        .expect("config");
        assert_eq!(
            config.routes.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::Health, RouteGroup::Runtime]
        );

        let disabled = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_ROUTES", "none"),
        ]))
        .expect("config");
        assert!(disabled.routes.is_empty());

        let legacy = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_TAKEOVER", "tiers"),
        ]))
        .expect("config");
        assert_eq!(
            legacy.routes.iter().copied().collect::<Vec<_>>(),
            vec![RouteGroup::ModelsTiers]
        );
    }

    #[test]
    fn member_tokens_are_parsed_strictly() {
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            (
                "PROOFMESH_RUST_MEMBER_TOKENS",
                "Ada:member-key:prover; Vera:verifier-key:draft_verifier,trusted_verifier",
            ),
        ]))
        .expect("config");
        assert_eq!(config.member_tokens.len(), 2);
        assert_eq!(config.member_tokens[0].member_id, "Ada");
        assert_eq!(config.member_tokens[0].roles, vec!["prover"]);
        assert_eq!(
            config.member_tokens[1].roles,
            vec!["draft_verifier", "trusted_verifier"]
        );

        for raw in ["Ada:member-key", "Ada::prover", "Ada:member-key:"] {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_MEMBER_TOKENS", raw),
            ]));
            assert!(result.is_err(), "{raw:?} should be rejected");
        }
        assert!(parse_member_tokens(";").expect("empty list").is_empty());
        assert!(parse_tier_rules(";", "PROOFMESH_RUST_TIER_OVERRIDES", ';').is_err());
    }

    #[test]
    fn invalid_configuration_is_rejected_instead_of_silently_degrading() {
        let rejected = [
            ("PROOFMESH_RUST_ROUTES", "runtime,nope"),
            ("PROOFMESH_RUST_ROUTES", ""),
            ("PROOFMESH_RUST_ROUTES", ","),
            ("PROOFMESH_RUST_L1_SANDBOX", "nope"),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "0"),
            ("PROOFMESH_RUST_TIMEOUT_SECS", "abc"),
            ("PROOFMESH_RUST_BIND", "not-a-socket"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "ftp://127.0.0.1:8080"),
            ("PROOFMESH_FALLBACK_UPSTREAM", "http://127.0.0.1:8080?x=1"),
        ];
        for (key, value) in rejected {
            let result = HostConfig::from_lookup(lookup(&[
                ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
                ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
                (key, value),
            ]));
            assert!(result.is_err(), "{key}={value} should be rejected");
        }
        assert!(HostConfig::from_lookup(lookup(&[])).is_err());
        assert!(HostConfig::from_lookup(lookup(&[(
            "PROOFMESH_DATABASE_URL",
            "postgresql:///proofmesh"
        )]))
        .is_err());
    }

    #[test]
    fn loopback_and_public_guards_are_enforced() {
        let remote = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
        ]));
        assert!(remote.is_err());

        let allowed = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            (
                "PROOFMESH_FALLBACK_UPSTREAM",
                "http://python-host.internal:8080",
            ),
            ("PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM", "1"),
        ]))
        .expect("config");
        assert_eq!(
            allowed.fallback_upstream.as_deref(),
            Some("http://python-host.internal:8080")
        );

        let public = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
        ]));
        assert!(public.is_err());

        let public_allowed = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", "postgresql:///proofmesh"),
            ("PROOFMESH_RUST_HOST_TOKEN", "host-key"),
            ("PROOFMESH_RUST_BIND", "0.0.0.0:8787"),
            ("PROOFMESH_RUST_ALLOW_PUBLIC_BIND", "yes"),
        ]))
        .expect("config");
        assert_eq!(public_allowed.bind.to_string(), "0.0.0.0:8787");
    }

    // Without PostgreSQL the host answers 503 before authentication, which
    // deliberately diverges from the anonymous-401 health contract; this mode
    // is only for local debugging (`PROOFMESH_RUST_ALLOW_UNWIRED=1`).
    #[tokio::test]
    async fn unwired_host_fails_closed_on_every_route() {
        let router = build_host_router(&unwired_config()).await.expect("router");
        for uri in [
            "/api/health",
            "/api/runtime",
            "/api/cluster/live?public=1",
            "/api/models/tiers",
            "/api/site-notices",
            "/api/tasks",
        ] {
            let (status, _, body) = call(router.clone(), request(uri)).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{uri} returned {body:?}"
            );
            let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
            assert!(
                !payload["error"].as_str().unwrap_or_default().is_empty(),
                "{uri} returned {payload}"
            );
        }
    }

    #[tokio::test]
    async fn routes_outside_the_route_set_fall_back() {
        let mut config = unwired_config();
        config.routes = [RouteGroup::Runtime].into_iter().collect();
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "route_not_taken_over");
    }

    #[tokio::test]
    async fn fallback_forwards_method_query_body_and_safe_headers() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let post = Request::builder()
            .method("POST")
            .uri("/mcp?probe=1")
            .header("content-type", "application/json")
            .header("x-probe", "keep")
            .header("host", "attacker.example")
            .header("transfer-encoding", "chunked")
            .body(Body::from(r#"{"a":1}"#))
            .expect("request");
        let (status, headers, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        assert_eq!(
            headers
                .get("x-upstream")
                .and_then(|value| value.to_str().ok()),
            Some("python")
        );
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["method"], "POST");
        assert_eq!(payload["path"], "/mcp");
        assert_eq!(payload["query"], "probe=1");
        assert_eq!(payload["body_len"], 7);
        assert_eq!(payload["probe"], "keep");
    }

    #[tokio::test]
    async fn fallback_keeps_multi_value_response_headers() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (_, headers, _) = call(router, request("/api/tasks")).await;
        let cookies: Vec<String> = headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            cookies,
            vec![
                "a=1".to_string(),
                "b=2".to_string(),
                "c=3; Expires=Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn fallback_does_not_follow_upstream_redirects() {
        let upstream = spawn_redirecting_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        // A follow-through would land on `/elsewhere` and answer 200, so
        // asserting the passthrough 302 proves the redirect was not followed.
        let (status, headers, _) = call(router, request("/start")).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(
            headers
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("/elsewhere")
        );
    }

    #[tokio::test]
    async fn fallback_reports_unreachable_upstreams() {
        let upstream = closed_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_unreachable");
    }

    #[tokio::test]
    async fn fallback_times_out_slow_upstreams() {
        let upstream = spawn_slow_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        // The fallback path carries its own deadline; the native deadline no
        // longer applies to forwarded requests.
        config.timeout = Duration::from_millis(50);
        config.fallback_timeout = Some(Duration::from_millis(50));
        let router = build_host_router(&config).await.expect("router");
        let (status, _, body) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "upstream_timeout");
    }

    #[tokio::test]
    async fn fallback_without_a_deadline_keeps_long_calls_alive() {
        let upstream = spawn_slow_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        // A short native deadline must not leak into the forwarded path.
        config.timeout = Duration::from_millis(10);
        config.fallback_timeout = None;
        let router = build_host_router(&config).await.expect("router");
        let (status, _, _) = call(router, request("/api/tasks")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn fallback_forwards_large_request_bodies() {
        let upstream = spawn_upstream().await;
        let config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        let router = build_host_router(&config).await.expect("router");
        let payload = vec![b'x'; 1024 * 1024];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(payload))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(echoed["body_len"], 1024 * 1024);
    }

    #[tokio::test]
    async fn fallback_rejects_bodies_above_the_forwarded_limit() {
        let upstream = spawn_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        config.timeout = Duration::from_secs(60);
        let router = build_host_router(&config).await.expect("router");
        let oversized = vec![b'x'; crate::fallback::MAX_REQUEST_BODY + 1];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(oversized))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let payload: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["error"], "request_body_too_large");
    }

    #[tokio::test]
    async fn fallback_forwards_a_body_at_the_forwarded_limit() {
        let upstream = spawn_upstream().await;
        let mut config = proxy_config(upstream, [RouteGroup::Runtime].into_iter().collect());
        config.timeout = Duration::from_secs(60);
        let router = build_host_router(&config).await.expect("router");
        let exact = vec![b'x'; crate::fallback::MAX_REQUEST_BODY];
        let post = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::from(exact))
            .expect("request");
        let (status, _, body) = call(router, post).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
        let echoed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(echoed["body_len"], crate::fallback::MAX_REQUEST_BODY);
    }

    #[tokio::test]
    // The route set is parsed at startup; this pins "the set decides which
    // handler serves", not runtime hot-switching.
    async fn route_set_decides_which_handler_serves() {
        let upstream = spawn_upstream().await;
        let taken_over = {
            let mut config = unwired_config();
            config.routes = [RouteGroup::Health].into_iter().collect();
            build_host_router(&config).await.expect("router")
        };
        let (status, _, _) = call(taken_over, request("/api/health")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let all_fallback = {
            let mut config = unwired_config();
            config.routes = BTreeSet::new();
            config.fallback_upstream = Some(upstream);
            build_host_router(&config).await.expect("router")
        };
        let (status, _, _) = call(all_fallback, request("/api/health")).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);
    }
}
