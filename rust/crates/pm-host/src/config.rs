//! Host configuration parsed from the process environment.
//!
//! Every `PROOFMESH_RUST_*` key is declared, validated and defaulted here so
//! the composition root stays a wiring file.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use pm_domain::{sanitize_build_commit, sanitize_deployed_at, sanitize_origin};
use pm_router::{RouteGroup, TrafficConfig};
use pm_service::live::tiers::TierRules;
use pm_service::verifier::{ExternalVerifierConfig, MultiMergeConfig};

pub(crate) mod observability;
mod parsing;
pub(crate) mod pg;
mod release;
#[cfg(test)]
mod tests;
pub(crate) mod tier_file;
mod verifier;
#[cfg(test)]
mod w2_tests;

pub(crate) fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

pub(crate) use parsing::{
    flag, load_python_member_tokens, parse_member_tier_rules, parse_member_tokens,
    parse_tier_rules, runtime_info, token_config,
};
use parsing::{resolve_capabilities, traffic_config};

// Only the real staging build embeds a deployment origin. Production and
// locally built/self-hosted Hosts retain their explicit runtime configuration.
fn resolve_installer_metadata(
    origin: Option<String>,
    channel: Option<String>,
    staging_origin: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let origin = origin.as_deref().map(str::trim).filter(|v| !v.is_empty());
    let channel = channel
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    if channel
        .as_deref()
        .is_some_and(|v| !matches!(v, "dev" | "stable"))
    {
        return Err("PROOFMESH_INSTALLER_CHANNEL must be dev or stable".into());
    }
    let validated = origin.and_then(sanitize_origin);
    if let Some(staging) = staging_origin.filter(|v| !v.is_empty()) {
        let staging = sanitize_origin(staging)
            .filter(|v| v.starts_with("https://"))
            .ok_or("invalid compiled staging origin")?;
        if origin.is_some() && validated.as_deref() != Some(staging.as_str()) {
            return Err("PROOFMESH_INSTALLER_ORIGIN conflicts with the staging build origin; remove the local override".into());
        }
        if channel.as_deref().is_some_and(|v| v != "dev") {
            return Err("PROOFMESH_INSTALLER_CHANNEL conflicts with the staging build channel; remove the local override".into());
        }
        return Ok((Some(staging), Some("dev".into())));
    }
    if origin.is_some() && validated.is_none() {
        tracing::warn!(
            "ignoring invalid PROOFMESH_INSTALLER_ORIGIN; expected http(s)://host[:port]"
        );
    }
    Ok((validated, channel))
}

pub(crate) const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Default PostgreSQL pool size.
pub(crate) const DEFAULT_PG_MAX_CONNECTIONS: u32 = 8;
/// Mirrors Python's `public_live_cache_seconds`: anonymous `/api/cluster/live`
/// snapshots are reused for this long.
pub(crate) const DEFAULT_PUBLIC_LIVE_CACHE_SECS: u64 = 2;
pub(crate) const DEFAULT_L1_SANDBOX: &str = "remote";
pub(crate) const DEFAULT_BACKEND: &str = "lean";
pub(crate) const DEFAULT_RECLAIM_INTERVAL_SECS: u64 = 5;
pub(crate) const DEFAULT_MCP_LEASE_TTL_SECS: u64 = 1800;
pub(crate) const DEFAULT_LEASE_PREEMPTION_HOLD_THRESHOLD_SECS: u64 = 3600;
pub(crate) const DEFAULT_LEASE_PREEMPTION_GRACE_SECS: u64 = 1800;
pub(crate) const DEFAULT_LEASE_PREEMPTION_CLAIM_WINDOW_SECS: u64 = 1800;

/// A static member credential declared on the command line/environment.
///
/// Custom `Debug` (implemented in `parsing.rs`) redacts `token` so secrets
/// never appear in logs or panic formatting.
#[derive(Clone, PartialEq, Eq)]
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
///
/// Custom `Debug` (implemented in `parsing.rs`) redacts `database_url`,
/// `host_token`, `github_client_secret`, and every static member token.
#[derive(Clone, PartialEq)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub trust_proxy_hops: usize,
    pub routes: BTreeSet<RouteGroup>,
    pub timeout: Duration,
    pub traffic: TrafficConfig,
    pub public_live_cache: Duration,
    pub private_live_cache: Duration,
    pub l1_sandbox: String,
    pub unsafe_host_l1: bool,
    pub tier_overrides: TierRules,
    pub member_tier_overrides: BTreeMap<String, TierRules>,
    /// Optional complete runtime override file. Environment rules remain the
    /// base when a file section is absent or the file contains {}.
    pub tier_overrides_file: Option<PathBuf>,
    pub allow_unwired: bool,
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    /// Optional explicit origin serving `/install.sh`, `/install.ps1` and
    /// `/client.pyz` (`PROOFMESH_INSTALLER_ORIGIN`).
    pub installer_origin: Option<String>,
    /// Explicit installer distribution channel, if configured.
    pub installer_channel: Option<String>,
    /// Non-sensitive build/release git commit SHA (`PROOFMESH_BUILD_COMMIT`,
    /// release file, or compile-time commit).
    pub build_commit: Option<String>,
    /// Non-sensitive UTC deployment timestamp (`PROOFMESH_DEPLOYED_AT`,
    /// release file, or staged binary name).
    pub deployed_at: Option<String>,
    pub github_login: bool,
    pub open_registration: bool,
    /// Canonical browser origin (`PROOFMESH_ORIGIN`).
    pub github_origin: Option<String>,
    /// GitHub OAuth credentials (`PROOFMESH_GITHUB_CLIENT_ID`/`PROOFMESH_GITHUB_CLIENT_SECRET`).
    /// `None` when neither is set; setting only one is a configuration error.
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub public_dashboard: bool,
    pub host_token: Option<String>,
    pub member_tokens: Vec<StaticMemberToken>,
    pub pg_schema: Option<String>,
    pub pg_max_connections: u32,
    pub pg_read_max_connections: Option<u32>,
    pub pg_statement_timeout: Option<Duration>,
    pub backend: String,
    pub reclaim_interval: Duration,
    pub background_tasks: bool,
    pub background_lock_file: Option<PathBuf>,
    pub mcp_lease_ttl: Duration,
    pub lease_reclaim_cooldown_secs: u32,
    pub lease_preemption_enabled: bool,
    pub lease_preemption_hold_threshold_secs: u64,
    pub lease_preemption_grace_secs: u64,
    pub lease_preemption_claim_window_secs: u64,
    pub dispatch_guard_ttl: Option<Duration>,
    pub max_active_leases_per_member: Option<i64>,
    pub max_active_leases_per_planner: Option<i64>,
    pub pmev_max_member_large_inflight: i64,
    pub pmev_max_global_dag_inflight: i64,
    pub release_after_submit: bool,
    pub planner_can_create_tasks: bool,
    pub scoring_mode: pm_service::points::ScoringMode,
    pub points_service_url: Option<String>,
    pub points_service_token: Option<String>,
    pub pmev_settlement_token: Option<String>,
    pub external_verifier: Option<ExternalVerifierConfig>,
    pub delivery_verifiers: Vec<(String, ExternalVerifierConfig)>,
    pub verifier_stats_pools: BTreeMap<String, BTreeSet<String>>,
    pub verifier_quarantine_token: Option<String>,
    pub verifier_router_terminal_token: Option<String>,
    pub formal_compute: Option<pm_service::formal_compute::FormalComputeConfig>,
    pub multi_merge: Option<MultiMergeConfig>,
}

impl HostConfig {
    /// Reads the configuration from the process environment, enriching unset
    /// `build_commit` / `deployed_at` from compile-time and adjacent release
    /// metadata next to the running binary.
    pub fn from_env() -> Result<Self, String> {
        // Do not silently interpret malformed deployment settings as absent.
        for key in [
            "PROOFMESH_RUST_BACKGROUND_LOCK_FILE",
            "PMEV_FORMAL_SIGNATURE_MAX_BYTES",
        ] {
            if let Err(std::env::VarError::NotUnicode(_)) = std::env::var(key) {
                return Err(format!("{key} must be UTF-8"));
            }
        }
        let mut config = Self::from_lookup(|key| std::env::var(key).ok())?;
        let compiled = release::compiled_commit();
        let exe_path = std::env::current_exe().ok();
        let (commit, deployed_at) = release::resolve_process_release_metadata(
            compiled.as_deref(),
            exe_path.as_deref(),
            config.build_commit.take(),
            config.deployed_at.take(),
        );
        config.build_commit = commit;
        config.deployed_at = deployed_at;
        Ok(config)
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

        let pg_cfg = pg::PgEnvConfig::from_lookup(&lookup)?;
        let _observability = observability::ObservabilityConfig::from_lookup(&lookup)?;
        let database_url = pg_cfg.database_url;

        let trust_proxy_hops = lookup("PROOFMESH_TRUST_PROXY_HOPS")
            .map(|raw| {
                raw.parse::<usize>().map_err(|_| {
                    "PROOFMESH_TRUST_PROXY_HOPS must be a nonnegative integer".to_string()
                })
            })
            .transpose()?
            .unwrap_or_default();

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
        let public_live_cache = Duration::from_secs_f64(public_live_cache_secs);
        let private_live_cache = match lookup("PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS")
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty())
        {
            Some(raw) => {
                let value = raw.parse::<f64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS {raw:?}: {error}")
                })?;
                if !value.is_finite() || !(0.0..=3600.0).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS {raw:?} must be between 0 and 3600"
                    ));
                }
                Duration::from_secs_f64(value)
            }
            None => public_live_cache.min(Duration::from_secs(2)),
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
        let tier_overrides_file = lookup("PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE")
            .filter(|value| !value.trim().is_empty())
            .or_else(|| lookup("PROOFMESH_MODEL_TIERS_FILE"))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let routes = resolve_capabilities(&lookup)?;

        let allow_unwired = flag(&lookup, "PROOFMESH_RUST_ALLOW_UNWIRED");
        if database_url.is_none() && !allow_unwired {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }

        let host_token = lookup("PROOFMESH_RUST_HOST_TOKEN")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                // `PROOFMESH_TOKEN` is the Python Host's `--token` default. An
                // empty `PROOFMESH_RUST_HOST_TOKEN` must not shadow it.
                lookup("PROOFMESH_TOKEN")
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            });
        let member_tokens = match lookup("PROOFMESH_RUST_MEMBER_TOKENS") {
            Some(raw) => parse_member_tokens(&raw)?,
            None => load_python_member_tokens(&lookup)?,
        };
        let (installer_origin, installer_channel) = resolve_installer_metadata(
            lookup("PROOFMESH_INSTALLER_ORIGIN"),
            lookup("PROOFMESH_INSTALLER_CHANNEL"),
            option_env!("PROOFMESH_BUILD_STAGING_ORIGIN"),
        )?;
        let mut build_commit = match lookup("PROOFMESH_BUILD_COMMIT")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => match sanitize_build_commit(&raw) {
                Some(sha) => Some(sha),
                None => {
                    tracing::warn!(
                        "ignoring invalid PROOFMESH_BUILD_COMMIT; expected 7-40 hex characters"
                    );
                    None
                }
            },
            None => None,
        };
        let mut deployed_at = match lookup("PROOFMESH_DEPLOYED_AT")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => match sanitize_deployed_at(&raw) {
                Some(ts) => Some(ts),
                None => {
                    tracing::warn!(
                        "ignoring invalid PROOFMESH_DEPLOYED_AT; expected RFC 3339 or YYYYMMDDTHHMMSSZ"
                    );
                    None
                }
            },
            None => None,
        };
        if let Some(raw_path) = lookup("PROOFMESH_RELEASE_FILE")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            let path = std::path::PathBuf::from(&raw_path);
            if !path.is_absolute() {
                return Err(format!(
                    "PROOFMESH_RELEASE_FILE {raw_path:?} must be an absolute path"
                ));
            }
            match release::read_release_file(&path) {
                Ok((file_commit, file_deployed_at)) => {
                    if build_commit.is_none() {
                        build_commit = file_commit;
                    }
                    if deployed_at.is_none() {
                        deployed_at = file_deployed_at;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "ignoring unreadable PROOFMESH_RELEASE_FILE");
                }
            }
        }
        let github_login = flag(&lookup, "PROOFMESH_RUST_GITHUB_LOGIN");
        let github_origin = lookup("PROOFMESH_ORIGIN")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let open_registration = match lookup("PROOFMESH_OPEN_REGISTRATION")
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
        {
            None => false,
            Some(value) => match value.as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(format!(
                        "invalid PROOFMESH_OPEN_REGISTRATION {value:?}; \
                         expected 1/0, true/false, yes/no or on/off"
                    ))
                }
            },
        };
        let github_client_id = lookup("PROOFMESH_GITHUB_CLIENT_ID")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let github_client_secret = lookup("PROOFMESH_GITHUB_CLIENT_SECRET")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        match (github_client_id.is_some(), github_client_secret.is_some()) {
            (true, true) | (false, false) => {}
            _ => {
                return Err(
                    "PROOFMESH_GITHUB_CLIENT_ID and PROOFMESH_GITHUB_CLIENT_SECRET must be \
                     configured together"
                        .into(),
                );
            }
        }
        let pg_schema = pg_cfg.schema;
        let pg_max_connections = pg_cfg.max_connections;
        let pg_read_max_connections = pg_cfg.read_max_connections;
        let pg_statement_timeout = pg_cfg.statement_timeout;
        let backend = match lookup("PROOFMESH_RUST_BACKEND")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(value) => {
                if !matches!(value.as_str(), "lean" | "mock") {
                    return Err(format!(
                        "invalid PROOFMESH_RUST_BACKEND {value:?}; expected lean or mock"
                    ));
                }
                value
            }
            None => DEFAULT_BACKEND.to_string(),
        };
        let reclaim_interval_secs = match lookup("PROOFMESH_RUST_RECLAIM_INTERVAL_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_RECLAIM_INTERVAL_SECS {raw:?}: {error}")
                })?;
                if !(1..=300).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_RECLAIM_INTERVAL_SECS {raw:?} must be between 1 and 300"
                    ));
                }
                value
            }
            None => DEFAULT_RECLAIM_INTERVAL_SECS,
        };
        let mcp_lease_ttl_secs = match lookup("PROOFMESH_RUST_MCP_LEASE_TTL_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_MCP_LEASE_TTL_SECS {raw:?}: {error}")
                })?;
                if !(60..=86_400).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_MCP_LEASE_TTL_SECS {raw:?} must be between 60 and 86400"
                    ));
                }
                value
            }
            None => DEFAULT_MCP_LEASE_TTL_SECS,
        };
        let lease_reclaim_cooldown_secs = lookup("PROOFMESH_RUST_LEASE_RECLAIM_COOLDOWN_SECS")
            .map(|raw| raw.trim().parse::<u32>())
            .transpose()
            .map_err(|_| {
                "PROOFMESH_RUST_LEASE_RECLAIM_COOLDOWN_SECS must be a non-negative integer"
            })?
            .unwrap_or(300);
        let parse_preemption_secs = |key: &str, default: u64| -> Result<u64, String> {
            let value = lookup(key)
                .map(|raw| raw.trim().parse::<u64>())
                .transpose()
                .map_err(|_| format!("{key} must be a non-negative integer"))?
                .unwrap_or(default);
            if value == 0 || value > 86_400 {
                return Err(format!("{key} must be between 1 and 86400 seconds"));
            }
            Ok(value)
        };
        let lease_preemption_hold_threshold_secs = parse_preemption_secs(
            "PROOFMESH_RUST_LEASE_PREEMPTION_HOLD_THRESHOLD_SECS",
            DEFAULT_LEASE_PREEMPTION_HOLD_THRESHOLD_SECS,
        )?;
        let lease_preemption_grace_secs = parse_preemption_secs(
            "PROOFMESH_RUST_LEASE_PREEMPTION_GRACE_SECS",
            DEFAULT_LEASE_PREEMPTION_GRACE_SECS,
        )?;
        let lease_preemption_claim_window_secs = parse_preemption_secs(
            "PROOFMESH_RUST_LEASE_PREEMPTION_CLAIM_WINDOW_SECS",
            DEFAULT_LEASE_PREEMPTION_CLAIM_WINDOW_SECS,
        )?;
        let dispatch_guard_ttl = match lookup("PROOFMESH_RUST_DISPATCH_GUARD_TTL_SECS")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(raw) => {
                let value = raw.parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_DISPATCH_GUARD_TTL_SECS {raw:?}: {error}")
                })?;
                if value == 0 {
                    None
                } else if (pm_domain::projects::MIN_DISPATCH_GUARD_TTL_SECS
                    ..=pm_domain::projects::MAX_DISPATCH_GUARD_TTL_SECS)
                    .contains(&value)
                {
                    Some(Duration::from_secs(value))
                } else {
                    return Err(format!(
                        "PROOFMESH_RUST_DISPATCH_GUARD_TTL_SECS {raw:?} must be 0 or between {} and {}",
                        pm_domain::projects::MIN_DISPATCH_GUARD_TTL_SECS,
                        pm_domain::projects::MAX_DISPATCH_GUARD_TTL_SECS,
                    ));
                }
            }
            None => Some(Duration::from_secs(
                pm_domain::projects::DEFAULT_DISPATCH_GUARD_TTL_SECS,
            )),
        };
        let lease_limit = |key: &str| -> Result<Option<i64>, String> {
            let Some(raw) = lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
            else {
                return Ok(None);
            };
            let value = raw
                .parse::<i64>()
                .map_err(|error| format!("invalid {key} {raw:?}: {error}"))?;
            if value <= 0 {
                return Err(format!("{key} must be a positive integer"));
            }
            Ok(Some(value))
        };
        let max_active_leases_per_member =
            lease_limit("PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER")?;
        let max_active_leases_per_planner =
            lease_limit("PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_PLANNER")?;
        let pmev_inflight_limit = |key: &str, default: i64| -> Result<i64, String> {
            let Some(raw) = lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
            else {
                return Ok(default);
            };
            let value = raw
                .parse::<i64>()
                .map_err(|error| format!("invalid {key} {raw:?}: {error}"))?;
            if !(0..=1024).contains(&value) {
                return Err(format!("{key} must be an integer between 0 and 1024"));
            }
            Ok(value)
        };
        let pmev_max_member_large_inflight = pmev_inflight_limit(
            "PROOFMESH_PMEV_MAX_MEMBER_LARGE_INFLIGHT",
            pm_domain::DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT,
        )?;
        let pmev_max_global_dag_inflight = pmev_inflight_limit(
            "PROOFMESH_PMEV_MAX_GLOBAL_DAG_INFLIGHT",
            pm_domain::DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT,
        )?;
        let scoring_mode = match lookup("PROOFMESH_SCORING_MODE")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .as_deref()
        {
            None | Some("legacy") => pm_service::points::ScoringMode::Legacy,
            Some("microservice") => pm_service::points::ScoringMode::Microservice,
            Some(_) => return Err("PROOFMESH_SCORING_MODE must be legacy or microservice".into()),
        };
        let points_service_url = lookup("PROOFMESH_POINTS_SERVICE_URL")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let points_service_token =
            lookup("PROOFMESH_POINTS_SERVICE_TOKEN").filter(|v| !v.trim().is_empty());
        if scoring_mode == pm_service::points::ScoringMode::Microservice
            && (points_service_url
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
                || points_service_token
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty()))
        {
            return Err(
                "PROOFMESH_SCORING_MODE=microservice requires both PROOFMESH_POINTS_SERVICE_URL and PROOFMESH_POINTS_SERVICE_TOKEN"
                    .into(),
            );
        }
        let planner_can_create_tasks = match lookup("PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS")
            .map(|value| value.trim().to_lowercase())
        {
            None => true,
            Some(value) => match value.as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(format!(
                        "invalid PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS {value:?}; \
                         expected 1/0, true/false, yes/no or on/off"
                    ))
                }
            },
        };
        let external_verifier = verifier::parse_external_verifier(&lookup)?;
        let verifier_quarantine_token =
            verifier::parse_verifier_quarantine_token(&lookup, external_verifier.as_ref())?;
        let formal_compute = verifier::parse_formal_compute(
            &lookup,
            external_verifier.as_ref(),
            verifier_quarantine_token.as_deref(),
            database_url.is_some(),
        )?;
        let multi_merge = verifier::parse_multi_merge_config(
            &lookup,
            external_verifier.as_ref(),
            verifier_quarantine_token.as_deref(),
        )?;
        let delivery_verifiers = verifier::parse_delivery_verifiers(
            &lookup,
            external_verifier.as_ref(),
            verifier_quarantine_token.as_deref(),
        )?;
        let verifier_router_terminal_token = verifier::parse_router_terminal_token(
            &lookup,
            external_verifier.as_ref(),
            &delivery_verifiers,
            verifier_quarantine_token.as_deref(),
        )?;
        let verifier_stats_pools =
            verifier::parse_stats_pools(&lookup, external_verifier.as_ref(), &delivery_verifiers)?;
        let background_tasks = match lookup("PROOFMESH_RUST_BACKGROUND_TASKS")
            .map(|value| value.trim().to_lowercase())
        {
            None => {
                database_url.is_some()
                    && (routes.contains(&RouteGroup::Mcp)
                        || (routes.contains(&RouteGroup::Projects)
                            && (external_verifier.is_some() || !delivery_verifiers.is_empty())))
            }
            Some(value) => match value.as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(format!(
                        "invalid PROOFMESH_RUST_BACKGROUND_TASKS {value:?}; \
                         expected 1/0, true/false, yes/no or on/off"
                    ))
                }
            },
        };
        let background_lock_file =
            lookup("PROOFMESH_RUST_BACKGROUND_LOCK_FILE").map(|value| PathBuf::from(value.trim()));
        if let Some(path) = &background_lock_file {
            if !cfg!(target_os = "linux") || !path.is_absolute() {
                return Err(
                    "PROOFMESH_RUST_BACKGROUND_LOCK_FILE requires an absolute Linux path".into(),
                );
            }
            if !background_tasks || database_url.is_none() {
                return Err("PROOFMESH_RUST_BACKGROUND_LOCK_FILE requires PostgreSQL and enabled background tasks".into());
            }
        }
        // A database deployment can authenticate member tokens and GitHub
        // sessions enrolled in PostgreSQL, so static credentials are optional
        // there. `PROOFMESH_RUST_ALLOW_UNWIRED=1` without a database has no
        // other source, so it still needs one of them.
        if database_url.is_none()
            && host_token.is_none()
            && member_tokens.is_empty()
            && !github_login
        {
            return Err(
                "PROOFMESH_RUST_ALLOW_UNWIRED=1 leaves no credential source; configure \
                 PROOFMESH_RUST_HOST_TOKEN / PROOFMESH_TOKEN, PROOFMESH_RUST_MEMBER_TOKENS or \
                 PROOFMESH_TOKENS, or enable PROOFMESH_RUST_GITHUB_LOGIN"
                    .into(),
            );
        }

        Ok(Self {
            bind,
            database_url,
            trust_proxy_hops,
            routes,
            timeout: Duration::from_secs(timeout_secs),
            traffic: traffic_config(&lookup)?,
            public_live_cache,
            private_live_cache,
            l1_sandbox,
            unsafe_host_l1: flag(&lookup, "PROOFMESH_RUST_UNSAFE_HOST_L1"),
            tier_overrides,
            member_tier_overrides,
            tier_overrides_file,
            allow_unwired,
            metacognition: flag(&lookup, "PROOFMESH_RUST_METACOGNITION"),
            client_artifacts_hosted: flag(&lookup, "PROOFMESH_RUST_CLIENT_ARTIFACTS"),
            installer_origin,
            installer_channel,
            build_commit,
            deployed_at,
            github_login,
            open_registration,
            github_origin,
            github_client_id,
            github_client_secret,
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
            pg_read_max_connections,
            pg_statement_timeout,
            backend,
            reclaim_interval: Duration::from_secs(reclaim_interval_secs),
            background_tasks,
            background_lock_file,
            mcp_lease_ttl: Duration::from_secs(mcp_lease_ttl_secs),
            lease_reclaim_cooldown_secs,
            lease_preemption_enabled: flag(&lookup, "PROOFMESH_RUST_LEASE_PREEMPTION_ENABLED"),
            lease_preemption_hold_threshold_secs,
            lease_preemption_grace_secs,
            lease_preemption_claim_window_secs,
            dispatch_guard_ttl,
            max_active_leases_per_member,
            max_active_leases_per_planner,
            pmev_max_member_large_inflight,
            pmev_max_global_dag_inflight,
            release_after_submit: flag(&lookup, "PROOFMESH_RUST_RELEASE_AFTER_SUBMIT"),
            planner_can_create_tasks,
            scoring_mode,
            points_service_url,
            points_service_token,
            pmev_settlement_token: lookup("PROOFMESH_PMEV_SETTLEMENT_TOKEN")
                .filter(|token| !token.trim().is_empty()),
            external_verifier,
            delivery_verifiers,
            verifier_stats_pools,
            verifier_quarantine_token,
            verifier_router_terminal_token,
            formal_compute,
            multi_merge,
        })
    }
}
