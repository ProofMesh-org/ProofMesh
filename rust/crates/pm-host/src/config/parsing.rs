//! Environment parsing, static-token loading, model-tier rules, and runtime
//! projection helpers for `pm-host::config`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
use pm_router::{RouteGroup, TrafficConfig, TrafficMode};
use pm_service::auth::{StaticMember, StaticTokenConfig};
use pm_service::live::tiers::{canonical_model_name, TierRules};
use serde_json::Value;

use super::{HostConfig, StaticMemberToken};

pub(super) fn traffic_config(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<TrafficConfig, String> {
    let defaults = TrafficConfig::default();
    let mode = match lookup("PROOFMESH_TRAFFIC_MODE").as_deref().map(str::trim) {
        None | Some("observe") => TrafficMode::Observe,
        Some("off") => TrafficMode::Off,
        Some("enforce") => TrafficMode::Enforce,
        _ => return Err("PROOFMESH_TRAFFIC_MODE must be off, observe or enforce".into()),
    };
    let positive = |key: &str, default: u32| -> Result<u32, String> {
        let Some(raw) = lookup(key) else {
            return Ok(default);
        };
        raw.trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{key} must be a positive integer"))
    };
    let daily_bytes = lookup("PROOFMESH_TRAFFIC_DAILY_BYTES")
        .map(|raw| raw.trim().parse::<u64>())
        .transpose()
        .map_err(|_| "PROOFMESH_TRAFFIC_DAILY_BYTES must be a non-negative integer")?
        .unwrap_or(0);
    Ok(TrafficConfig {
        mode,
        member_bytes_per_sec: positive(
            "PROOFMESH_TRAFFIC_MEMBER_BPS",
            defaults.member_bytes_per_sec,
        )?,
        global_bytes_per_sec: positive(
            "PROOFMESH_TRAFFIC_GLOBAL_BPS",
            defaults.global_bytes_per_sec,
        )?,
        requests_per_sec: positive(
            "PROOFMESH_TRAFFIC_REQUEST_UNITS_PER_SEC",
            defaults.requests_per_sec,
        )?,
        burst_seconds: positive("PROOFMESH_TRAFFIC_BURST_SECONDS", defaults.burst_seconds)?,
        daily_bytes,
    })
}

pub(crate) fn flag(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    lookup(key).is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

/// Resolves enabled route capabilities with precedence:
/// `PROOFMESH_CAPABILITIES > PROOFMESH_RUST_ROUTES > PROOFMESH_RUST_TAKEOVER`.
///
/// Unset defaults to [`RouteGroup::CORE_READ`] (6 read-only core endpoints) so
/// a bare startup never exposes write, admin, optional business, or topic
/// adapter surfaces accidentally.
pub(super) fn resolve_capabilities(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<BTreeSet<RouteGroup>, String> {
    let caps = lookup("PROOFMESH_CAPABILITIES");
    let legacy_routes = lookup("PROOFMESH_RUST_ROUTES");
    let legacy_takeover = lookup("PROOFMESH_RUST_TAKEOVER");

    if let Some(raw) = caps {
        if legacy_routes.is_some() {
            tracing::warn!(
                "PROOFMESH_RUST_ROUTES is deprecated and ignored because PROOFMESH_CAPABILITIES \
                 is set; remove PROOFMESH_RUST_ROUTES (see docs/HOST_CONFIG_REFERENCE.md)"
            );
        }
        if legacy_takeover.is_some() {
            tracing::warn!(
                "PROOFMESH_RUST_TAKEOVER is deprecated and ignored because PROOFMESH_CAPABILITIES \
                 is set; remove PROOFMESH_RUST_TAKEOVER (see docs/HOST_CONFIG_REFERENCE.md)"
            );
        }
        return parse_capabilities(&raw, "PROOFMESH_CAPABILITIES");
    }

    match (legacy_routes, legacy_takeover) {
        (Some(raw), Some(_)) => {
            tracing::warn!(
                "PROOFMESH_RUST_ROUTES and PROOFMESH_RUST_TAKEOVER are deprecated; \
                 PROOFMESH_RUST_ROUTES takes precedence — migrate to PROOFMESH_CAPABILITIES \
                 (for example PROOFMESH_CAPABILITIES=core; see docs/HOST_CONFIG_REFERENCE.md)"
            );
            parse_routes(&raw, "PROOFMESH_RUST_ROUTES", false)
        }
        (Some(raw), None) => {
            tracing::warn!(
                "PROOFMESH_RUST_ROUTES is deprecated; migrate to PROOFMESH_CAPABILITIES \
                 (for example PROOFMESH_CAPABILITIES=core; see docs/HOST_CONFIG_REFERENCE.md)"
            );
            parse_routes(&raw, "PROOFMESH_RUST_ROUTES", false)
        }
        (None, Some(raw)) => {
            tracing::warn!(
                "PROOFMESH_RUST_TAKEOVER is deprecated; migrate to PROOFMESH_CAPABILITIES \
                 (for example PROOFMESH_CAPABILITIES=core; see docs/HOST_CONFIG_REFERENCE.md)"
            );
            parse_routes(&raw, "PROOFMESH_RUST_TAKEOVER", true)
        }
        (None, None) => Ok(RouteGroup::CORE_READ.into_iter().collect()),
    }
}

pub(crate) fn parse_capabilities(raw: &str, source: &str) -> Result<BTreeSet<RouteGroup>, String> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("none") {
        return Ok(BTreeSet::new());
    }
    if raw.is_empty() {
        return Err(format!(
            "{source} is empty; set `none` to disable all selectable route groups or `core` for the standard host surface"
        ));
    }
    let parts: Vec<&str> = raw.split(',').collect();
    let mut routes = BTreeSet::new();
    for (index, part) in parts.iter().enumerate() {
        let part = part.trim();
        if part.is_empty() {
            if index + 1 == parts.len() {
                continue;
            }
            return Err(format!("invalid {source} {raw:?}; empty capability name"));
        }
        if matches!(part, "research-closeout" | "closeout") {
            tracing::warn!(
                source,
                capability = part,
                "ignoring retired route group; remove it from the Host environment"
            );
            continue;
        }
        for group in RouteGroup::expand_capability_token(part)? {
            routes.insert(group);
        }
    }
    Ok(routes)
}

pub(crate) fn parse_routes(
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
            "{source} is empty; set `none` to disable all optional route groups"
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
        // A staging host can still have the former research branch's opt-in
        // setting. Drop only those exact spellings, never enable defaults.
        if matches!(part, "research-closeout" | "closeout") {
            tracing::warn!(
                source,
                route = part,
                "ignoring retired route group; remove it from the Host environment"
            );
            continue;
        }
        routes.insert(RouteGroup::parse(part)?);
    }
    Ok(routes)
}

/// `PROOFMESH_RUST_MEMBER_TOKENS` format: `member_id:token:role[,role];...`.
pub(crate) fn parse_member_tokens(raw: &str) -> Result<Vec<StaticMemberToken>, String> {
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
        if let Some(bad) = roles.iter().find(|role| !valid_role(role)) {
            return Err(format!(
                "invalid PROOFMESH_RUST_MEMBER_TOKENS entry {entry:?}; unknown role {bad:?}"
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
pub(crate) fn load_python_member_tokens(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<StaticMemberToken>, String> {
    if let Some(raw) = lookup("PROOFMESH_TOKENS") {
        return parse_python_tokens(&raw, "PROOFMESH_TOKENS");
    }
    match lookup("PROOFMESH_TOKENS_FILE") {
        Some(path) => parse_python_tokens(&read_token_file(&path)?, "PROOFMESH_TOKENS_FILE"),
        None => Ok(Vec::new()),
    }
}

/// Roles the Python Host accepts for a static credential.
pub(crate) fn valid_role(role: &str) -> bool {
    matches!(
        role,
        "prover" | "planner" | "admin" | "verifier" | "draft_verifier" | "trusted_verifier"
    )
}

/// Reads a roster file, rejecting group/world-readable permissions like Python.
fn read_token_file(path: &str) -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("cannot stat PROOFMESH_TOKENS_FILE {path:?}: {error}"))?;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "PROOFMESH_TOKENS_FILE {path:?} is group/world accessible; run chmod 600 {path}"
            ));
        }
    }
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read PROOFMESH_TOKENS_FILE {path:?}: {error}"))
}

/// Parses the Python Host's `PROOFMESH_TOKENS` JSON map:
/// `{"secret": {"member_id": "...", "role": "prover", "roles": [...]}}`.
pub(crate) fn parse_python_tokens(
    raw: &str,
    source: &str,
) -> Result<Vec<StaticMemberToken>, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| format!("invalid {source} JSON: {error}"))?;
    let Some(map) = value.as_object() else {
        return Err(format!(
            "{source} must be a JSON object of secret -> identity"
        ));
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
            return Err(format!(
                "{source} entry {secret:?} has an invalid member_id"
            ));
        }
        if let Some(bad) = roles.iter().find(|role| !valid_role(role)) {
            return Err(format!(
                "{source} entry {secret:?} has an unknown role {bad:?}"
            ));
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
pub(crate) const TIER_ALIASES: &[(&str, &str)] = &[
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
pub(crate) fn normalize_model_form(value: &str) -> String {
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

pub(crate) fn apply_tier_alias(name: &str) -> String {
    TIER_ALIASES
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
        .unwrap_or_else(|| name.to_string())
}

/// Mirrors `model_tiers.override_pattern`: canonicalises the key but keeps
/// effort suffixes, so `deepseek-*-max` keeps matching only that variant.
pub(crate) fn override_pattern(value: &str) -> String {
    apply_tier_alias(&normalize_model_form(value))
}

/// `[a-z0-9*?][a-z0-9.*?+:/-]{0,95}`.
pub(crate) fn valid_override_pattern(pattern: &str) -> bool {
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
pub(crate) fn valid_member_id(value: &str) -> bool {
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
pub(crate) fn parse_tier_rules(
    raw: &str,
    source: &str,
    separator: char,
) -> Result<TierRules, String> {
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
pub(crate) fn parse_member_tier_rules(raw: &str) -> Result<BTreeMap<String, TierRules>, String> {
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

pub(crate) fn runtime_info(config: &HostConfig) -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: config.backend.clone(),
        verifier_mode: "remote".to_string(),
        public_dashboard: config.public_dashboard,
        auth_required: true,
        github_login: config.github_login,
        endpoints: RuntimeEndpoints::default(),
    }
}

pub(crate) fn token_config(config: &HostConfig) -> StaticTokenConfig {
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

impl fmt::Debug for StaticMemberToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticMemberToken")
            .field("member_id", &self.member_id)
            .field("token", &"[REDACTED]")
            .field("roles", &self.roles)
            .finish()
    }
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("bind", &self.bind)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "[REDACTED]"),
            )
            .field("trust_proxy_hops", &self.trust_proxy_hops)
            .field("routes", &self.routes)
            .field("timeout", &self.timeout)
            .field("traffic", &self.traffic)
            .field("public_live_cache", &self.public_live_cache)
            .field("l1_sandbox", &self.l1_sandbox)
            .field("unsafe_host_l1", &self.unsafe_host_l1)
            .field("tier_overrides", &self.tier_overrides)
            .field("member_tier_overrides", &self.member_tier_overrides)
            .field("allow_unwired", &self.allow_unwired)
            .field("metacognition", &self.metacognition)
            .field("client_artifacts_hosted", &self.client_artifacts_hosted)
            .field("installer_origin", &self.installer_origin)
            .field("build_commit", &self.build_commit)
            .field("deployed_at", &self.deployed_at)
            .field("github_login", &self.github_login)
            .field("open_registration", &self.open_registration)
            .field("github_enforced", &self.github_enforced)
            .field("github_origin", &self.github_origin)
            .field("github_client_id", &self.github_client_id)
            .field(
                "github_client_secret",
                &self.github_client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("public_dashboard", &self.public_dashboard)
            .field(
                "host_token",
                &self.host_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("member_tokens", &self.member_tokens)
            .field("pg_schema", &self.pg_schema)
            .field("pg_max_connections", &self.pg_max_connections)
            .field("pg_statement_timeout", &self.pg_statement_timeout)
            .field("backend", &self.backend)
            .field("verifier_baseline_policy", &self.verifier_baseline_policy)
            .field("reclaim_interval", &self.reclaim_interval)
            .field("patrol_interval", &self.patrol_interval)
            .field("goldbach_sync_interval", &self.goldbach_sync_interval)
            .field("goldbach_cli", &self.goldbach_cli)
            .field("goldbach_site", &self.goldbach_site)
            .field(
                "goldbach_sync_staging_allow",
                &self.goldbach_sync_staging_allow,
            )
            .field("goldbach_state_dir", &self.goldbach_state_dir)
            .field(
                "goldbach_accepted_interval",
                &self.goldbach_accepted_interval,
            )
            .field("goldbach_gaps_file", &self.goldbach_gaps_file)
            .field("goldbach_gaps_revision", &self.goldbach_gaps_revision)
            .field(
                "goldbach_auto_import_interval",
                &self.goldbach_auto_import_interval,
            )
            .field(
                "goldbach_auto_import_policy",
                &self.goldbach_auto_import_policy,
            )
            .field("queue_poll_interval", &self.queue_poll_interval)
            .field("background_tasks", &self.background_tasks)
            .field("worker_stale_window", &self.worker_stale_window)
            .field("job_lease_ttl", &self.job_lease_ttl)
            .field("signature_index", &self.signature_index)
            .field("toolkit_catalog", &self.toolkit_catalog)
            .field("mcp_lease_ttl", &self.mcp_lease_ttl)
            .field(
                "max_active_leases_per_member",
                &self.max_active_leases_per_member,
            )
            .field("planner_can_create_tasks", &self.planner_can_create_tasks)
            .finish()
    }
}
