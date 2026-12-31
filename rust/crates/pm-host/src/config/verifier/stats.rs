use super::{nonempty, ExternalVerifierConfig};
use pm_service::verifier::client::{is_valid_verifier_identifier, validate_origin};
use std::collections::{BTreeMap, BTreeSet};

/// Each pool replaces only the explicitly listed delivery stats origins. The
/// primary router's original /v1/stats still reports the independent PMV pool.
pub(crate) fn parse_stats_pools(
    lookup: &impl Fn(&str) -> Option<String>,
    primary: Option<&ExternalVerifierConfig>,
    deliveries: &[(String, ExternalVerifierConfig)],
) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    const INVALID: &str = "invalid PM_VERIFY_PMEV_STATS_POOLS mapping";
    let Some(raw) = nonempty(lookup, "PM_VERIFY_PMEV_STATS_POOLS") else {
        return Ok(BTreeMap::new());
    };
    let mapping: BTreeMap<String, Vec<String>> = serde_json::from_str(&raw).map_err(|_| INVALID)?;
    if primary.and_then(|p| p.trusted.as_ref()).is_none()
        || mapping.is_empty()
        || mapping.len() > 16
    {
        return Err(INVALID.into());
    }
    let mut available: BTreeSet<_> = deliveries
        .iter()
        .filter_map(|(_, config)| config.trusted.as_ref().map(|t| t.url.as_str()))
        .collect();
    let mut pools = BTreeMap::new();
    for (id, aliases) in mapping {
        if !is_valid_verifier_identifier(&id) || matches!(id.as_str(), "." | "..") {
            return Err(INVALID.into());
        }
        let mut origins = BTreeSet::new();
        for alias in aliases {
            let origin = validate_origin(&alias).map_err(|_| INVALID)?;
            if !available.remove(origin.as_str()) {
                return Err(INVALID.into());
            }
            origins.insert(origin);
        }
        pools.insert(id, origins);
    }
    Ok(pools)
}

#[test]
fn pmev_stats_pools_only_cover_explicit_delivery_origins() {
    let primary = super::parse_external_verifier(&|key| match key {
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("sample-submit-token-0123456789abcdef".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("sample-receipt-key-0123456789abcdef".into()),
        "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
        "PM_VERIFY_ENVIRONMENT" => Some("lean436".into()),
        "PM_VERIFY_CAPABILITY" => Some("lean4:l1".into()),
        _ => None,
    })
    .unwrap()
    .unwrap();
    let mut lane = primary.clone();
    lane.trusted.as_mut().unwrap().url = "https://lane.example".into();
    let deliveries = vec![("a".into(), lane)];
    let parse = |raw: &str| parse_stats_pools(&|_| Some(raw.into()), Some(&primary), &deliveries);
    assert!(parse("").unwrap().is_empty());
    let map = parse(r#"{"A":["https://lane.example/"],"B":[]}"#).unwrap();
    assert!(map["A"].contains("https://lane.example"));
    assert!(map["B"].is_empty());
    for raw in [
        r#"{"A":["https://other.example"]}"#,
        r#"{"A":["https://lane.example"],"B":["https://lane.example"]}"#,
        r#"{"..":[]}"#,
        r#"{"A":["http://127.0.0.1:8791"]}"#,
    ] {
        assert!(parse(raw).is_err());
    }
}
