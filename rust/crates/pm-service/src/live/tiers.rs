//! Model routing snapshot aligned with proofmesh/model_tiers.py.
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
const SOURCES: &[&str] = &[
    "FrontierMath v2 Tiers 1-3 (Epoch AI, 2026-11-27)",
    "MathArena expected performance (ETH Zurich, 2026-12-01)",
    "Artificial Analysis HLE-Diamond (2026-12-02)",
];
const PENDING: &[&str] = &["step-5", "step-5-preview", "glm-5.4"];
const CATALOG: &[(&str, &str)] = &[
    ("gpt-6.2-astra", "S"),
    ("gpt-6-astra", "S"),
    ("gpt-6.1-sol", "S"),
    ("gpt-6.2-sol", "S"),
    ("claude-fable-5-2", "S"),
    ("claude-mythos-5-2", "S"),
    ("claude-opus-5-5", "S"),
    ("claude-opus-5-6", "S"),
    ("gemini-4-neon", "S"),
    ("gemini-4-carbon", "S"),
    ("gpt-6.1-terra", "A"),
    ("claude-fable-5-1", "A"),
    ("gpt-6-sol", "A"),
    ("gpt-5.6-sol", "A"),
    ("claude-sonnet-5-5", "A"),
    ("claude-sonnet-5-6", "A"),
    ("gemini-4-hydrogen", "A"),
    ("gpt-5.5-pro", "A"),
    ("claude-fable-5", "A"),
    ("gemini-4-argon", "A"),
    ("claude-opus-5", "A"),
    ("gpt-5.5", "A"),
    ("gpt-5.4-pro", "B"),
    ("gpt-5.6-terra", "B"),
    ("claude-opus-4-8", "B"),
    ("gpt-6-luna", "B"),
    ("gpt-5.4", "B"),
    ("qwen4-max", "B"),
    ("claude-haiku-5-5", "B"),
    ("qwen3.8-max", "B"),
    ("muse-spark-1-3", "B"),
    ("gemini-3.7-flash", "B"),
    ("claude-opus-4-7", "B"),
    ("kimi-k3.1-pro", "B"),
    ("muse-wonder", "B"),
    ("deepseek-v4.1-flash-1214", "B"),
    ("glm-5.3", "C"),
    ("gemini-3.8-flash", "C"),
    ("deepseek-v4.1-flash", "C"),
    ("gpt-5.2", "C"),
    ("claude-opus-4-6", "C"),
    ("grok-4.6", "C"),
    ("claude-sonnet-5", "C"),
    ("deepseek-v4-pro", "C"),
    ("qwen3.7-max", "C"),
    ("gemini-3.5-flash", "C"),
    ("kimi-k3", "C"),
    ("kimi-k3.2-flash", "C"),
    ("hy4", "C"),
];
const ROUTING: &[(&str, &str)] = &[
    ("chatgpt-dot", "S"),
    ("minimax-m4", "A"),
    ("minimax-m3.1-flash", "U"),
    ("minimax-m3", "U"),
];
const ALIASES: &[(&str, &str)] = &[
    ("gemini-neon", "gemini-4-neon"),
    ("big-fat-fish-v4.1-flash", "deepseek-v4.1-flash"),
    ("k3.1-pro", "kimi-k3.1-pro"),
    ("tencent-hunyuan-hy", "hy4"),
    ("hy4-preview", "hy4"),
    ("deepseek-flash", "deepseek-v4.1-flash"),
    ("gpt-6.2astra", "gpt-6.2-astra"),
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

#[derive(Clone, Default)]
pub struct TierConfig {
    pub tier_overrides: TierRules,
    pub member_tier_overrides: BTreeMap<String, TierRules>,
}

impl TierConfig {
    pub(super) fn rules(&self, member: Option<&str>) -> Cow<'_, TierRules> {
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

    pub(crate) fn tier_for(&self, model: &str, member: Option<&str>) -> String {
        classification(&canonical_model_name(model), &self.rules(member))
            .0
            .to_owned()
    }
}

fn lookup<'a>(items: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    items.iter().find(|(k, _)| *k == key).map(|p| p.1)
}

/// Lowercase, collapse whitespace/underscores to hyphens, strip stacked gateway
/// provider prefixes (e.g. `google/openai/gpt-5` -> `gpt-5`), and normalize
/// `claude-<family>-<major>.<minor>` dots to hyphens.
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

pub fn apply_tier_alias(name: &str) -> String {
    lookup(ALIASES, name)
        .map(str::to_owned)
        .unwrap_or_else(|| name.to_owned())
}

/// Canonicalises a tier-override key while preserving effort suffixes, so globs
/// like `deepseek-*-max` keep matching only that variant.
pub fn override_pattern(value: &str) -> String {
    apply_tier_alias(&normalize_model_form(value))
}

pub fn canonical_model_name(model: &str) -> String {
    let mut id = normalize_model_form(model);
    while lookup(CATALOG, &id).is_none() && id != "qwen3-max" {
        match id.rsplit_once('-') {
            Some((base, "low" | "medium" | "high" | "xhigh" | "max")) => id.truncate(base.len()),
            _ => break,
        }
    }
    apply_tier_alias(&id)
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

fn classification<'a>(name: &str, rules: &'a [(String, String)]) -> (&'a str, &'static str) {
    if let Some((_, tier)) = rules
        .iter()
        .find(|(k, _)| k == name)
        .or_else(|| rules.iter().find(|(k, _)| glob(k, name)))
    {
        return (tier, "override");
    }
    if let Some(t) = lookup(ROUTING, name) {
        return (t, "routing_default");
    }
    if let Some(t) = lookup(CATALOG, name) {
        return (t, "catalog");
    }
    match name {
        "muse-spark-1.3" | "kimi-k3.1-pro-preview" => ("B", "pattern"),
        "grok-4-6" | "deepseek-flash-preview" => ("C", "pattern"),
        _ => ("U", "unknown"),
    }
}
pub fn classify_model(model: &str, rules: &[(String, String)]) -> Value {
    let name = canonical_model_name(model);
    let (tier, matched) = classification(&name, rules);
    let sources = if lookup(ROUTING, &name).is_some() {
        &[][..]
    } else {
        SOURCES
    };
    json!({"model_id":model,"canonical_model":name,"tier":tier,"rank":rank(tier),"matched_by":matched,"label":lookup(LABELS,tier),"benchmark_sources":sources})
}
pub fn tier_catalog_payload(rules: &[(String, String)]) -> Value {
    let mut tiers = json!({});
    for (tier, description) in DESCRIPTIONS {
        tiers[tier] = json!({"rank":rank(tier),"label":lookup(LABELS,tier),"description":description,"models":[]});
    }
    let mut seen = std::collections::HashSet::new();
    for name in CATALOG
        .iter()
        .chain(ROUTING)
        .map(|(k, _)| *k)
        .chain(PENDING.iter().copied())
        .chain(
            rules
                .iter()
                .filter(|(k, _)| !k.contains(['?', '*']))
                .map(|(k, _)| k.as_str()),
        )
    {
        if seen.insert(name) {
            let tier = classification(&canonical_model_name(name), rules).0;
            if let Some(models) = tiers.get_mut(tier).and_then(|t| t["models"].as_array_mut()) {
                models.push(json!(name))
            }
        }
    }
    json!({"sources":SOURCES,"tiers":tiers,"difficulty_target_rank":{"hard":4,"normal":2,"chore":1}})
}

pub(super) fn summary(rules: &TierRules) -> Value {
    let catalog = tier_catalog_payload(rules);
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

#[test]
fn model_spelling_preserves_versions_and_classification_sources() {
    // The fixture override does not assign a built-in tier to a new version.
    let rules = [("gpt-6.3-astra".into(), "B".into())];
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
        let result = classify_model(raw, &rules);
        assert_eq!(result["canonical_model"], canonical, "{raw}");
        assert_eq!(result["tier"], tier, "{raw}");
        assert_eq!(result["rank"], rank, "{raw}");
        assert_eq!(result["matched_by"], source, "{raw}");
    }
}

#[test]
fn chatgpt_dot_has_a_global_routing_default() {
    let dot = classify_model("chatgpt-dot", &[]);
    assert_eq!(dot["tier"], "S");
    assert_eq!(dot["matched_by"], "routing_default");
    assert_eq!(dot["benchmark_sources"], json!([]));
    for generic in ["ChatGPT", "other", "chatgpt-dot-preview"] {
        assert_eq!(classify_model(generic, &[])["tier"], "U", "{generic}");
    }
    let rules = [("chatgpt-dot".into(), "A".into())];
    assert_eq!(classify_model("chatgpt-dot", &rules)["tier"], "A");
}

#[test]
fn december_release_models_are_catalogued() {
    for (model, tier) in [
        ("claude-opus-5-6", "S"),
        ("claude-sonnet-5-6", "A"),
        ("deepseek-v4.1-flash-1214", "B"),
        ("kimi-k3.2-flash", "C"),
    ] {
        let result = classify_model(model, &[]);
        assert_eq!(result["tier"], tier, "{model}");
        assert_eq!(result["matched_by"], "catalog", "{model}");
    }
    for (raw, canonical) in [
        ("Claude_Opus_5.6-max", "claude-opus-5-6"),
        ("Claude_Sonnet_5.6-max", "claude-sonnet-5-6"),
        ("Moonshot/Kimi_K3.2_Flash", "kimi-k3.2-flash"),
    ] {
        assert_eq!(
            classify_model(raw, &[])["canonical_model"],
            canonical,
            "{raw}"
        );
    }
}

#[test]
fn normalize_model_form_and_override_pattern_dedup_stacked_prefixes_and_aliases() {
    assert_eq!(normalize_model_form("google/openai/gpt-5"), "gpt-5");
    assert_eq!(override_pattern("Google/OpenAI/gpt-5"), "gpt-5");
    assert_eq!(override_pattern("Gemini_Neon"), "gemini-4-neon");
    assert_eq!(override_pattern("deepseek-*-max"), "deepseek-*-max");
    assert_eq!(apply_tier_alias("k3.1-pro"), "kimi-k3.1-pro");
}
