//! Model routing from the host's shared PostgreSQL catalog snapshot.

mod catalog;
mod normalization;

pub(super) use catalog::summary;
pub use normalization::{
    normalize_harness, normalize_model_form, normalize_model_id, validate_catalog_name,
    MAX_HARNESS_BYTES, MAX_MODEL_ID_BYTES,
};

use pm_data::TierSnapshot;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Preserve configuration order because the first matching glob wins.
pub type TierRules = Vec<(String, String)>;

#[derive(Clone, Default)]
pub struct TierConfig {
    pub tier_overrides: TierRules,
    pub member_tier_overrides: BTreeMap<String, TierRules>,
    pub directory: Directory,
}

#[derive(Clone, Default)]
pub struct Directory {
    pub(super) models: Vec<pm_data::ModelTierRow>,
    pub(super) audit: Vec<pm_data::ModelTierAuditRow>,
    names: BTreeMap<String, usize>,
}

// Only use the matching rule key to establish provenance. In particular,
// never include another member's rules or global glob text in a response.
struct TierMatch<'a> {
    tier: &'a str,
    matched_by: &'a str,
    rule: Option<&'a str>,
}

impl TierConfig {
    pub fn new(snapshot: TierSnapshot) -> Self {
        let mut names = BTreeMap::new();
        for (index, row) in snapshot.models.iter().enumerate() {
            for name in std::iter::once(&row.model_id).chain(&row.aliases) {
                names.insert(name.clone(), index);
            }
        }
        Self {
            directory: Directory {
                names,
                models: snapshot.models,
                audit: snapshot.audit,
            },
            tier_overrides: snapshot.tier_overrides,
            member_tier_overrides: snapshot.member_tier_overrides,
        }
    }

    pub(crate) fn canonical(&self, model: &str, rules: &TierRules) -> String {
        let mut id = normalize_model_form(model);
        loop {
            if let Some(index) = self.directory.names.get(&id) {
                return self.directory.models[*index].model_id.clone();
            }
            // A member exception can outlive its global row. Preserve the
            // exact spelling only for the caller whose rules contain it.
            if rules.iter().any(|(key, _)| key == &id) {
                return id;
            }
            match id.rsplit_once('-') {
                Some((base, "low" | "medium" | "high" | "xhigh" | "max")) => {
                    id.truncate(base.len())
                }
                _ => return id,
            }
        }
    }

    fn rules(&self, member: Option<&str>) -> Cow<'_, TierRules> {
        let Some(personal) = member.and_then(|m| self.member_tier_overrides.get(m)) else {
            return Cow::Borrowed(&self.tier_overrides);
        };
        let mut rules = self.tier_overrides.clone();
        for (key, value) in personal {
            if let Some((_, v)) = rules.iter_mut().find(|(k, _)| k == key) {
                v.clone_from(value)
            } else {
                rules.push((key.clone(), value.clone()))
            }
        }
        Cow::Owned(rules)
    }

    pub fn tier_for(&self, model: &str, member: Option<&str>) -> String {
        let rules = self.rules(member);
        self.classification(&self.canonical(model, &rules), &rules)
            .tier
            .to_owned()
    }

    // Member exact > persisted global exact > merged globs in configuration
    // order > base catalog. Replacing a glob keeps its original position.
    fn classification<'a>(&'a self, name: &str, rules: &'a TierRules) -> TierMatch<'a> {
        if let Some((key, tier)) = rules.iter().find(|(k, _)| k == name) {
            return TierMatch {
                tier,
                matched_by: "override",
                rule: Some(key),
            };
        }
        let row = self
            .directory
            .names
            .get(name)
            .map(|i| &self.directory.models[*i]);
        if let Some(r) =
            row.filter(|r| matches!(r.source.as_str(), "override" | "routing_override"))
        {
            return TierMatch {
                tier: &r.tier,
                matched_by: "override",
                rule: None,
            };
        }
        if let Some((key, tier)) = rules
            .iter()
            .find(|(k, _)| k.contains(['*', '?']) && glob(k, name))
        {
            return TierMatch {
                tier,
                matched_by: "override",
                rule: Some(key),
            };
        }
        let (tier, matched_by) = match row {
            Some(r) if r.source != "reserved" => (r.tier.as_str(), r.source.as_str()),
            _ => ("U", "unknown"),
        };
        TierMatch {
            tier,
            matched_by,
            rule: None,
        }
    }
}

fn glob(pattern: &str, text: &str) -> bool {
    // Each row tracks the matching prefixes after consuming one pattern symbol.
    let chars: Vec<_> = text.chars().collect();
    let mut row = vec![false; chars.len() + 1];
    row[0] = true;
    for p in pattern.chars() {
        let mut prev = row[0];
        row[0] &= p == '*';
        for (i, c) in chars.iter().enumerate() {
            let old = row[i + 1];
            row[i + 1] = if p == '*' {
                old || row[i]
            } else {
                prev && (p == '?' || p == *c)
            };
            prev = old;
        }
    }
    row[chars.len()]
}

fn rank(t: &str) -> u8 {
    match t {
        "S" => 4,
        "A" => 3,
        "B" => 2,
        _ => 1,
    }
}

/// Public tier rank lookup for the dispatch projection (#416 E): mirrors the
/// retired `model_tiers.TIER_RANKS` (S 4, A 3, B 2, C/U 1).
pub fn tier_rank(t: &str) -> u8 {
    rank(t)
}

// Keep the original tiers:: test names.
#[cfg(test)]
include!("tiers/tests.rs");
