use super::{nonempty, ExternalVerifierConfig};
use pm_service::formal_compute::FormalComputeConfig;

/// One explicitly selected L1 project, one authenticated callback center and
/// one designated machine for independent reruns. Never infer any of them from
/// a wildcard pool or from the request that asks for a decision.
pub(crate) fn parse_formal_compute(
    lookup: &impl Fn(&str) -> Option<String>,
    external: Option<&ExternalVerifierConfig>,
    callback: Option<&str>,
    has_database: bool,
) -> Result<Option<FormalComputeConfig>, String> {
    match nonempty(lookup, "PM_VERIFY_FORMAL_COMPUTE").as_deref() {
        None | Some("0") => return Ok(None),
        Some("1") => {}
        _ => return Err("PM_VERIFY_FORMAL_COMPUTE must be 0 or 1".into()),
    }
    if !has_database || callback.is_none() {
        return Err(
            "PM_VERIFY_FORMAL_COMPUTE requires PostgreSQL and PM_VERIFY_QUARANTINE_TOKEN".into(),
        );
    }
    let trusted = external
        .and_then(|cfg| cfg.trusted.as_ref())
        .filter(|cfg| cfg.capability == "lean4:l1")
        .ok_or("PM_VERIFY_FORMAL_COMPUTE requires an external lean4:l1 verifier")?;
    // The legacy combined key list also contains DAG keys. An explicit L1
    // origin is required before its first entry can be pinned to a pilot job.
    let keys = nonempty(lookup, "PM_PMEV_RECEIPT_KEYS");
    let single = nonempty(lookup, "PM_PMEV_RECEIPT_KEY");
    let key = keys
        .as_deref()
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .or(single.as_deref())
        .ok_or("PM_VERIFY_FORMAL_COMPUTE requires an explicit PMEV L1 receipt key")?;
    if single.as_deref().is_some_and(|s| s != key)
        || nonempty(lookup, "PM_PMEV_DAG_RECEIPT_KEY").as_deref() == Some(key)
        || trusted.pmev_receipt_keys.first().map(String::as_str) != Some(key)
        || trusted.receipt_key == key
        || trusted.fallback_receipt_keys.iter().any(|k| k == key)
    {
        return Err(
            "PM_VERIFY_FORMAL_COMPUTE requires a distinct, unambiguous PMEV L1 receipt key".into(),
        );
    }
    let id = |key| {
        nonempty(lookup, key)
            .filter(|s| pm_domain::is_valid_protocol_identifier(s))
            .ok_or_else(|| format!("{key} must name a single valid identifier"))
    };
    let reviewer_member = nonempty(lookup, "PM_VERIFY_FORMAL_REVIEWER_MEMBER")
        .filter(|s| pm_domain::validate_member_id(s).is_ok())
        .ok_or("invalid or missing PM_VERIFY_FORMAL_REVIEWER_MEMBER")?;
    let reviewer_worker = id("PM_VERIFY_FORMAL_REVIEWER_WORKER")?;
    if !pm_service::formal_compute::is_device_id(&reviewer_worker) {
        return Err("PM_VERIFY_FORMAL_REVIEWER_WORKER must be a PMEV device id".into());
    }
    // Only an exact opt-in may raise the limit beyond legacy pool support.
    let signature_max_bytes = match lookup("PMEV_FORMAL_SIGNATURE_MAX_BYTES").as_deref() {
        None | Some("16384") => 16_384,
        Some("65536") => 65_536,
        _ => return Err("PMEV_FORMAL_SIGNATURE_MAX_BYTES must be 16384 or 65536".into()),
    };
    Ok(Some(FormalComputeConfig {
        center_id: id("PM_VERIFY_FORMAL_CENTER_ID")?,
        worker_id: id("PM_VERIFY_FORMAL_WORKER_ID")?,
        project_id: id("PM_VERIFY_FORMAL_PROJECT_ID")?,
        signature_max_bytes,
        reviewer_member,
        reviewer_worker,
    }))
}
