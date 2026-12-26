use pm_domain::DomainError;
use serde_json::Value;

/// Shared by HTTP and MCP. An omitted precondition remains available to legacy
/// non-browser callers. An explicit invalid value must never disable the guard.
pub fn expected_release_epoch(
    value: Option<&Value>,
    required: bool,
) -> Result<Option<i32>, DomainError> {
    match value {
        Some(value) => value
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| {
                DomainError::BadRequest("expected_lease_epoch must be a positive integer".into())
            }),
        None if required => Err(DomainError::Conflict(
            "expected_lease_epoch required, refresh the workbench and confirm again".into(),
        )),
        None => Ok(None),
    }
}
