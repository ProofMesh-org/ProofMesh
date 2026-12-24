//! Model routing from the host's shared PostgreSQL catalog snapshot.
use pm_data::TierSnapshot;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
const SOURCES: &[&str] = &[
    "FrontierMath v2 Tiers 1-3 (Epoch AI, 2026-11-27)",
    "MathArena expected performance (ETH Zurich, 2026-12-01)",
    "Artificial Analysis HLE-Diamond (2026-12-02)",
];
const DESCRIPTIONS: &[(&str,&str)] = &[
 ("S", "FrontierMath v2 T1-3 ≥ 91% / MathArena ≥ 85% / AA HLE-Diamond ≥ 70% — apex research & olympiad math leaders"),
 ("A", "FrontierMath v2 T1-3 85–91% / MathArena 70–85% / AA HLE-Diamond 60–70% — high-tier theorem provers"),
 ("B", "FrontierMath v2 T1-3 70–85% / MathArena 50–70% / AA HLE-Diamond 45–60% — mid-tier provers"),
 ("C", "Baseline floor (DeepSeek V4.1 Flash class: FrontierMath v2 T1-3 ~60–70% / MathArena ~40–50%) for filling skeleton holes from S/A models and existing B-tier skeletons"),
 ("U", "Unknown or below the DeepSeek V4.1 Flash math floor; routed like tier C"),
];
const LABELS: &[(&str, &str)] = &[
    ("S", "frontier"),
    ("A", "strong"),
    ("B", "standard"),
    ("C", "workhorse"),
    ("U", "unknown"),
];

/// Preserve configuration order because the first matching glob wins.
pub type TierRules = Vec<(String, String)>;

/// Readers pin one immutable generation for the entire projection. Publication
/// swaps the prepared index, catalog data and global summary together.
#[derive(Clone, Default)]
pub struct TierConfig(Arc<RwLock<Arc<Resolver>>>);

impl TierConfig {
    pub fn new(snapshot: TierSnapshot) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(Resolver::new(snapshot)))))
    }

    pub(crate) fn read(&self) -> Arc<Resolver> {
        self.0.read().expect("tier snapshot lock").clone()
    }

    pub fn snapshot(&self) -> Arc<TierSnapshot> {
        self.read().data.clone()
    }

    pub fn publish(&self, snapshot: TierSnapshot) {
        let next = Arc::new(Resolver::new(snapshot));
        *self.0.write().expect("tier snapshot lock") = next;
    }
}

#[derive(Default)]
pub(crate) struct Resolver {
    data: Arc<TierSnapshot>,
    names: BTreeMap<String, usize>,
    summary: std::sync::OnceLock<Value>,
}

impl Resolver {
    pub(crate) fn new(snapshot: TierSnapshot) -> Self {
        let mut names = BTreeMap::new();
        for (index, row) in snapshot.models.iter().enumerate() {
            for name in std::iter::once(&row.model_id).chain(&row.aliases) {
                names.insert(name.clone(), index);
            }
        }
        Self {
            data: Arc::new(snapshot),
            names,
            summary: Default::default(),
        }
    }

    pub(super) fn summary(&self) -> &Value {
        self.summary.get_or_init(|| summary(self))
    }

    pub(crate) fn canonical(&self, model: &str) -> String {
        let mut id = normalize_model_form(model);
        loop {
            if let Some(index) = self.names.get(&id) {
                return self.data.models[*index].model_id.clone();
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
        let Some(personal) = member.and_then(|m| self.data.member_tier_overrides.get(m)) else {
            return Cow::Borrowed(&self.data.tier_overrides);
        };
        let mut rules = self.data.tier_overrides.clone();
        for (key, value) in personal {
            if let Some((_, v)) = rules.iter_mut().find(|(k, _)| k == key) {
                v.clone_from(value)
            } else {
                rules.push((key.clone(), value.clone()))
            }
        }
        Cow::Owned(rules)
    }

    pub(crate) fn tier_for(&self, model: &str, member: Option<&str>) -> String {
        self.classification(&self.canonical(model), &self.rules(member))
            .0
            .to_owned()
    }

    // Member exact > persisted global exact > merged globs in configuration
    // order > base catalog. Replacing a glob keeps its original position.
    fn classification<'a>(&'a self, name: &str, rules: &'a TierRules) -> (&'a str, &'a str) {
        if let Some((_, tier)) = rules.iter().find(|(k, _)| k == name) {
            return (tier, "override");
        }
        let row = self.names.get(name).map(|i| &self.data.models[*i]);
        if let Some(r) =
            row.filter(|r| matches!(r.source.as_str(), "override" | "routing_override"))
        {
            return (&r.tier, "override");
        }
        if let Some((_, tier)) = rules
            .iter()
            .find(|(k, _)| k.contains(['*', '?']) && glob(k, name))
        {
            return (tier, "override");
        }
        match row {
            Some(r) if r.source != "reserved" => (&r.tier, &r.source),
            _ => ("U", "unknown"),
        }
    }

    pub(super) fn query(&self, member: Option<&str>, model: Option<&str>) -> Value {
        let rules = self.rules(member);
        let mut payload = self.catalog(&rules);
        if let Some(model) = model {
            let name = self.canonical(model);
            let (tier, matched) = self.classification(&name, &rules);
            let routing = self.names.get(&name).is_some_and(|i| {
                matches!(
                    self.data.models[*i].source.as_str(),
                    "routing_default" | "routing_override"
                )
            });
            let sources = if routing { &[][..] } else { SOURCES };
            payload["classification"] = json!({"model_id":model,"canonical_model":name,"tier":tier,"rank":rank(tier),"matched_by":matched,"label":lookup(LABELS,tier),"benchmark_sources":sources});
        }
        payload
    }

    fn catalog(&self, rules: &TierRules) -> Value {
        let mut tiers = json!({});
        for (tier, description) in DESCRIPTIONS {
            tiers[tier] = json!({"rank":rank(tier),"label":lookup(LABELS,tier),"description":description,"models":[]});
        }
        let mut seen = std::collections::HashSet::new();
        for name in self
            .data
            .models
            .iter()
            .filter(|r| !matches!(r.source.as_str(), "pattern" | "reserved"))
            .map(|r| &r.model_id)
            .chain(
                rules
                    .iter()
                    .filter(|(k, _)| !k.contains(['?', '*']))
                    .map(|(k, _)| k),
            )
        {
            let canonical = self.canonical(name);
            if seen.insert(canonical.clone()) {
                let tier = self.classification(&canonical, rules).0;
                if let Some(models) = tiers.get_mut(tier).and_then(|t| t["models"].as_array_mut()) {
                    models.push(json!(canonical))
                }
            }
        }
        json!({"sources":SOURCES,"tiers":tiers,"difficulty_target_rank":{"hard":4,"normal":2,"chore":1}})
    }
}

pub fn validate_catalog_name(name: &str) -> Result<(), String> {
    if normalize_model_id(name).is_err() || normalize_model_form(name) != name {
        return Err("invalid or non-canonical model name".into());
    }
    Ok(())
}

fn lookup<'a>(items: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    items.iter().find(|(k, _)| *k == key).map(|p| p.1)
}

pub fn normalize_model_form(model: &str) -> String {
    let mut name = String::new();
    let mut separator = false;
    for c in model.trim().to_lowercase().chars() {
        if c == '_' || c.is_whitespace() {
            if !separator {
                name.push('-')
            }
            separator = true
        } else {
            separator = false;
            name.push(c)
        }
    }
    let mut id = name.as_str();
    while let Some((provider, rest)) = id.split_once('/') {
        if !matches!(
            provider,
            "openai" | "codex" | "anthropic" | "google" | "deepseek" | "moonshot" | "minimax"
        ) {
            break;
        }
        id = rest;
    }
    let mut id = id.to_owned();
    if let Some((prefix, minor)) = id.split_once('.') {
        if prefix
            .strip_prefix("claude-")
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(family, major)| {
                !family.is_empty()
                    && family.bytes().all(|c| c.is_ascii_lowercase())
                    && !major.is_empty()
                    && major.bytes().all(|c| c.is_ascii_digit())
            })
            && minor.starts_with(|c: char| c.is_ascii_digit())
        {
            id.replace_range(prefix.len()..=prefix.len(), "-")
        }
    }
    id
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

fn summary(resolver: &Resolver) -> Value {
    let catalog = resolver.catalog(&resolver.data.tier_overrides);
    let mut examples = BTreeMap::new();
    for (tier, _) in LABELS {
        let models = &catalog["tiers"][tier]["models"];
        examples.insert(
            tier,
            models
                .as_array()
                .into_iter()
                .flatten()
                .take(3)
                .collect::<Vec<_>>(),
        );
    }
    json!({
        "sources": SOURCES,
        "labels": LABELS.iter().copied().collect::<BTreeMap<_,_>>(),
        "descriptions": DESCRIPTIONS.iter().copied().collect::<BTreeMap<_,_>>(),
        "examples":examples,
    })
}

pub const MAX_MODEL_ID_BYTES: usize = 96;
pub const MAX_HARNESS_BYTES: usize = 64;

pub fn normalize_harness(raw: &str) -> Result<String, pm_domain::DomainError> {
    let invalid = || pm_domain::DomainError::BadRequest("invalid harness".into());
    if raw.len() > MAX_HARNESS_BYTES
        || raw.chars().any(char::is_control)
        || !raw
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
    {
        return Err(invalid());
    }
    Ok(raw.trim().to_owned())
}

pub fn normalize_model_id(raw: &str) -> Result<String, pm_domain::DomainError> {
    let invalid = || pm_domain::DomainError::BadRequest("invalid model_id".into());
    if raw.len() > MAX_MODEL_ID_BYTES
        || !raw
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
    {
        return Err(invalid());
    }
    let name = raw.trim();
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "other" | "unknown") {
        return Ok(lower);
    }
    let leaf = lower
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let uuid = lower.get(..36).is_some_and(|prefix| {
        prefix.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    }) || lower
        .get(..32)
        .is_some_and(|prefix| prefix.bytes().all(|c| c.is_ascii_hexdigit()));
    if uuid
        || [
            "openrouter/",
            "aws/",
            "bedrock/",
            "vertex/",
            "oneapi/",
            "litellm/",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
        || [":free", ":thinking", ":beta", ":online"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || HARNESSES.split_whitespace().any(|h| h == leaf)
    {
        return Err(invalid());
    }
    Ok(name.to_owned())
}

const HARNESSES:&str="aider amazon-q amp antigravity auggie augment-code claude-code claude-desktop cline codebuddy codegeex codex comate continue crush cursor deepseek-harness devin devin-desktop factory-droid gemini-cli github-copilot github-copilot-cli goose hermes-agent iflycode jetbrains-ai jetbrains-air junie kilo-code kimi-code kiro lingma mini-swe-agent minimax-code mistral-vibe muse-code omp open-interpreter openclaw opencode openhands other pi qoder qoder-cn qwen-code replit-agent roo-code step-code swe-agent tabnine trae unknown visual-studio warp windsurf workbuddy xiaomi-mimo-code zcode zed";

#[cfg(test)]
pub(crate) fn test_snapshot() -> TierSnapshot {
    let models = [
        ("claude-sonnet-5", "C", "catalog", None),
        ("gpt-6.2-astra", "S", "catalog", None),
        ("gemini-4-hydrogen", "A", "catalog", None),
        ("kimi-k3.1-pro", "B", "catalog", Some("k3.1-pro")),
        ("minimax-m4", "A", "routing_default", None),
        ("gpt-5.4", "B", "catalog", None),
        (
            "deepseek-v4.1-flash",
            "C",
            "catalog",
            Some("deepseek-flash"),
        ),
    ]
    .into_iter()
    .map(|(model_id, tier, source, alias)| pm_data::ModelTierRow {
        model_id: model_id.into(),
        tier: tier.into(),
        source: source.into(),
        aliases: alias.into_iter().map(String::from).collect(),
    })
    .collect();
    TierSnapshot {
        models,
        ..Default::default()
    }
}

#[test]
fn model_spelling_preserves_versions_and_classification_sources() {
    // The fixture override does not assign a built-in tier to a new version.
    let resolver = Resolver::new(TierSnapshot {
        tier_overrides: vec![("gpt-6.3-astra".into(), "B".into())],
        ..test_snapshot()
    });
    for (raw, canonical, tier, rank, source) in [
        ("GPT_6.3_Astra-xhigh", "gpt-6.3-astra", "B", 2, "override"),
        ("Gemini_4_Hydrogen", "gemini-4-hydrogen", "A", 3, "catalog"),
        ("Moonshot/K3.1_Pro", "kimi-k3.1-pro", "B", 2, "catalog"),
        ("MiniMax_M4", "minimax-m4", "A", 3, "routing_default"),
        ("Codex/OpenAI/gpt-5.4-high", "gpt-5.4", "B", 2, "catalog"),
        ("DeepSeek_Flash", "deepseek-v4.1-flash", "C", 1, "catalog"),
        (
            "DeepSeek_Flash_9999",
            "deepseek-flash-9999",
            "U",
            1,
            "unknown",
        ),
    ] {
        let result = &resolver.query(None, Some(raw))["classification"];
        assert_eq!(result["canonical_model"], canonical, "{raw}");
        assert_eq!(result["tier"], tier, "{raw}");
        assert_eq!(result["rank"], rank, "{raw}");
        assert_eq!(result["matched_by"], source, "{raw}");
    }
}

#[test]
fn publication_replaces_aliases_summary_and_claim_permissions_together() {
    use crate::auth::AuthContext;
    let tiers = TierConfig::default();
    let catalog = super::ModelTierCatalog {
        tiers: tiers.clone(),
        ..Default::default()
    };
    let auth = AuthContext::default();
    let old = tiers.read();
    assert_eq!(old.summary()["examples"]["S"], json!([]));
    let mut snapshot = test_snapshot();
    snapshot.models[1].aliases.push("demo-max".into());
    tiers.publish(snapshot);
    let active = tiers.read();
    assert_eq!(active.summary()["examples"]["S"], json!(["gpt-6.2-astra"]));
    assert_eq!(old.tier_for("demo-max", None), "U");
    assert_eq!(
        catalog.eligible_minima(&auth, "demo-max-high").unwrap(),
        ["C", "B", "A", "S"]
    );
    tiers.publish(TierSnapshot::default());
    assert_eq!(
        catalog.eligible_minima(&auth, "demo-max-high").unwrap(),
        ["C"]
    );
    assert_eq!(tiers.read().summary()["examples"]["S"], json!([]));
    assert_eq!(active.tier_for("demo-max", None), "S");
}

#[test]
fn exact_rules_and_glob_order_survive_import() {
    let mut snapshot = test_snapshot();
    snapshot.models[4].source = "routing_override".into();
    snapshot.tier_overrides = vec![("*".into(), "C".into()), ("gpt*".into(), "S".into())];
    snapshot.member_tier_overrides.insert(
        "Ada".into(),
        vec![("*".into(), "B".into()), ("minimax-m4".into(), "S".into())],
    );
    let resolver = Resolver::new(snapshot);
    assert_eq!(resolver.tier_for("gpt-5.4", None), "C");
    assert_eq!(resolver.tier_for("gpt-5.4", Some("Ada")), "B");
    assert_eq!(resolver.tier_for("minimax-m4", Some("Ada")), "S");
    let result = &resolver.query(None, Some("minimax-m4"))["classification"];
    assert_eq!(result["tier"], "A");
    assert_eq!(result["matched_by"], "override");
    assert_eq!(result["benchmark_sources"], json!([]));
}

#[test]
fn catalog_names_must_be_canonical_and_queryable() {
    for name in [
        "",
        "Foo",
        "foo_bar",
        "bad*id",
        "codex",
        "openai/demo",
        "demo\n",
        "demo ",
    ] {
        assert!(validate_catalog_name(name).is_err(), "{name}");
    }
    assert!(validate_catalog_name("demo-4.1-max").is_ok());
}
