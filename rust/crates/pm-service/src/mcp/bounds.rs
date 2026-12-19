//! Input bounds and sanitization for MCP claim attribution, checkpoint aliases,
//! and failure evidence fields (#803, #805).
use super::{clean_planner_text, optional_present_str, optional_str, required_str};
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

/// Equality filters must use the same key that report_failure persists. Keep a
/// present, empty key distinct from an omitted filter, even after cleaning.
pub(super) fn failure_fingerprint(args: &Value) -> Result<Option<String>, DomainError> {
    let Some(raw) = optional_present_str(args, "strategy_fingerprint")? else {
        return Ok(None);
    };
    if raw.contains('\0')
        || raw
            .chars()
            .nth(MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS)
            .is_some()
    {
        return Err(DomainError::BadRequest(format!(
            "strategy_fingerprint must be at most {MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS} characters without NUL"
        )));
    }
    Ok(Some(clean_planner_text(raw)))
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
        strategy_fingerprint: failure_fingerprint(args)?.unwrap_or_default(),
        tried_approach: get("tried_approach", MAX_FAILURE_TRIED_APPROACH_CHARS)?,
        lean_error_digest: get("lean_error_digest", MAX_FAILURE_LEAN_ERROR_DIGEST_CHARS)?,
        verifiable_fact: get("verifiable_fact", MAX_FAILURE_VERIFIABLE_FACT_CHARS)?,
        recommended_action: get("recommended_action", MAX_FAILURE_RECOMMENDED_ACTION_CHARS)?,
    })
}

pub(super) fn post_note_fields(
    args: &Value,
) -> Result<(String, Option<String>, String), DomainError> {
    let task_id = required_str(args, "task_id")?;
    if task_id.len() > 512 {
        return Err(DomainError::BadRequest("task_id exceeds 512 bytes".into()));
    }
    let node_id = optional_present_str(args, "node_id")?
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    if node_id.as_deref().is_some_and(|v| v.len() > 512) {
        return Err(DomainError::BadRequest("node_id exceeds 512 bytes".into()));
    }
    // ARCHITECTURE.md: every note body is stripped of control and invisible
    // characters, then bounded to 2048 UTF-8 bytes (#804).
    let content = clean_planner_text(required_str(args, "content")?);
    if content.trim().is_empty() {
        return Err(DomainError::BadRequest(
            "note content must be a non-empty string".into(),
        ));
    }
    if content.len() > 2048 {
        return Err(DomainError::BadRequest(
            "note content exceeds 2048 bytes".into(),
        ));
    }
    Ok((task_id.to_string(), node_id, content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failure_fingerprint_checks_the_raw_key_before_normalization() {
        for args in [json!({}), json!({"strategy_fingerprint": null})] {
            assert_eq!(failure_fingerprint(&args).unwrap(), None);
            assert_eq!(
                parse_failure_evidence(&args).unwrap().strategy_fingerprint,
                ""
            );
        }
        let full = "λ".repeat(96);
        for key in [json!(3), json!("a\0b"), json!(format!("{full}\u{200b}"))] {
            let args = json!({"strategy_fingerprint":key});
            assert!(failure_fingerprint(&args).is_err());
            assert!(parse_failure_evidence(&args).is_err());
        }
        for key in ["", " A%_b ", &full] {
            let args = json!({"strategy_fingerprint":key});
            assert_eq!(failure_fingerprint(&args).unwrap().as_deref(), Some(key));
            assert_eq!(
                parse_failure_evidence(&args).unwrap().strategy_fingerprint,
                key
            );
        }
    }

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
