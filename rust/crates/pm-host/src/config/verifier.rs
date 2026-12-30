//! Environment parsing and fail-closed validation for optional external
//! unified `ProofMesh-Verifier` (`pm-verifier-server`) integration.

mod delivery;
mod formal_compute;
mod multi_merge;
mod same_host;
mod stats;
mod trusted;

pub(crate) use delivery::parse_delivery_verifiers;
pub(crate) use formal_compute::parse_formal_compute;
pub(crate) use multi_merge::parse_multi_merge_config;
use pm_service::verifier::{client::is_valid_verifier_secret, ExternalVerifierConfig};
pub(crate) use stats::parse_stats_pools;
use std::time::Duration;
use trusted::parse_trusted;

const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 2_000;

fn nonempty(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub(crate) fn parse_external_verifier(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<ExternalVerifierConfig>, String> {
    let trusted = parse_trusted(lookup)?;
    let interval_raw = nonempty(lookup, "PM_VERIFY_RECONCILE_INTERVAL_MS");
    let interval_ms = match interval_raw {
        Some(ref raw) => {
            let parsed = raw
                .parse::<u64>()
                .map_err(|_| format!("invalid PM_VERIFY_RECONCILE_INTERVAL_MS {raw:?}"))?;
            if !(100..=60_000).contains(&parsed) {
                return Err("PM_VERIFY_RECONCILE_INTERVAL_MS must be between 100 and 60000".into());
            }
            parsed
        }
        None => DEFAULT_RECONCILE_INTERVAL_MS,
    };

    if trusted.is_none() {
        if interval_raw.is_some() {
            return Err(
                "PM_VERIFY_RECONCILE_INTERVAL_MS requires PM_VERIFY_* to be configured".into(),
            );
        }
        return Ok(None);
    }

    Ok(Some(ExternalVerifierConfig {
        trusted,
        reconcile_interval: Duration::from_millis(interval_ms),
    }))
}

pub(crate) fn parse_router_terminal_token(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
    deliveries: &[(String, ExternalVerifierConfig)],
    quarantine: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(token) = nonempty(lookup, "PM_VERIFY_ROUTER_TERMINAL_TOKEN") else {
        return Ok(None);
    };
    let reused = primary
        .into_iter()
        .chain(deliveries.iter().map(|(_, cfg)| cfg))
        .filter_map(|cfg| cfg.trusted.as_ref())
        .any(|cfg| {
            token == cfg.submit_token
                || token == cfg.receipt_key
                || cfg.pmev_receipt_keys.contains(&token)
                || cfg.fallback_receipt_keys.contains(&token)
        });
    if primary.and_then(|cfg| cfg.trusted.as_ref()).is_none()
        || !is_valid_verifier_secret(&token)
        || token.starts_with("pmt_")
        || quarantine == Some(token.as_str())
        || reused
    {
        return Err(
            "PM_VERIFY_ROUTER_TERMINAL_TOKEN requires a primary verifier and a distinct verifier secret"
                .into(),
        );
    }
    Ok(Some(token))
}

pub(crate) fn parse_verifier_quarantine_token(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
) -> Result<Option<String>, String> {
    let canonical = nonempty(lookup, "PM_VERIFY_QUARANTINE_TOKEN");
    let alias = nonempty(lookup, "PM_VERIFY_HOST_CALLBACK_TOKEN");
    let token = match (canonical, alias) {
        (Some(c), Some(a)) => {
            if c != a {
                return Err(
                    "PM_VERIFY_QUARANTINE_TOKEN and deprecated alias PM_VERIFY_HOST_CALLBACK_TOKEN are both set with different values"
                        .into(),
                );
            }
            c
        }
        (Some(c), None) => c,
        (None, Some(a)) => {
            tracing::warn!(
                "PM_VERIFY_HOST_CALLBACK_TOKEN is deprecated on pm-host; set PM_VERIFY_QUARANTINE_TOKEN instead"
            );
            a
        }
        (None, None) => {
            if primary
                .and_then(|cfg| cfg.trusted.as_ref())
                .is_some_and(|t| t.worker_id == "*")
            {
                return Err(
                    "PM_VERIFY_QUARANTINE_TOKEN is required when PM_VERIFY_WORKER_ID=* is configured"
                        .into(),
                );
            }
            return Ok(None);
        }
    };
    if !is_valid_verifier_secret(&token) || token.starts_with("pmt_") {
        return Err(
            "PM_VERIFY_QUARANTINE_TOKEN must be >= 32 ASCII graphic characters and not start with pmt_"
                .into(),
        );
    }
    if let Some(t) = primary.and_then(|cfg| cfg.trusted.as_ref()) {
        if t.submit_token == token
            || t.receipt_key == token
            || t.fallback_receipt_keys.iter().any(|k| k == &token)
            || t.pmev_receipt_keys.iter().any(|k| k == &token)
        {
            return Err(
                "PM_VERIFY_QUARANTINE_TOKEN must be distinct from PM_VERIFY_* secrets".into(),
            );
        }
    }
    Ok(Some(token))
}
