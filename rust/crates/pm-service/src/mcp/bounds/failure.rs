use super::FailureEvidence;
use crate::mcp::{
    clean_planner_text, optional_present_str, optional_str, reject_embedded_credentials,
};
use pm_domain::{CountCounterexampleInput, DomainError};
use serde::Deserialize;
use serde_json::Value;

const MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS: usize = 96;
const MAX_FAILURE_MODEL_FAMILY_CHARS: usize = 160;
const MAX_FAILURE_TRIED_APPROACH_CHARS: usize = 240;
const MAX_FAILURE_LEAN_ERROR_DIGEST_CHARS: usize = 300;
const MAX_FAILURE_VERIFIABLE_FACT_CHARS: usize = 180;
const MAX_FAILURE_RECOMMENDED_ACTION_CHARS: usize = 180;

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
pub(in crate::mcp) fn failure_fingerprint(args: &Value) -> Result<Option<String>, DomainError> {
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

pub(in crate::mcp) fn parse_count_counterexample(
    args: &Value,
    failure_class: &str,
    lease_epoch: Option<i32>,
) -> Result<Option<CountCounterexampleInput>, DomainError> {
    let Some(raw) = args.get("count_counterexample") else {
        return Ok(None);
    };
    let invalid = || {
        DomainError::BadRequest(
            "count counterexample requires an instance, reproduction and two count bounds".into(),
        )
    };
    // Serde also accepts positional structs. The wire contract is a closed object.
    if !raw.is_object() {
        return Err(invalid());
    }
    let evidence = CountCounterexampleInput::deserialize(raw)
        .map_err(|_| invalid())?
        .normalize(failure_class, lease_epoch)?;
    reject_embedded_credentials(raw)?;
    Ok(Some(evidence))
}

pub(in crate::mcp) fn parse_failure_evidence(args: &Value) -> Result<FailureEvidence, DomainError> {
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
