use super::nonempty;
use pm_service::verifier::{client::is_valid_verifier_secret, ExternalVerifierConfig};
use std::collections::BTreeSet;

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
