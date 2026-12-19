//! Input bounds and sanitization for MCP claim attribution, checkpoint aliases,
//! and failure evidence fields (#803, #805).
use super::{clean_planner_text, optional_str};
use pm_domain::DomainError;
use serde_json::Value;

pub(super) const MAX_CLAIM_HARNESS_BYTES: usize = 64;
pub(super) const MAX_CLAIM_MODEL_FAMILY_BYTES: usize = 96;

const MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS: usize = 96;
const MAX_FAILURE_MODEL_FAMILY_CHARS: usize = 160;
const MAX_FAILURE_TRIED_APPROACH_CHARS: usize = 240;
const MAX_FAILURE_LEAN_ERROR_DIGEST_CHARS: usize = 300;
const MAX_FAILURE_VERIFIABLE_FACT_CHARS: usize = 180;
const MAX_FAILURE_RECOMMENDED_ACTION_CHARS: usize = 180;
pub(super) const MAX_CHECKPOINT_CODE_BYTES: usize = 32_768;

fn claim_attribution_charset_ok(raw: &str) -> bool {
    raw.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
}

fn claim_attribution(raw: &str, field: &str, max_bytes: usize) -> Result<String, DomainError> {
    if raw.is_empty()
        || raw.len() > max_bytes
        || raw.chars().any(char::is_control)
        || !claim_attribution_charset_ok(raw)
    {
        return Err(DomainError::BadRequest(format!("invalid {field}")));
    }
    Ok(raw.trim().to_owned())
}

pub(super) fn claim_attribution_fields(
    args: &Value,
) -> Result<(String, String, String), DomainError> {
    let field = |name: &str, max_bytes: usize| -> Result<String, DomainError> {
        match optional_str(args, name) {
            Some(raw) => claim_attribution(raw, name, max_bytes),
            None => Ok("unknown".to_string()),
        }
    };
    Ok((
        field("model_family", MAX_CLAIM_MODEL_FAMILY_BYTES)?,
        field("harness", MAX_CLAIM_HARNESS_BYTES)?,
        field("harness_version", MAX_CLAIM_HARNESS_BYTES)?,
    ))
}

pub(super) fn public_claim_text(value: &str, max_bytes: usize) -> String {
    let cleaned = clean_planner_text(value);
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

pub(super) fn check_checkpoint_code(code: &str) -> Result<(), DomainError> {
    if code.len() > MAX_CHECKPOINT_CODE_BYTES {
        return Err(DomainError::BadRequest(format!(
            "checkpoint code exceeds {MAX_CHECKPOINT_CODE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn sanitize_failure_text(raw: &str, field: &str, max_chars: usize) -> Result<String, DomainError> {
    let cleaned = clean_planner_text(raw);
    if cleaned.chars().count() > max_chars {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {max_chars} characters"
        )));
    }
    Ok(cleaned)
}

pub(super) struct FailureEvidence {
    pub model_family: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
}

pub(super) fn parse_failure_evidence(args: &Value) -> Result<FailureEvidence, DomainError> {
    let model_family = match optional_str(args, "model_family") {
        Some(raw) => sanitize_failure_text(raw, "model_family", MAX_FAILURE_MODEL_FAMILY_CHARS)?,
        None => "unknown".to_string(),
    };
    let get = |name: &str, limit: usize| {
        sanitize_failure_text(optional_str(args, name).unwrap_or(""), name, limit)
    };
    Ok(FailureEvidence {
        model_family,
        strategy_fingerprint: get(
            "strategy_fingerprint",
            MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS,
        )?,
        tried_approach: get("tried_approach", MAX_FAILURE_TRIED_APPROACH_CHARS)?,
        lean_error_digest: get("lean_error_digest", MAX_FAILURE_LEAN_ERROR_DIGEST_CHARS)?,
        verifiable_fact: get("verifiable_fact", MAX_FAILURE_VERIFIABLE_FACT_CHARS)?,
        recommended_action: get("recommended_action", MAX_FAILURE_RECOMMENDED_ACTION_CHARS)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_claim_text_clips_and_cleans_historical_values() {
        assert_eq!(public_claim_text("codex", 64), "codex");
        let long = format!("h{}", "a".repeat(100));
        assert_eq!(public_claim_text(&long, 64).len(), 64);
        let multibyte = format!("h{}", "\u{03bb}".repeat(100));
        let clipped = public_claim_text(&multibyte, 64);
        assert!(clipped.len() <= 64);
        assert!(clipped.is_char_boundary(clipped.len()));
        assert_eq!(public_claim_text("bad\u{200B}codex", 64), "badcodex");
        assert_eq!(public_claim_text("bad\u{0007}codex", 64), "badcodex");
    }
}
