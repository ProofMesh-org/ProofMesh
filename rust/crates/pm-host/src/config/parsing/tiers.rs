use std::collections::BTreeMap;

use pm_service::live::tiers::{normalize_model_form, TierRules};

use super::valid_member_id;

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

pub(in crate::config) fn validate_rule(
    pattern: &str,
    tier: &str,
) -> Result<(String, String), &'static str> {
    let pattern = normalize_model_form(pattern.trim());
    let tier = tier.trim();
    if !matches!(tier, "S" | "A" | "B" | "C") {
        return Err("tier must be S, A, B or C");
    }
    if !valid_override_pattern(&pattern) {
        return Err("invalid model pattern");
    }
    Ok((pattern, tier.to_owned()))
}

/// `PROOFMESH_RUST_TIER_OVERRIDES` format: `pattern=tier;pattern=tier`.
///
/// Normalize and check syntax here. The initial PostgreSQL import resolves
/// aliases, checks effort suffixes and rejects duplicate canonical keys.
pub(crate) fn parse_tier_rules(
    raw: &str,
    source: &str,
    separator: char,
) -> Result<TierRules, String> {
    if raw.trim().is_empty() {
        return Err(format!(
            "{source} is empty; omit it to keep the database catalogue"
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
        let (pattern, tier) = validate_rule(pattern, tier)
            .map_err(|error| format!("invalid {source} entry {entry:?}; {error}"))?;
        if rules.iter().any(|(existing, _)| existing == &pattern) {
            return Err(format!(
                "invalid {source} entry {entry:?}; duplicate model pattern {pattern:?}"
            ));
        }
        rules.push((pattern, tier));
    }
    if rules.is_empty() {
        return Err(format!(
            "{source} has no rules; remove it to keep the database catalogue"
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
