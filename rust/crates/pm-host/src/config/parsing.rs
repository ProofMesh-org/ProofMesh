//! Environment parsing, static-token loading, model-tier rules, and runtime
//! projection helpers for `pm-host::config`.

mod projection;
mod tiers;
mod tokens;

use std::collections::BTreeSet;

use pm_router::{RouteGroup, TrafficConfig, TrafficMode};

use super::{HostConfig, StaticMemberToken};
pub(crate) use projection::{runtime_info, token_config};
pub(crate) use tiers::*;
pub(crate) use tokens::*;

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
/// a bare startup never exposes write, admin, or optional business surfaces
/// accidentally.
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

fn is_retired_route_token(token: &str) -> bool {
    matches!(
        token,
        "research-closeout"
            | "closeout"
            | "verifiers"
            | "patrol"
            | "invites"
            | "github-device"
            | "auth-device"
            | "device"
            | "goldbach-ops"
            | "sync-health"
            | "goldbach-sync"
            | "reflux-congestion"
            | "goldbach-reflux"
            | "task-breaker"
            | "goldbach-breaker"
    )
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
        if is_retired_route_token(part) {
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
        // A staging host can still have a former opt-in setting during rolling
        // upgrades. Drop only those exact spellings, never enable defaults.
        if is_retired_route_token(part) {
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
