//! Input bounds and sanitization for MCP claim attribution, checkpoint aliases,
//! and failure evidence fields (#803, #805).

use super::{clean_planner_text, optional_i32, optional_present_str, optional_str, required_str};
use pm_domain::DomainError;
use serde_json::Value;

mod checkpoint;
mod failure;

pub(super) use checkpoint::parse_checkpoint;
pub(super) use failure::{failure_fingerprint, parse_count_counterexample, parse_failure_evidence};

#[cfg(test)]
mod tests;

pub(super) const MAX_CLAIM_HARNESS_BYTES: usize = 64;
pub(super) const MAX_CLAIM_MODEL_FAMILY_BYTES: usize = 96;
pub(super) const MAX_CHECKPOINT_CODE_BYTES: usize = 32_768;
pub(super) const MAX_CHECKPOINT_NOTE_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckpointWarning {
    Empty,
    NoteOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedCheckpoint {
    pub checkpoint_code: String,
    pub warning: Option<CheckpointWarning>,
}

pub(super) struct FailureEvidence {
    pub model_family: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
}

pub(super) fn claim_budgets(args: &Value) -> Result<(Option<i32>, Option<i32>), DomainError> {
    let minutes = optional_i32(args, "available_minutes")?;
    if minutes.is_some_and(|value| !(1..=10_080).contains(&value)) {
        return Err(DomainError::BadRequest(
            "available_minutes must be an integer from 1 to 10080".into(),
        ));
    }
    let attempts = optional_i32(args, "max_verify_attempts")?;
    if attempts.is_some_and(|value| !(1..=10_000).contains(&value)) {
        return Err(DomainError::BadRequest(
            "max_verify_attempts must be an integer from 1 to 10000".into(),
        ));
    }
    Ok((minutes, attempts))
}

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
