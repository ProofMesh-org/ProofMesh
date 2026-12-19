//! Host configuration parsed from the process environment.
//!
//! Every `PROOFMESH_RUST_*` key is declared, validated and defaulted here so
//! the composition root stays a wiring file.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::time::Duration;

use pm_router::{RouteGroup, TrafficConfig};
use pm_service::live::tiers::TierRules;

use crate::fallback::Upstream;

mod parsing;
#[cfg(test)]
mod tests;

use parsing::traffic_config;
pub(crate) use parsing::{
    flag, is_loopback_host, load_python_member_tokens, parse_member_tier_rules,
    parse_member_tokens, parse_routes, parse_tier_rules, runtime_info, token_config,
};

pub(crate) const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Default deadline for forwarded requests; large enough for `/mcp` compiles.
pub(crate) const DEFAULT_FALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
/// Default PostgreSQL pool size.
pub(crate) const DEFAULT_PG_MAX_CONNECTIONS: u32 = 8;
/// Mirrors Python's `public_live_cache_seconds`: anonymous `/api/cluster/live`
/// snapshots are reused for this long.
pub(crate) const DEFAULT_PUBLIC_LIVE_CACHE_SECS: u64 = 2;
pub(crate) const DEFAULT_L1_SANDBOX: &str = "remote";
pub(crate) const DEFAULT_BACKEND: &str = "lean";
pub(crate) const DEFAULT_RECLAIM_INTERVAL_SECS: u64 = 5;
pub(crate) const DEFAULT_QUEUE_POLL_MS: u64 = 1000;
pub(crate) const DEFAULT_WORKER_STALE_SECS: u64 = 90;
pub(crate) const DEFAULT_JOB_LEASE_TTL_SECS: u64 = 60;
pub(crate) const DEFAULT_MCP_LEASE_TTL_SECS: u64 = 1800;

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
#[derive(Debug, Clone, PartialEq)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub database_url: Option<String>,
    pub fallback_upstream: Option<String>,
    pub trust_proxy_hops: usize,
    pub routes: BTreeSet<RouteGroup>,
    pub timeout: Duration,
    pub traffic: TrafficConfig,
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
    pub open_registration: bool,
    pub github_enforced: bool,
    /// Canonical browser origin. Device-only installations may omit it.
    pub github_origin: Option<String>,
    /// GitHub App credentials shared by browser and device flows
    /// (`PROOFMESH_GITHUB_CLIENT_ID`/`PROOFMESH_GITHUB_CLIENT_SECRET`, the
    /// same variables the Python Host reads). `None` when neither is set;
    /// setting only one is a configuration error (Python `App.configured`).
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub public_dashboard: bool,
    pub host_token: Option<String>,
    pub member_tokens: Vec<StaticMemberToken>,
    pub pg_schema: Option<String>,
    pub pg_max_connections: u32,
    pub pg_statement_timeout: Option<Duration>,
    pub backend: String,
    pub verifier_baseline_policy: Option<String>,
    pub reclaim_interval: Duration,
    /// Opt-in interval of the background result-patrol loop (#642). `None`
    /// (the default) leaves the loop unspawned; when set, the Host re-runs
    /// the patrol scan on this interval and upserts deduplicated candidates.
    pub patrol_interval: Option<Duration>,
    /// Opt-in interval of the background Goldbach gap-discovery loop (#726).
    /// `None` (the default) leaves the loop unspawned; when set together with
    /// [`Self::goldbach_cli`], the Host periodically reads the upstream
    /// catalogue-status listing and persists the discovery health snapshot.
    pub goldbach_sync_interval: Option<Duration>,
    /// Absolute path of the trusted Goldbach CLI used by the discovery loop.
    pub goldbach_cli: Option<std::path::PathBuf>,
    /// Goldbach site for the discovery loop reader (`GOLDBACH_SITE`).
    pub goldbach_site: String,
    /// Id-prefix allow-list marking staging candidates in the discovery
    /// snapshot (`PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW`). Empty keeps
    /// every discovered gap observation-only.
    pub goldbach_sync_staging_allow: Vec<String>,
    /// #507: absolute gateway state dir holding per-task checkouts with the
    /// lease marker (`<state>/<task>` or `<task>.<attempt>`).
    pub goldbach_state_dir: Option<std::path::PathBuf>,
    /// Opt-in interval of the accepted-status poller loop.
    pub goldbach_accepted_interval: Option<Duration>,
    /// #726 slice 4: absolute path of the read-only main-site gaps snapshot
    /// (`research/gaps.json`). None leaves the auto-import loop unspawned.
    pub goldbach_gaps_file: Option<std::path::PathBuf>,
    /// Revision label (main-site commit SHA) recorded with the snapshot.
    pub goldbach_gaps_revision: Option<String>,
    /// Opt-in interval of the auto-import loop
    /// (`PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS`).
    pub goldbach_auto_import_interval: Option<Duration>,
    /// Selector policy for automatic task staging from the full snapshot.
    pub goldbach_auto_import_policy: pm_data::goldbach_sync::autofill::ImportPolicy,
    pub queue_poll_interval: Duration,
    pub background_tasks: bool,
    pub worker_stale_window: Duration,
    pub job_lease_ttl: Duration,
    pub mcp_fallback_all: bool,
    pub native_verification: bool,
    pub signature_index: Option<std::path::PathBuf>,
    pub toolkit_catalog: Option<std::path::PathBuf>,
    pub mcp_lease_ttl: Duration,
    pub max_active_leases_per_member: Option<i64>,
    pub planner_can_create_tasks: bool,
}

impl HostConfig {
    pub fn runs_native_verification(&self) -> bool {
        self.database_url.is_some()
            && self.background_tasks
            && !self.mcp_fallback_all
            && (self.fallback_upstream.is_none() || self.native_verification)
    }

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
            (None, None) => RouteGroup::PHASE_ONE.into_iter().collect(),
        };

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
        let github_login = flag(&lookup, "PROOFMESH_RUST_GITHUB_LOGIN");
        let github_origin = lookup("PROOFMESH_ORIGIN")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let open_registration = match lookup("PROOFMESH_OPEN_REGISTRATION") {
            Some(_) => flag(&lookup, "PROOFMESH_OPEN_REGISTRATION"),
            None => github_origin.as_deref().is_some_and(|origin| {
                matches!(
                    origin.trim_end_matches('/'),
                    "https://proofmesh.dwknowledge.cloud" | "https://proofmesh.goldbach.tech"
                )
            }),
        };
        let github_enforced = flag(&lookup, "PROOFMESH_RUST_GITHUB_ENFORCED");
        // Python `github_auth.App.configured`: both unset disables GitHub
        // login; exactly one set is a startup error rather than a silent
        // half-configuration.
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
        if routes.contains(&RouteGroup::GitHubDevice) && github_client_id.is_some() && !github_login
        {
            return Err(
                "github-device with a configured GitHub App requires PROOFMESH_RUST_GITHUB_LOGIN=1"
                    .into(),
            );
        }
        let fallback_timeout = match lookup("PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS {raw:?}: {error}")
                })?;
                // `0` leaves the fallback path without a router deadline.
                (value > 0).then(|| Duration::from_secs(value))
            }
            // Generous by default: long `/mcp` compiles survive, while a dead
            // upstream still cannot hold a connection forever.
            None => Some(DEFAULT_FALLBACK_TIMEOUT),
        };
        let rust_pg_schema = lookup("PROOFMESH_RUST_PG_SCHEMA")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let legacy_pg_schema = lookup("PROOFMESH_DB_SCHEMA")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if let (Some(rust), Some(legacy)) = (&rust_pg_schema, &legacy_pg_schema) {
            if rust != legacy {
                return Err(format!(
                    "conflicting PostgreSQL schemas: PROOFMESH_RUST_PG_SCHEMA={rust:?} and PROOFMESH_DB_SCHEMA={legacy:?}"
                ));
            }
        }
        let pg_schema = rust_pg_schema.or(legacy_pg_schema);
        let pg_max_connections = match lookup("PROOFMESH_RUST_PG_MAX_CONNECTIONS") {
            Some(raw) => raw.trim().parse::<u32>().map_err(|error| {
                format!("invalid PROOFMESH_RUST_PG_MAX_CONNECTIONS {raw:?}: {error}")
            })?,
            None => DEFAULT_PG_MAX_CONNECTIONS,
        };
        if pg_max_connections == 0 {
            return Err("PROOFMESH_RUST_PG_MAX_CONNECTIONS must be positive".into());
        }
        let pg_statement_timeout = match lookup("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS") {
            Some(raw) => {
                let millis = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS {raw:?}: {error}")
                })?;
                (millis > 0).then(|| Duration::from_millis(millis))
            }
            None => None,
        };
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
        let patrol_interval_secs = match lookup("PROOFMESH_RUST_PATROL_INTERVAL_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_PATROL_INTERVAL_SECS {raw:?}: {error}")
                })?;
                if !(1..=86_400).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_PATROL_INTERVAL_SECS {raw:?} must be between 1 and 86400"
                    ));
                }
                Some(value)
            }
            None => None,
        };
        let goldbach_sync_interval_secs = match lookup("PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS")
        {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS {raw:?}: {error}")
                })?;
                if !(60..=86_400).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS {raw:?} must be \
                             between 60 and 86400"
                    ));
                }
                Some(value)
            }
            None => None,
        };
        let goldbach_cli = match lookup("PROOFMESH_RUST_GOLDBACH_CLI") {
            Some(raw) if !raw.trim().is_empty() => {
                let path = std::path::PathBuf::from(raw.trim());
                if !path.is_absolute() {
                    return Err(format!(
                        "PROOFMESH_RUST_GOLDBACH_CLI {raw:?} must be an absolute path"
                    ));
                }
                Some(path)
            }
            _ => None,
        };
        let goldbach_site = lookup("GOLDBACH_SITE")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "https://www.goldbach.tech".to_string());
        let goldbach_sync_staging_allow = lookup("PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW")
            .map(|raw| {
                raw.split(',')
                    .map(|prefix| prefix.trim().to_string())
                    .filter(|prefix| !prefix.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let goldbach_gaps_file = match lookup("PROOFMESH_RUST_GOLDBACH_GAPS_FILE") {
            Some(raw) if !raw.trim().is_empty() => {
                let path = std::path::PathBuf::from(raw.trim());
                if !path.is_absolute() {
                    return Err(format!(
                        "PROOFMESH_RUST_GOLDBACH_GAPS_FILE {raw:?} must be an absolute path"
                    ));
                }
                Some(path)
            }
            _ => None,
        };
        let goldbach_gaps_revision = lookup("PROOFMESH_RUST_GOLDBACH_GAPS_REVISION")
            .map(|raw| raw.trim().to_string())
            .filter(|rev| !rev.is_empty() && rev.len() <= 128);
        let goldbach_auto_import_interval_secs =
            match lookup("PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS") {
                Some(raw) => {
                    let value = raw.trim().parse::<u64>().map_err(|error| {
                        format!(
                            "invalid PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS {raw:?}: {error}"
                        )
                    })?;
                    if !(60..=86_400).contains(&value) {
                        return Err(format!(
                            "PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS {raw:?} must be \
                             between 60 and 86400"
                        ));
                    }
                    Some(value)
                }
                None => None,
            };
        let csv_list = |key: &str| {
            lookup(key)
                .map(|raw| {
                    raw.split(',')
                        .map(|item| item.trim().to_string())
                        .filter(|item| !item.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let goldbach_auto_import_programs = csv_list("PROOFMESH_RUST_GOLDBACH_IMPORT_PROGRAMS");
        let goldbach_auto_import_tracks = csv_list("PROOFMESH_RUST_GOLDBACH_IMPORT_TRACKS");
        let goldbach_auto_import_min_points =
            match lookup("PROOFMESH_RUST_GOLDBACH_IMPORT_MIN_POINTS") {
                Some(raw) => {
                    let value = raw.trim().parse::<f64>().map_err(|error| {
                        format!(
                            "invalid PROOFMESH_RUST_GOLDBACH_IMPORT_MIN_POINTS {raw:?}: {error}"
                        )
                    })?;
                    if !value.is_finite() || value < 0. {
                        return Err(format!(
                            "PROOFMESH_RUST_GOLDBACH_IMPORT_MIN_POINTS {raw:?} must be a \
                             finite non-negative number"
                        ));
                    }
                    value
                }
                None => 0.,
            };
        let goldbach_auto_import_max = match lookup("PROOFMESH_RUST_GOLDBACH_IMPORT_MAX") {
            Some(raw) => {
                let value = raw.trim().parse::<usize>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_GOLDBACH_IMPORT_MAX {raw:?}: {error}")
                })?;
                if !(1..=200).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_GOLDBACH_IMPORT_MAX {raw:?} must be between 1 and 200"
                    ));
                }
                value
            }
            None => 25,
        };
        let goldbach_auto_import_policy = pm_data::goldbach_sync::autofill::ImportPolicy {
            programs: goldbach_auto_import_programs,
            tracks: goldbach_auto_import_tracks,
            min_points_base: goldbach_auto_import_min_points,
            max_per_tick: goldbach_auto_import_max,
        };
        let goldbach_state_dir = match lookup("PROOFMESH_RUST_GOLDBACH_STATE_DIR") {
            Some(raw) if !raw.trim().is_empty() => {
                let path = std::path::PathBuf::from(raw.trim());
                if !path.is_absolute() {
                    return Err(format!(
                        "PROOFMESH_RUST_GOLDBACH_STATE_DIR {raw:?} must be an absolute path"
                    ));
                }
                Some(path)
            }
            _ => None,
        };
        let goldbach_accepted_interval_secs = match lookup(
            "PROOFMESH_RUST_GOLDBACH_ACCEPT_INTERVAL_SECS",
        ) {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_GOLDBACH_ACCEPT_INTERVAL_SECS {raw:?}: {error}")
                })?;
                if !(60..=86_400).contains(&value) {
                    return Err(format!(
                            "PROOFMESH_RUST_GOLDBACH_ACCEPT_INTERVAL_SECS {raw:?} must be between 60 and 86400"
                        ));
                }
                Some(value)
            }
            None => None,
        };
        let queue_poll_ms = match lookup("PROOFMESH_RUST_QUEUE_POLL_MS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_QUEUE_POLL_MS {raw:?}: {error}")
                })?;
                if !(50..=30_000).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_QUEUE_POLL_MS {raw:?} must be between 50 and 30000"
                    ));
                }
                value
            }
            None => DEFAULT_QUEUE_POLL_MS,
        };
        let worker_stale_secs = match lookup("PROOFMESH_RUST_WORKER_STALE_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_WORKER_STALE_SECS {raw:?}: {error}")
                })?;
                if !(1..=3600).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_WORKER_STALE_SECS {raw:?} must be between 1 and 3600"
                    ));
                }
                value
            }
            None => DEFAULT_WORKER_STALE_SECS,
        };
        let job_lease_ttl_secs = match lookup("PROOFMESH_RUST_JOB_LEASE_TTL_SECS") {
            Some(raw) => {
                let value = raw.trim().parse::<u64>().map_err(|error| {
                    format!("invalid PROOFMESH_RUST_JOB_LEASE_TTL_SECS {raw:?}: {error}")
                })?;
                if !(1..=3600).contains(&value) {
                    return Err(format!(
                        "PROOFMESH_RUST_JOB_LEASE_TTL_SECS {raw:?} must be between 1 and 3600"
                    ));
                }
                value
            }
            None => DEFAULT_JOB_LEASE_TTL_SECS,
        };
        let mcp_fallback_all = flag(&lookup, "PROOFMESH_RUST_MCP_FALLBACK_ALL");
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
        let max_active_leases_per_member =
            match lookup("PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            {
                Some(raw) => {
                    let value = raw.parse::<i64>().map_err(|error| {
                        format!(
                            "invalid PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER {raw:?}: {error}"
                        )
                    })?;
                    if value <= 0 {
                        return Err(
                        "PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER must be a positive integer"
                            .into(),
                    );
                    }
                    Some(value)
                }
                None => None,
            };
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
        let background_tasks = match lookup("PROOFMESH_RUST_BACKGROUND_TASKS")
            .map(|value| value.trim().to_lowercase())
        {
            None => database_url.is_some() && routes.contains(&RouteGroup::Verifiers),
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
        let native_verification = flag(&lookup, "PROOFMESH_RUST_NATIVE_VERIFICATION");
        if native_verification && (!background_tasks || database_url.is_none() || mcp_fallback_all)
        {
            return Err("PROOFMESH_RUST_NATIVE_VERIFICATION requires PostgreSQL, background tasks and native MCP dispatch".into());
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
            fallback_upstream,
            trust_proxy_hops,
            routes,
            timeout: Duration::from_secs(timeout_secs),
            traffic: traffic_config(&lookup)?,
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
            open_registration,
            github_enforced,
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
            pg_statement_timeout,
            backend,
            verifier_baseline_policy: lookup("PROOFMESH_VERIFIER_BASELINE_POLICY")
                .filter(|path| !path.trim().is_empty()),
            reclaim_interval: Duration::from_secs(reclaim_interval_secs),
            patrol_interval: patrol_interval_secs.map(Duration::from_secs),
            goldbach_sync_interval: goldbach_sync_interval_secs.map(Duration::from_secs),
            goldbach_cli,
            goldbach_site,
            goldbach_sync_staging_allow,
            goldbach_state_dir,
            goldbach_accepted_interval: goldbach_accepted_interval_secs.map(Duration::from_secs),
            goldbach_gaps_file,
            goldbach_gaps_revision,
            goldbach_auto_import_interval: goldbach_auto_import_interval_secs
                .map(Duration::from_secs),
            goldbach_auto_import_policy,
            queue_poll_interval: Duration::from_millis(queue_poll_ms),
            background_tasks,
            worker_stale_window: Duration::from_secs(worker_stale_secs),
            job_lease_ttl: Duration::from_secs(job_lease_ttl_secs),
            mcp_fallback_all,
            native_verification,
            signature_index: lookup("PROOFMESH_IMPORT_SIGNATURE_INDEX")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(Into::into),
            toolkit_catalog: lookup("PROOFMESH_TOOLKIT_CATALOG")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(Into::into),
            mcp_lease_ttl: Duration::from_secs(mcp_lease_ttl_secs),
            max_active_leases_per_member,
            planner_can_create_tasks,
        })
    }
}
