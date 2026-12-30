use super::{nonempty, parse_external_verifier};
use pm_service::verifier::{client::is_valid_verifier_identifier, ExternalVerifierConfig};
use std::collections::BTreeSet;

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
        secrets.extend(t.pmev_receipt_keys.iter().cloned());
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
