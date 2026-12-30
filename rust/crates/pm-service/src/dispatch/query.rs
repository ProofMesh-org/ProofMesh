use super::DispatchQuery;
use crate::live::tiers::{normalize_model_form, normalize_model_id};
use pm_domain::DomainError;

/// Retired `attribution.MODEL_ID` character set: a leading alphanumeric,
/// then up to 95 chars from `[A-Za-z0-9 ._:/+-]`.
fn valid_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
}

/// Retired `attribution.infer_model_family`: an explicit family (anything but
/// `"unknown"`) is validated with the MODEL_ID character set and passed
/// through verbatim; otherwise the family is inferred from the canonical
/// model name — `o1/o3/o4` prefixes map to `gpt`, then the known family
/// prefixes with a `[-. 0-9]` boundary.
pub fn infer_model_family(model_id: &str, explicit_family: &str) -> Result<String, DomainError> {
    if explicit_family != "unknown" {
        if !valid_model_id(explicit_family) {
            return Err(DomainError::BadRequest("invalid model_family".into()));
        }
        return Ok(explicit_family.to_string());
    }
    let name = normalize_model_form(model_id).to_lowercase();
    let name = name.rsplit('/').next().unwrap_or(name.as_str()).to_string();
    let bytes = name.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'o'
        && matches!(bytes[1], b'1' | b'3' | b'4')
        && (bytes.len() == 2 || matches!(bytes[2], b'-' | b'.' | b' '))
    {
        return Ok("gpt".to_string());
    }
    for family in [
        "gpt", "claude", "gemini", "deepseek", "qwen", "llama", "kimi", "minimax", "glm",
        "mistral", "grok", "gemma",
    ] {
        if name.starts_with(family) {
            if let Some(rest) = name.strip_prefix(family) {
                if rest.is_empty()
                    || rest.starts_with(|c: char| {
                        c == '-' || c == '.' || c == ' ' || c.is_ascii_digit()
                    })
                {
                    return Ok(family.to_string());
                }
            }
        }
    }
    Ok("unknown".to_string())
}

impl DispatchQuery {
    /// Validates the retired query surface: `ready_only` boolean text,
    /// normalized `model_id`, positive `limit`, casefolded `model_family`
    /// with automatic family inference deferred until ranking.
    pub fn parse(
        model_family: Option<&str>,
        required_tags: Vec<String>,
        limit: Option<&str>,
        model_id: Option<&str>,
        ready_only: Option<&str>,
    ) -> Result<Self, DomainError> {
        let mut tags = Vec::with_capacity(required_tags.len());
        for raw in required_tags {
            let tag = raw.trim();
            if tag.is_empty() {
                return Err(DomainError::BadRequest(
                    "required_tags must contain non-empty strings".into(),
                ));
            }
            tags.push(tag.to_owned());
        }
        let ready_only = match ready_only.unwrap_or("false").to_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => {
                return Err(DomainError::BadRequest(
                    "ready_only must be true or false".into(),
                ))
            }
        };
        let model_id = normalize_model_id(model_id.unwrap_or("unknown"))?;
        let limit: i64 = limit
            .unwrap_or("50")
            .parse()
            .map_err(|_| DomainError::BadRequest("limit must be a positive integer".into()))?;
        if limit < 1 {
            return Err(DomainError::BadRequest(
                "limit must be a positive integer".into(),
            ));
        }
        let family = model_family.unwrap_or("unknown").trim().to_lowercase();
        // Keep automatic inference pending until we pin the catalog for ranking.
        if family != "unknown" && !valid_model_id(&family) {
            return Err(DomainError::BadRequest("invalid model_family".into()));
        }
        let model_family = family;
        Ok(Self {
            model_family,
            model_id,
            required_tags: tags,
            limit,
            ready_only,
            task_ids: None,
            exclude_task_ids: Vec::new(),
            preferred_task_id: None,
        })
    }
}
