use super::{nonempty, same_host::parse_same_host_plans};
use pm_service::verifier::{
    client::{is_valid_verifier_identifier, is_valid_verifier_secret, validate_origin},
    TrustedVerifierConfig,
};
use std::collections::BTreeSet;

const DEFAULT_CAPABILITY: &str = "lean4:l1";
const DEFAULT_ENVIRONMENT: &str = "lean436";

pub(super) fn parse_trusted(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<TrustedVerifierConfig>, String> {
    let url = nonempty(lookup, "PM_VERIFY_URL");
    let submit_token = nonempty(lookup, "PM_VERIFY_SUBMIT_TOKEN");
    let receipt_key = nonempty(lookup, "PM_VERIFY_RECEIPT_KEY");
    let fallback_raw = nonempty(lookup, "PM_VERIFY_RECEIPT_FALLBACK_KEYS");
    let pmev_keys_raw = nonempty(lookup, "PM_PMEV_RECEIPT_KEYS");
    let pmev_single_key = nonempty(lookup, "PM_PMEV_RECEIPT_KEY");
    let pmev_dag_key = nonempty(lookup, "PM_PMEV_DAG_RECEIPT_KEY");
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
        &pmev_keys_raw,
        &pmev_single_key,
        &pmev_dag_key,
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

    let mut pmev_receipt_keys = Vec::new();
    if let Some(raw) = pmev_keys_raw {
        for entry in raw.split(',') {
            let part = entry.trim();
            if part.is_empty() {
                return Err(
                    "PM_PMEV_RECEIPT_KEYS must not contain empty comma-separated entries".into(),
                );
            }
            if !is_valid_verifier_secret(part) || part == submit_token {
                return Err(
                    "each PM_PMEV_RECEIPT_KEYS entry must be >= 32 ASCII graphic chars and distinct from submit token"
                        .into(),
                );
            }
            if !pmev_receipt_keys.iter().any(|k| k == part) {
                pmev_receipt_keys.push(part.to_owned());
            }
        }
    }
    for (var_name, opt_val) in [
        ("PM_PMEV_RECEIPT_KEY", pmev_single_key),
        ("PM_PMEV_DAG_RECEIPT_KEY", pmev_dag_key),
    ] {
        if let Some(part) = opt_val {
            if !is_valid_verifier_secret(&part) || part == submit_token {
                return Err(format!(
                    "{var_name} must be >= 32 ASCII graphic chars and distinct from submit token"
                ));
            }
            if !pmev_receipt_keys.iter().any(|k| k == &part) {
                pmev_receipt_keys.push(part);
            }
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
        pmev_receipt_keys,
        worker_id,
        capability,
        environment_id,
        required_modules,
        same_host_plans,
    }))
}
