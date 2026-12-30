pub fn validate_catalog_name(name: &str) -> Result<(), String> {
    if normalize_model_id(name).is_err() || normalize_model_form(name) != name {
        return Err("invalid or non-canonical model name".into());
    }
    Ok(())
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
