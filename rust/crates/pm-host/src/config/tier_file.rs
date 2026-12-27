//! Preserve JSON order and duplicate keys until validation. A serde_json::Value
//! would sort legacy glob rules and silently discard duplicate entries.
use super::parsing::{valid_member_id, validate_rule};
use pm_service::live::tiers::{TierConfig, TierRules};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::path::Path;

const MAX_BYTES: u64 = 1024 * 1024;

enum Entry {
    Tier(String),
    Object(Vec<(String, Entry)>),
}

struct Ordered;

impl<'de> Visitor<'de> for Ordered {
    type Value = Entry;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object or a tier string")
    }

    fn visit_str<E>(self, value: &str) -> Result<Entry, E> {
        Ok(Entry::Tier(value.to_owned()))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
        let mut entries = Vec::new();
        while let Some(pair) = map.next_entry()? {
            entries.push(pair);
        }
        Ok(Entry::Object(entries))
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Ordered)
    }
}

impl Entry {
    fn object(self, location: &str) -> Result<Vec<(String, Entry)>, String> {
        match self {
            Self::Object(entries) => Ok(entries),
            _ => Err(format!("{location}: expected object")),
        }
    }
}

fn overlay(
    base: &mut TierRules,
    entries: Vec<(String, Entry)>,
    location: &str,
    member: bool,
) -> Result<(), String> {
    let mut rules = Vec::new();
    let mut seen = HashSet::new();
    for (index, (key, value)) in entries.into_iter().enumerate() {
        let at = format!("{location} rule #{}", index + 1);
        let Entry::Tier(tier) = value else {
            return Err(format!("{at}: expected tier string"));
        };
        let (pattern, tier) = validate_rule(&key, &tier).map_err(|e| format!("{at}: {e}"))?;
        if member && pattern.contains(['*', '?']) {
            return Err(format!("{at}: member rules require exact model names"));
        }
        if !seen.insert(pattern.clone()) {
            return Err(format!("{at}: duplicate model pattern"));
        }
        rules.push((pattern, tier));
    }
    // File globs precede environment globs. Classification checks all exact keys first.
    rules.extend(base.drain(..).filter(|(key, _)| !seen.contains(key)));
    *base = rules;
    Ok(())
}

fn parse(raw: &str, base: &TierConfig) -> Result<TierConfig, String> {
    let mut config = base.clone();
    let root = serde_json::from_str::<Entry>(raw)
        .map_err(|e| {
            format!(
                "invalid tier JSON at line {}, column {}: {e}",
                e.line(),
                e.column()
            )
        })?
        .object("tier file")?;
    // The retired Host accepted a flat, ordered pattern -> tier object.
    if root.iter().all(|(key, value)| {
        !matches!(key.as_str(), "global" | "members") && matches!(value, Entry::Tier(_))
    }) {
        overlay(&mut config.tier_overrides, root, "global", false)?;
        return Ok(config);
    }
    let mut sections = HashSet::new();
    for (name, section) in root {
        if !sections.insert(name.clone()) {
            return Err("duplicate tier file section".into());
        }
        match name.as_str() {
            "global" => overlay(
                &mut config.tier_overrides,
                section.object("global")?,
                "global",
                false,
            )?,
            "members" => {
                let mut seen = HashSet::new();
                for (i, (id, value)) in section.object("members")?.into_iter().enumerate() {
                    let at = format!("members entry #{}", i + 1);
                    if !valid_member_id(&id) || !seen.insert(id.clone()) {
                        return Err(format!("{at}: invalid or duplicate member id"));
                    }
                    let rules = value.object(&at)?;
                    if !rules.is_empty() {
                        overlay(
                            config.member_tier_overrides.entry(id).or_default(),
                            rules,
                            &at,
                            true,
                        )?;
                    }
                }
                if seen.len() > 1024 || config.member_tier_overrides.len() > 1024 {
                    return Err("members: at most 1024 members".into());
                }
            }
            _ => return Err("unknown tier file section; expected global or members".into()),
        }
    }
    Ok(config)
}

pub(crate) fn load(path: &Path, base: &TierConfig) -> Result<TierConfig, String> {
    let io_error = |e: std::io::Error| format!("cannot read tier file: {e}");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Opening a FIFO must not stall startup or hold the reload mutex.
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err("tier file must be a regular file".into());
    }
    let mut raw = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(io_error)?;
    if raw.len() as u64 > MAX_BYTES {
        return Err("tier file exceeds 1 MiB".into());
    }
    parse(&raw, base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_service::live::tiers::classify_model;

    #[test]
    fn ordered_file_overlay_rebuilds_from_environment() {
        let base = TierConfig {
            tier_overrides: vec![
                ("lab-exact".into(), "A".into()),
                ("lab-*".into(), "B".into()),
            ],
            member_tier_overrides: [("Ada".into(), vec![("lab-exact".into(), "C".into())])].into(),
        };
        let merged = parse(r#"{"global":{"lab-?*":"S","*":"C","gemini-neon":"A"},"members":{"Ada":{"lab-exact":"B"}}}"#, &base).unwrap();
        let tier = |model| classify_model(model, &merged.tier_overrides)["tier"].clone();
        assert_eq!(tier("lab-exact"), "A");
        assert_eq!(tier("lab-new"), "S");
        assert_eq!(tier("gemini-4-neon"), "A");
        assert_eq!(merged.member_tier_overrides["Ada"][0].1, "B");
        let reset = parse("{}", &base).unwrap();
        assert_eq!(reset.tier_overrides, base.tier_overrides);
        assert_eq!(reset.member_tier_overrides, base.member_tier_overrides);
    }

    #[test]
    fn reject_partial_duplicate_and_ambiguous_files() {
        for invalid in [
            "",
            "{",
            r#"{"members":"A"}"#,
            r#"{"typo":{}}"#,
            r#"{"global":{},"global":{}}"#,
            r#"{"gemini-neon":"S","gemini-4-neon":"A"}"#,
            r#"{"members":{"Ada":{},"Ada":{}}}"#,
            r#"{"members":{"Ada":{"lab-*":"A"}}}"#,
            r#"{"members":{"bad id":{}}}"#,
        ] {
            assert!(parse(invalid, &TierConfig::default()).is_err(), "{invalid}");
        }
    }
}
