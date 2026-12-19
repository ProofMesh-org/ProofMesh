//! Host configuration parsed from the process environment.
//!
//! Every `PROOFMESH_RUST_*` key is declared, validated and defaulted here so
//! the composition root stays a wiring file.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
use pm_router::{RouteGroup, TrafficConfig, TrafficMode};
use pm_service::auth::{StaticMember, StaticTokenConfig};
use pm_service::live::tiers::{canonical_model_name, TierRules};
use serde_json::Value;

use crate::fallback::Upstream;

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
    pub signature_index: Option<std::path::PathBuf>,
    pub toolkit_catalog: Option<std::path::PathBuf>,
    pub mcp_lease_ttl: Duration,
    pub max_active_leases_per_member: Option<i64>,
    pub planner_can_create_tasks: bool,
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
        let open_registration = match lookup("PROOFMESH_OPEN_REGISTRATION") {
            Some(_) => flag(&lookup, "PROOFMESH_OPEN_REGISTRATION"),
            None => lookup("PROOFMESH_ORIGIN").is_some_and(|origin| {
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
            github_origin: lookup("PROOFMESH_ORIGIN"),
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
            signature_index: lookup("PROOFMESH_IMPORT_SIGNATURE_INDEX").map(Into::into),
            toolkit_catalog: lookup("PROOFMESH_TOOLKIT_CATALOG").map(Into::into),
            mcp_lease_ttl: Duration::from_secs(mcp_lease_ttl_secs),
            max_active_leases_per_member,
            planner_can_create_tasks,
        })
    }
}

fn traffic_config(lookup: &impl Fn(&str) -> Option<String>) -> Result<TrafficConfig, String> {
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

pub(crate) fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // `Url::host_str()` keeps the brackets around IPv6 literals.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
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

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn retired_routes_do_not_change_the_configured_takeover_set() {
        for source in ["PROOFMESH_RUST_ROUTES", "PROOFMESH_RUST_TAKEOVER"] {
            let config = |routes: &str| {
                HostConfig::from_lookup(|key| match key {
                    "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
                    name if name == source => Some(routes.into()),
                    _ => None,
                })
            };
            for old in ["research-closeout", "closeout"] {
                let routes = format!("health, {old}, runtime,live, {old},");
                assert_eq!(
                    config(&routes).unwrap().routes,
                    config("health,runtime,live").unwrap().routes
                );
                assert!(config(old).unwrap().routes.is_empty());
            }
            assert!(config("health,closeout,typo").is_err());
            assert!(config("research-closeout-extra").is_err());
            assert!(config("health,,closeout").is_err());
        }
    }

    #[test]
    fn device_flow_requires_a_matching_login_reader() {
        let config = |login: bool| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
                "PROOFMESH_RUST_ROUTES" => Some("github-device".to_owned()),
                "PROOFMESH_GITHUB_CLIENT_ID" | "PROOFMESH_GITHUB_CLIENT_SECRET" => {
                    Some("fixture".into())
                }
                "PROOFMESH_RUST_GITHUB_LOGIN" if login => Some("1".into()),
                _ => None,
            })
        };
        assert!(config(false)
            .err()
            .unwrap()
            .contains("PROOFMESH_RUST_GITHUB_LOGIN"));
        let enabled = config(true).unwrap();
        assert!(token_config(&enabled).github_login && runtime_info(&enabled).github_login);
    }

    #[test]
    fn traffic_defaults_to_observe_and_rejects_invalid_settings() {
        assert_eq!(traffic_config(&|_| None).unwrap(), TrafficConfig::default());
        for (key, value) in [
            ("PROOFMESH_TRAFFIC_MODE", "enabled"),
            ("PROOFMESH_TRAFFIC_GLOBAL_BPS", "0"),
            ("PROOFMESH_TRAFFIC_DAILY_BYTES", "-1"),
            ("PROOFMESH_TRAFFIC_BURST_SECONDS", "0"),
        ] {
            assert!(traffic_config(&|name| (key == name).then(|| value.into())).is_err());
        }
        let config = traffic_config(&|key| match key {
            "PROOFMESH_TRAFFIC_MODE" => Some("enforce".into()),
            "PROOFMESH_TRAFFIC_MEMBER_BPS" => Some("512".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.mode, TrafficMode::Enforce);
        assert_eq!(config.member_bytes_per_sec, 512);
    }

    #[test]
    fn patrol_interval_is_opt_in_and_bounded() {
        let config = |value: Option<&str>| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
                "PROOFMESH_RUST_PATROL_INTERVAL_SECS" => value.map(str::to_owned),
                _ => None,
            })
        };
        assert_eq!(config(None).unwrap().patrol_interval, None);
        assert_eq!(
            config(Some("60")).unwrap().patrol_interval,
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            config(Some("86400")).unwrap().patrol_interval,
            Some(Duration::from_secs(86_400))
        );
        for raw in ["0", "abc", "86401"] {
            let error = config(Some(raw)).expect_err("invalid patrol interval must be rejected");
            assert!(
                error.contains("PROOFMESH_RUST_PATROL_INTERVAL_SECS"),
                "invalid patrol interval must reference PROOFMESH_RUST_PATROL_INTERVAL_SECS"
            );
        }
    }

    #[test]
    fn goldbach_sync_discovery_config_is_opt_in_and_bounded() {
        let config = |interval: Option<&str>, cli: Option<&str>, allow: Option<&str>| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
                "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS" => interval.map(str::to_owned),
                "PROOFMESH_RUST_GOLDBACH_CLI" => cli.map(str::to_owned),
                "PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW" => allow.map(str::to_owned),
                _ => None,
            })
        };
        // Discovery is opt-in: an unset interval leaves the loop unspawned.
        assert_eq!(
            config(None, None, None).unwrap().goldbach_sync_interval,
            None
        );
        assert_eq!(
            config(Some("300"), None, None)
                .unwrap()
                .goldbach_sync_interval,
            Some(Duration::from_secs(300))
        );
        for raw in ["0", "59", "abc", "86401"] {
            let error =
                config(Some(raw), None, None).expect_err("invalid interval must be rejected");
            assert!(
                error.contains("PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS"),
                "invalid sync interval must reference PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS"
            );
        }
        // The CLI must be an absolute path when provided; current_exe is one
        // on every platform.
        assert!(config(None, Some("relative/cli"), None).is_err());
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            config(None, Some(exe.to_str().unwrap()), None)
                .unwrap()
                .goldbach_cli,
            Some(exe.clone())
        );
        // The staging allow-list parses comma-separated prefixes, dropping blanks.
        assert_eq!(
            config(None, None, Some("L-a-, ,L-b-"))
                .unwrap()
                .goldbach_sync_staging_allow,
            vec!["L-a-".to_string(), "L-b-".to_string()]
        );
        assert!(config(None, None, None)
            .unwrap()
            .goldbach_sync_staging_allow
            .is_empty());
        // The site defaults to the public Goldbach site.
        assert_eq!(
            config(None, None, None).unwrap().goldbach_site,
            "https://www.goldbach.tech"
        );
    }
}
