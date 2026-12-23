//! Environment parsing and fail-closed validation for optional external
//! `ProofMesh-Verifier` (`pm-verifier-server` + `pm-draft-server`) integration.

use pm_service::verifier::{
    client::{
        is_safe_abs_path, is_valid_lean_toolchain, is_valid_verifier_identifier,
        is_valid_verifier_secret, validate_loopback_http_origin, validate_origin,
    },
    DraftVerifierConfig, ExternalVerifierConfig, SameHostPlanConfig, TrustedVerifierConfig,
};
use std::{collections::BTreeSet, path::PathBuf, time::Duration};

const DEFAULT_CAPABILITY: &str = "lean4:l1";
const DEFAULT_ENVIRONMENT: &str = "lean436";
const DEFAULT_LEAN_TIMEOUT_SECS: u64 = 60;
const DEFAULT_LEAN_MEMORY_MB: u32 = 1024;
const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 2_000;

fn nonempty(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_same_host_plans(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<SameHostPlanConfig>, String> {
    let plans_dir = nonempty(lookup, "PM_VERIFY_PLANS");
    let lean = nonempty(lookup, "PM_VERIFY_LEAN_BIN");
    let lake = nonempty(lookup, "PM_VERIFY_LAKE_BIN");
    let directory = nonempty(lookup, "PM_VERIFY_LEAN_DIR");
    let toolchain = nonempty(lookup, "PM_VERIFY_LEAN_TOOLCHAIN");
    let manifest_sha256 = nonempty(lookup, "PM_VERIFY_LAKE_MANIFEST_SHA256");
    let revision = nonempty(lookup, "PM_VERIFY_PROJECT_REVISION");
    let timeout_raw = nonempty(lookup, "PM_VERIFY_LEAN_TIMEOUT_SECS");
    let memory_raw = nonempty(lookup, "PM_VERIFY_LEAN_MEMORY_MB");

    let any = [
        &plans_dir,
        &lean,
        &lake,
        &directory,
        &toolchain,
        &manifest_sha256,
        &revision,
        &timeout_raw,
        &memory_raw,
    ]
    .iter()
    .any(|v| v.is_some());
    if !any {
        return Ok(None);
    }

    let plans_dir = PathBuf::from(
        plans_dir
            .ok_or_else(|| "PM_VERIFY_PLANS is required for same-host plan mode".to_owned())?,
    );
    let lean = PathBuf::from(
        lean.ok_or_else(|| "PM_VERIFY_LEAN_BIN is required with PM_VERIFY_PLANS".to_owned())?,
    );
    let lake = lake.map(PathBuf::from);
    let directory = PathBuf::from(
        directory
            .ok_or_else(|| "PM_VERIFY_LEAN_DIR is required with PM_VERIFY_PLANS".to_owned())?,
    );
    let toolchain = toolchain
        .ok_or_else(|| "PM_VERIFY_LEAN_TOOLCHAIN is required with PM_VERIFY_PLANS".to_owned())?;
    let manifest_sha256 = manifest_sha256.ok_or_else(|| {
        "PM_VERIFY_LAKE_MANIFEST_SHA256 is required with PM_VERIFY_PLANS".to_owned()
    })?;
    let revision = revision
        .ok_or_else(|| "PM_VERIFY_PROJECT_REVISION is required with PM_VERIFY_PLANS".to_owned())?;

    if !is_safe_abs_path(&plans_dir)
        || !is_safe_abs_path(&lean)
        || !is_safe_abs_path(&directory)
        || !lake.as_deref().is_none_or(is_safe_abs_path)
    {
        return Err("same-host PM_VERIFY_* paths must be absolute without '..'".into());
    }
    if !is_valid_lean_toolchain(&toolchain) {
        return Err(
            "PM_VERIFY_LEAN_TOOLCHAIN must match leanprover/lean4:v<major>.<minor>.<patch>[-rc<n>]"
                .into(),
        );
    }
    if !is_lower_hex(&manifest_sha256, 64) {
        return Err("PM_VERIFY_LAKE_MANIFEST_SHA256 must be 64 lowercase hex characters".into());
    }
    if !is_lower_hex(&revision, 40) {
        return Err("PM_VERIFY_PROJECT_REVISION must be 40 lowercase hex characters".into());
    }

    let timeout_secs = match timeout_raw {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid PM_VERIFY_LEAN_TIMEOUT_SECS {raw:?}"))?,
        None => DEFAULT_LEAN_TIMEOUT_SECS,
    };
    if !(1..=600).contains(&timeout_secs) {
        return Err("PM_VERIFY_LEAN_TIMEOUT_SECS must be between 1 and 600".into());
    }

    let memory_mb = match memory_raw {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|_| format!("invalid PM_VERIFY_LEAN_MEMORY_MB {raw:?}"))?,
        None => DEFAULT_LEAN_MEMORY_MB,
    };
    if !(256..=32_768).contains(&memory_mb) {
        return Err("PM_VERIFY_LEAN_MEMORY_MB must be between 256 and 32768".into());
    }

    Ok(Some(SameHostPlanConfig {
        plans_dir,
        lean,
        lake,
        directory,
        revision,
        toolchain,
        manifest_sha256,
        timeout_secs,
        memory_mb,
    }))
}

fn parse_trusted(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<TrustedVerifierConfig>, String> {
    let url = nonempty(lookup, "PM_VERIFY_URL");
    let submit_token = nonempty(lookup, "PM_VERIFY_SUBMIT_TOKEN");
    let receipt_key = nonempty(lookup, "PM_VERIFY_RECEIPT_KEY");
    let fallback_raw = nonempty(lookup, "PM_VERIFY_RECEIPT_FALLBACK_KEYS");
    let worker_id = nonempty(lookup, "PM_VERIFY_WORKER_ID");
    let capability = nonempty(lookup, "PM_VERIFY_CAPABILITY");
    let environment_id = nonempty(lookup, "PM_VERIFY_ENVIRONMENT");
    let same_host_plans = parse_same_host_plans(lookup)?;

    let any = [
        &url,
        &submit_token,
        &receipt_key,
        &fallback_raw,
        &worker_id,
        &capability,
        &environment_id,
    ]
    .iter()
    .any(|v| v.is_some())
        || same_host_plans.is_some();
    if !any {
        return Ok(None);
    }

    let url =
        validate_origin(&url.ok_or_else(|| {
            "PM_VERIFY_URL is required when PM_VERIFY_* is configured".to_owned()
        })?)?;
    let submit_token = submit_token.ok_or_else(|| {
        "PM_VERIFY_SUBMIT_TOKEN is required when PM_VERIFY_* is configured".to_owned()
    })?;
    let receipt_key = receipt_key.ok_or_else(|| {
        "PM_VERIFY_RECEIPT_KEY is required when PM_VERIFY_* is configured".to_owned()
    })?;
    let worker_id = worker_id.ok_or_else(|| {
        "PM_VERIFY_WORKER_ID is required when PM_VERIFY_* is configured".to_owned()
    })?;
    if !is_valid_verifier_secret(&submit_token) {
        return Err("PM_VERIFY_SUBMIT_TOKEN must be >= 32 ASCII graphic characters".into());
    }
    if !is_valid_verifier_secret(&receipt_key) {
        return Err("PM_VERIFY_RECEIPT_KEY must be >= 32 ASCII graphic characters".into());
    }
    if submit_token == receipt_key {
        return Err("PM_VERIFY_SUBMIT_TOKEN and PM_VERIFY_RECEIPT_KEY must be distinct".into());
    }
    if !is_valid_verifier_identifier(&worker_id) {
        return Err("invalid PM_VERIFY_WORKER_ID".into());
    }

    let mut fallback_receipt_keys = Vec::new();
    if let Some(raw) = fallback_raw {
        for entry in raw.split(',') {
            let part = entry.trim();
            if part.is_empty() {
                return Err(
                    "PM_VERIFY_RECEIPT_FALLBACK_KEYS must not contain empty comma-separated entries"
                        .into(),
                );
            }
            if !is_valid_verifier_secret(part) || part == submit_token {
                return Err(
                    "each PM_VERIFY_RECEIPT_FALLBACK_KEYS entry must be >= 32 ASCII graphic chars and distinct from submit token"
                        .into(),
                );
            }
            fallback_receipt_keys.push(part.to_owned());
        }
    }

    let capability = capability.unwrap_or_else(|| DEFAULT_CAPABILITY.to_owned());
    let environment_id = environment_id.unwrap_or_else(|| DEFAULT_ENVIRONMENT.to_owned());
    if !is_valid_verifier_identifier(&capability) || !is_valid_verifier_identifier(&environment_id)
    {
        return Err("invalid PM_VERIFY_CAPABILITY or PM_VERIFY_ENVIRONMENT".into());
    }
    if same_host_plans.is_some() && !matches!(capability.as_str(), "lean4:l1" | "lean4:l1-glue") {
        return Err(
            "same-host PM_VERIFY_PLANS requires PM_VERIFY_CAPABILITY to be lean4:l1 or lean4:l1-glue"
                .into(),
        );
    }

    Ok(Some(TrustedVerifierConfig {
        url,
        submit_token,
        receipt_key,
        fallback_receipt_keys,
        worker_id,
        capability,
        environment_id,
        same_host_plans,
    }))
}

fn parse_draft(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<DraftVerifierConfig>, String> {
    let url = nonempty(lookup, "PM_DRAFT_URL");
    let submit_token = nonempty(lookup, "PM_DRAFT_SUBMIT_TOKEN");
    if url.is_none() && submit_token.is_none() {
        return Ok(None);
    }
    // `pm-draft-server` binds loopback-only; never allow off-host HTTPS origins
    // that could transmit the server-private `PM_DRAFT_SUBMIT_TOKEN` over the network.
    let url =
        validate_loopback_http_origin(&url.ok_or_else(|| {
            "PM_DRAFT_URL is required when PM_DRAFT_SUBMIT_TOKEN is set".to_owned()
        })?)?;
    let submit_token = submit_token
        .ok_or_else(|| "PM_DRAFT_SUBMIT_TOKEN is required when PM_DRAFT_URL is set".to_owned())?;
    if !is_valid_verifier_secret(&submit_token) || submit_token.starts_with("pmt_") {
        return Err(
            "PM_DRAFT_SUBMIT_TOKEN must be >= 32 ASCII graphic characters and not start with pmt_"
                .into(),
        );
    }
    Ok(Some(DraftVerifierConfig { url, submit_token }))
}

pub(crate) fn parse_external_verifier(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<ExternalVerifierConfig>, String> {
    let trusted = parse_trusted(lookup)?;
    let draft = parse_draft(lookup)?;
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

    if trusted.is_none() && draft.is_none() {
        if interval_raw.is_some() {
            return Err(
                "PM_VERIFY_RECONCILE_INTERVAL_MS requires PM_VERIFY_* or PM_DRAFT_* to be configured"
                    .into(),
            );
        }
        return Ok(None);
    }

    if let (Some(t), Some(d)) = (&trusted, &draft) {
        let mut trusted_secrets = BTreeSet::new();
        trusted_secrets.insert(t.submit_token.as_str());
        trusted_secrets.insert(t.receipt_key.as_str());
        for fallback in &t.fallback_receipt_keys {
            trusted_secrets.insert(fallback.as_str());
        }
        if trusted_secrets.contains(d.submit_token.as_str()) {
            return Err("PM_DRAFT_SUBMIT_TOKEN must be distinct from PM_VERIFY_* secrets".into());
        }
    }

    Ok(Some(ExternalVerifierConfig {
        trusted,
        draft,
        reconcile_interval: Duration::from_millis(interval_ms),
    }))
}

/// Extra queues are independent of the default MCP verifier. One explicitly
/// named project per lane, one authority per queue, no same-host plan paths.
pub(crate) fn parse_delivery_verifiers(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
    pool: Option<&pm_service::live::ExternalVerifierPoolConfig>,
) -> Result<Vec<(String, ExternalVerifierConfig)>, String> {
    use pm_service::verifier::lanes::{build_tier, specialized, DELIVERY_LANES};
    let mut urls = BTreeSet::new();
    let mut workers = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    if let Some(t) = primary.and_then(|cfg| cfg.trusted.as_ref()) {
        if specialized(&t.capability) {
            return Err("use PM_VERIFY_DELIVERY_LANES for project-scoped Lean capabilities".into());
        }
        urls.insert(t.url.clone());
        workers.insert(t.worker_id.clone());
        secrets.extend([t.submit_token.clone(), t.receipt_key.clone()]);
        secrets.extend(t.fallback_receipt_keys.iter().cloned());
    }
    if let Some(d) = primary.and_then(|cfg| cfg.draft.as_ref()) {
        secrets.insert(d.submit_token.clone());
        urls.insert(d.url.clone());
    }
    if let Some(token) = pool.and_then(|cfg| cfg.token.as_ref()) {
        secrets.insert(token.clone());
    }
    let Some(names) = nonempty(lookup, "PM_VERIFY_DELIVERY_LANES") else {
        return Ok(Vec::new());
    };
    let mut routes = Vec::new();
    for name in names.split(',').map(str::trim) {
        let Some((_, cap)) = DELIVERY_LANES.iter().find(|(lane, _)| *lane == name) else {
            return Err("unknown PM_VERIFY_DELIVERY_LANES entry".into());
        };
        if primary
            .and_then(|cfg| cfg.trusted.as_ref())
            .is_some_and(|t| t.capability == *cap)
        {
            return Err(format!("{name} is already handled by the primary verifier"));
        }
        let prefix = format!("PM_VERIFY_{name}_");
        let project = nonempty(lookup, &format!("{prefix}PROJECT_ID"))
            .filter(|p| is_valid_verifier_identifier(p) && !matches!(p.as_str(), "." | ".."))
            .ok_or_else(|| format!("{prefix}PROJECT_ID must identify exactly one project"))?;
        let env = nonempty(lookup, &format!("{prefix}ENVIRONMENT"))
            .ok_or_else(|| format!("missing {prefix}ENVIRONMENT"))?;
        if *cap == "lean4:module-build" && build_tier(&env) != Some(name) {
            return Err(format!(
                "{prefix}ENVIRONMENT does not bind the configured build tier"
            ));
        }
        let config = parse_external_verifier(&|key| {
            let suffix = key.strip_prefix("PM_VERIFY_")?;
            match suffix {
                "CAPABILITY" => Some((*cap).to_owned()),
                "ENVIRONMENT" => Some(env.clone()),
                _ => lookup(&format!("{prefix}{suffix}")),
            }
        })
        .map_err(|err| format!("{name} queue: {err}"))?
        .ok_or_else(|| format!("missing {name} queue"))?;
        let t = config.trusted.as_ref().ok_or("missing trusted verifier")?;
        if t.same_host_plans.is_some()
            || !urls.insert(t.url.clone())
            || !workers.insert(t.worker_id.clone())
        {
            return Err(format!(
                "{name} requires an independent URL, worker and data-only payloads"
            ));
        }
        for key in [&t.submit_token, &t.receipt_key]
            .into_iter()
            .chain(&t.fallback_receipt_keys)
        {
            if key.starts_with("pmt_") || !secrets.insert(key.clone()) {
                return Err(format!("{name} requires independent service credentials"));
            }
        }
        routes.push((project, config));
    }
    Ok(routes)
}

pub(crate) fn parse_verifier_pool(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<pm_service::live::ExternalVerifierPoolConfig>, String> {
    let url = nonempty(lookup, "PM_VERIFIER_POOL_URL");
    let token = nonempty(lookup, "PM_VERIFIER_POOL_TOKEN");
    if url.is_none() && token.is_none() {
        return Ok(None);
    }
    let url = validate_loopback_http_origin(&url.ok_or_else(|| {
        "PM_VERIFIER_POOL_URL is required when PM_VERIFIER_POOL_TOKEN is set".to_owned()
    })?)?;
    if let Some(ref tok) = token {
        if !is_valid_verifier_secret(tok) || tok.starts_with("pmt_") {
            return Err(
                "PM_VERIFIER_POOL_TOKEN must be >= 32 ASCII graphic characters and not start with pmt_"
                    .into(),
            );
        }
    }
    Ok(Some(pm_service::live::ExternalVerifierPoolConfig {
        url,
        token,
    }))
}
