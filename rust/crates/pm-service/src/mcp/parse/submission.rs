use super::optional_str;
use pm_domain::{clean_planner_text, DomainError};
use serde_json::Value;

/// Compiler observations are reported by lease-holding workers and land in
/// `negative_cache` (a failure-guidance cache) before being fed back into
/// agent context. Strip Cc control characters plus bidi/zero-width/tag
/// spoofing characters (#410, #473) and bound the stored size; an oversized
/// value is rejected instead of silently truncated, and the fields stay
/// optional.
pub(in crate::mcp) const MAX_COMPILER_OBSERVATION_BYTES: usize = 4096;

pub(in crate::mcp) fn sanitize_compiler_observation(
    args: &Value,
    field: &str,
) -> Result<String, DomainError> {
    let raw = optional_str(args, field).unwrap_or("");
    let cleaned = clean_planner_text(raw);
    if cleaned.len() > MAX_COMPILER_OBSERVATION_BYTES {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {MAX_COMPILER_OBSERVATION_BYTES} bytes"
        )));
    }
    Ok(cleaned)
}

pub(in crate::mcp) const MAX_TOKEN_COUNT: i64 = 1_i64 << 62;

/// Validate reported token usage aligned with `proofmesh/service.py::validate_token_usage`.
pub fn validate_token_usage(
    tokens_used: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
) -> Result<(i64, i64, i64), DomainError> {
    for value in [tokens_used, input_tokens, output_tokens]
        .into_iter()
        .flatten()
    {
        if !(0..=MAX_TOKEN_COUNT).contains(&value) {
            return Err(DomainError::BadRequest(
                "token counts must be integers from 0 to 2**62".into(),
            ));
        }
    }
    let inp = input_tokens.unwrap_or(0);
    let outp = output_tokens.unwrap_or(0);
    let subtotal = inp
        .checked_add(outp)
        .ok_or_else(|| DomainError::BadRequest("token counts overflow".into()))?;
    if let Some(total) = tokens_used {
        if total < subtotal {
            return Err(DomainError::BadRequest(
                "tokens_used must cover input_tokens + output_tokens".into(),
            ));
        }
        return Ok((inp, outp, total));
    }
    Ok((inp, outp, subtotal))
}

pub(in crate::mcp) fn validate_submission_id_str(submission_id: &str) -> Result<(), DomainError> {
    if submission_id.is_empty()
        || submission_id.len() > 96
        || !submission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(DomainError::BadRequest(
            "submission_id must be 1-96 ASCII letters, digits, dots, underscores, or hyphens"
                .into(),
        ));
    }
    Ok(())
}

/// Enforce paired `(lease_epoch, submission_id)` validation matching
/// `proofmesh/service.py::lease_submission` and `proofmesh/submissions.py`.
pub(in crate::mcp) fn validate_paired_submission(
    lease_epoch: Option<i32>,
    submission_id: Option<&str>,
    required: bool,
) -> Result<(), DomainError> {
    if !required && lease_epoch.is_none() && submission_id.is_none() {
        return Ok(());
    }
    let Some(epoch) = lease_epoch else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    let Some(sub_id) = submission_id else {
        return Err(DomainError::BadRequest(
            "lease_epoch and submission_id must be provided together".into(),
        ));
    };
    if epoch < 1 {
        return Err(DomainError::BadRequest(
            "lease_epoch must be the positive integer returned by claim".into(),
        ));
    }
    validate_submission_id_str(sub_id)
}
