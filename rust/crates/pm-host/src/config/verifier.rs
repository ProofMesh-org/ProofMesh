//! Environment parsing and fail-closed validation for optional external
//! unified `ProofMesh-Verifier` (`pm-verifier-server`) integration.

use pm_service::verifier::{
    client::{
        is_safe_abs_path, is_valid_lean_toolchain, is_valid_verifier_identifier,
        is_valid_verifier_secret, validate_origin,
    },
    ExternalVerifierConfig, SameHostPlanConfig, TrustedVerifierConfig,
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
    let required_raw = lookup("PM_VERIFY_REQUIRED_MODULES");
    if required_raw.as_ref().is_some_and(|raw| raw.len() > 8192) {
        return Err("PM_VERIFY_REQUIRED_MODULES exceeds 8192 bytes".into());
    }
    let required_raw = required_raw
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty());
    let mut required_modules = BTreeSet::new();
    if let Some(raw) = &required_raw {
        if raw.split(',').count() > 128 {
            return Err("PM_VERIFY_REQUIRED_MODULES must contain at most 128 entries".into());
        }
        for entry in raw.split(',').map(str::trim) {
            pm_domain::validate_import_module(entry).map_err(|_| {
                "PM_VERIFY_REQUIRED_MODULES must contain valid Lean module names".to_owned()
            })?;
            if !required_modules.insert(entry.to_owned()) {
                return Err("PM_VERIFY_REQUIRED_MODULES must not contain duplicates".into());
            }
        }
    }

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
        || same_host_plans.is_some()
        || required_raw.is_some();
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
    let capability = capability.unwrap_or_else(|| DEFAULT_CAPABILITY.to_owned());
    let environment_id = environment_id.unwrap_or_else(|| DEFAULT_ENVIRONMENT.to_owned());
    if !is_valid_verifier_identifier(&capability) || !is_valid_verifier_identifier(&environment_id)
    {
        return Err("invalid PM_VERIFY_CAPABILITY or PM_VERIFY_ENVIRONMENT".into());
    }
    let wildcard_worker = worker_id == "*";
    if wildcard_worker {
        if !matches!(capability.as_str(), "lean4:l1" | "lean4:l1-glue") {
            return Err(
                "PM_VERIFY_WORKER_ID=* is only permitted for lean4:l1 or lean4:l1-glue pools"
                    .into(),
            );
        }
    } else if !is_valid_verifier_identifier(&worker_id) {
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

    if !required_modules.is_empty() && (capability != "lean4:l1" || same_host_plans.is_some()) {
        return Err(
            "PM_VERIFY_REQUIRED_MODULES requires data-only PM_VERIFY_CAPABILITY=lean4:l1".into(),
        );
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
        required_modules,
        same_host_plans,
    }))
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
        {
            return Err(
                "PM_VERIFY_QUARANTINE_TOKEN must be distinct from PM_VERIFY_* secrets".into(),
            );
        }
    }
    Ok(Some(token))
}

pub(crate) fn parse_multi_merge_config(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
    quarantine_token: Option<&str>,
) -> Result<Option<pm_service::verifier::MultiMergeConfig>, String> {
    let auth_token = nonempty(lookup, "PM_MULTI_MERGE_TOKEN");
    let receipt_key = nonempty(lookup, "PM_MULTI_MERGE_RECEIPT_KEY");
    let fallback_raw = nonempty(lookup, "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS");
    if auth_token.is_none() && receipt_key.is_none() {
        if fallback_raw.is_some() {
            return Err(
                "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS requires PM_MULTI_MERGE_TOKEN and PM_MULTI_MERGE_RECEIPT_KEY"
                    .into(),
            );
        }
        return Ok(None);
    }
    let Some(auth_token) = auth_token else {
        return Err(
            "PM_MULTI_MERGE_TOKEN is required when PM_MULTI_MERGE_RECEIPT_KEY is set".into(),
        );
    };
    let Some(receipt_key) = receipt_key else {
        return Err(
            "PM_MULTI_MERGE_RECEIPT_KEY is required when PM_MULTI_MERGE_TOKEN is set".into(),
        );
    };
    for (name, secret) in [
        ("PM_MULTI_MERGE_TOKEN", auth_token.as_str()),
        ("PM_MULTI_MERGE_RECEIPT_KEY", receipt_key.as_str()),
    ] {
        if !is_valid_verifier_secret(secret) || secret.starts_with("pmt_") {
            return Err(format!(
                "{name} must be >= 32 ASCII graphic characters and not start with pmt_"
            ));
        }
    }
    if auth_token == receipt_key {
        return Err("PM_MULTI_MERGE_TOKEN and PM_MULTI_MERGE_RECEIPT_KEY must be distinct".into());
    }
    let mut fallback_receipt_keys = Vec::new();
    if let Some(raw) = fallback_raw {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !is_valid_verifier_secret(trimmed) || trimmed.starts_with("pmt_") {
                return Err(
                    "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS entries must be >= 32 ASCII graphic characters and not start with pmt_"
                        .into(),
                );
            }
            if trimmed == auth_token || trimmed == receipt_key {
                return Err(
                    "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS must be distinct from PM_MULTI_MERGE_TOKEN and PM_MULTI_MERGE_RECEIPT_KEY"
                        .into(),
                );
            }
            fallback_receipt_keys.push(trimmed.to_owned());
        }
    }
    let mut other_secrets: BTreeSet<&str> = BTreeSet::new();
    if let Some(q) = quarantine_token {
        other_secrets.insert(q);
    }
    if let Some(t) = primary.and_then(|cfg| cfg.trusted.as_ref()) {
        other_secrets.insert(&t.submit_token);
        other_secrets.insert(&t.receipt_key);
        for k in &t.fallback_receipt_keys {
            other_secrets.insert(k);
        }
    }
    for s in std::iter::once(auth_token.as_str())
        .chain(std::iter::once(receipt_key.as_str()))
        .chain(fallback_receipt_keys.iter().map(String::as_str))
    {
        if other_secrets.contains(s) {
            return Err(
                "PM_MULTI_MERGE_* secrets must be distinct from PM_VERIFY_* and quarantine secrets"
                    .into(),
            );
        }
    }
    Ok(Some(pm_service::verifier::MultiMergeConfig {
        auth_token,
        receipt_key,
        fallback_receipt_keys,
    }))
}

fn is_valid_runner_lane_label(label: &str) -> bool {
    let b = label.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// Extra queues are independent of the default MCP verifier. One explicitly
/// named project per lane, one authority per queue, no same-host plan paths.
/// Supports both registered Lean delivery lanes (`PM_VERIFY_DELIVERY_LANES`)
/// and domain-agnostic non-Lean runner lanes (`PM_VERIFY_RUNNER_LANES`, `C-024`),
/// enforcing unified URL, worker, credential, `(project, capability)`, and
/// primary-verifier conflict checking (`R-T05-11`).
pub(crate) fn parse_delivery_verifiers(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
    quarantine_token: Option<&str>,
) -> Result<Vec<(String, ExternalVerifierConfig)>, String> {
    use pm_service::verifier::lanes::{build_tier, is_specialized_lean, lean_delivery_lane};
    let mut urls = BTreeSet::new();
    let mut workers = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut lane_names = BTreeSet::new();
    let mut project_caps: BTreeSet<(String, String, Option<&'static str>)> = BTreeSet::new();
    let primary_cap = primary
        .and_then(|cfg| cfg.trusted.as_ref())
        .map(|t| t.capability.as_str());
    if let Some(t) = primary.and_then(|cfg| cfg.trusted.as_ref()) {
        if is_specialized_lean(&t.capability) {
            return Err("use PM_VERIFY_DELIVERY_LANES for project-scoped Lean capabilities".into());
        }
        urls.insert(t.url.clone());
        if t.worker_id != "*" {
            workers.insert(t.worker_id.clone());
        }
        secrets.extend([t.submit_token.clone(), t.receipt_key.clone()]);
        secrets.extend(t.fallback_receipt_keys.iter().cloned());
    }
    if let Some(tok) = quarantine_token {
        secrets.insert(tok.to_owned());
    }
    let mut routes = Vec::new();
    if let Some(names) = nonempty(lookup, "PM_VERIFY_DELIVERY_LANES") {
        for name in names.split(',').map(str::trim) {
            let Some(spec) = lean_delivery_lane(name) else {
                return Err("unknown PM_VERIFY_DELIVERY_LANES entry".into());
            };
            if !lane_names.insert(name.to_owned()) {
                return Err(format!("duplicate PM_VERIFY_DELIVERY_LANES entry {name}"));
            }
            let cap = spec.capability;
            if primary_cap == Some(cap) {
                return Err(format!("{name} is already handled by the primary verifier"));
            }
            let prefix = format!("PM_VERIFY_{name}_");
            let project = nonempty(lookup, &format!("{prefix}PROJECT_ID"))
                .filter(|p| is_valid_verifier_identifier(p))
                .ok_or_else(|| format!("{prefix}PROJECT_ID must identify exactly one project"))?;
            let env = nonempty(lookup, &format!("{prefix}ENVIRONMENT"))
                .ok_or_else(|| format!("missing {prefix}ENVIRONMENT"))?;
            if cap == "lean4:module-build" && build_tier(&env) != Some(name) {
                return Err(format!(
                    "{prefix}ENVIRONMENT does not bind the configured build tier"
                ));
            }
            let tier_key = if cap == "lean4:module-build" {
                Some(spec.lane)
            } else {
                None
            };
            if !project_caps.insert((project.clone(), cap.to_owned(), tier_key)) {
                return Err(format!(
                    "{name} duplicates (project, capability) binding ({project}, {cap})"
                ));
            }
            let config = parse_external_verifier(&|key| {
                let suffix = key.strip_prefix("PM_VERIFY_")?;
                match suffix {
                    "CAPABILITY" => Some(cap.to_owned()),
                    "ENVIRONMENT" => Some(env.clone()),
                    _ => lookup(&format!("{prefix}{suffix}")),
                }
            })
            .map_err(|err| format!("{name} queue: {err}"))?
            .ok_or_else(|| format!("missing {name} queue"))?;
            let t = config.trusted.as_ref().ok_or("missing trusted verifier")?;
            if t.same_host_plans.is_some()
                || t.worker_id == "*"
                || !urls.insert(t.url.clone())
                || !workers.insert(t.worker_id.clone())
            {
                return Err(format!(
                    "{name} requires an independent URL, pinned worker and data-only payloads"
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
    }
    if let Some(names) = nonempty(lookup, "PM_VERIFY_RUNNER_LANES") {
        for name in names.split(',').map(str::trim) {
            if !is_valid_runner_lane_label(name) {
                return Err(format!("invalid PM_VERIFY_RUNNER_LANES label {name:?}"));
            }
            if lean_delivery_lane(name).is_some() || !lane_names.insert(name.to_owned()) {
                return Err(format!(
                    "PM_VERIFY_RUNNER_LANES label {name} conflicts with an existing lane"
                ));
            }
            let prefix = format!("PM_VERIFY_{name}_");
            let cap = nonempty(lookup, &format!("{prefix}CAPABILITY"))
                .filter(|c| !c.starts_with("lean4:") && is_valid_verifier_identifier(c))
                .ok_or_else(|| {
                    format!("{prefix}CAPABILITY must be a valid non-lean4 protocol identifier")
                })?;
            if primary_cap == Some(cap.as_str()) {
                return Err(format!("{name} is already handled by the primary verifier"));
            }
            let project = nonempty(lookup, &format!("{prefix}PROJECT_ID"))
                .filter(|p| is_valid_verifier_identifier(p))
                .ok_or_else(|| format!("{prefix}PROJECT_ID must identify exactly one project"))?;
            let env = nonempty(lookup, &format!("{prefix}ENVIRONMENT"))
                .ok_or_else(|| format!("missing {prefix}ENVIRONMENT"))?;
            if !project_caps.insert((project.clone(), cap.clone(), None)) {
                return Err(format!(
                    "{name} duplicates (project, capability) binding ({project}, {cap})"
                ));
            }
            let config = parse_external_verifier(&|key| {
                let suffix = key.strip_prefix("PM_VERIFY_")?;
                match suffix {
                    "CAPABILITY" => Some(cap.clone()),
                    "ENVIRONMENT" => Some(env.clone()),
                    _ => lookup(&format!("{prefix}{suffix}")),
                }
            })
            .map_err(|err| format!("{name} runner queue: {err}"))?
            .ok_or_else(|| format!("missing {name} runner queue"))?;
            let t = config.trusted.as_ref().ok_or("missing trusted verifier")?;
            if t.same_host_plans.is_some()
                || t.worker_id == "*"
                || !urls.insert(t.url.clone())
                || !workers.insert(t.worker_id.clone())
            {
                return Err(format!(
                    "{name} requires an independent URL, pinned worker and data-only payloads"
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
    }
    Ok(routes)
}
