use super::{conflict, DbResult, Failure};
use pm_domain::DomainError;
use serde_json::Value;

/// Synchronous service policy evaluated only for a new automatic Runner
/// operation, against the pinned manifest, after checking for a receipt.
/// No I/O or enqueue is allowed while the transaction holds project locks.
pub trait ProjectRunnerPreflight: std::fmt::Debug + Send + Sync {
    fn check_work(
        &self,
        project: &str,
        spec: &Value,
        delivery_kinds: &Value,
    ) -> Result<(), DomainError>;

    fn check_delivery(
        &self,
        project: &str,
        spec: &Value,
        capability: Option<&str>,
        content: &str,
    ) -> Result<(), DomainError>;
}

pub(super) enum RunnerVerification<'a> {
    Legacy,
    Manual,
    Automatic(&'a dyn ProjectRunnerPreflight),
}

pub(super) fn verification<'a>(
    spec: &Value,
    policy: Option<&'a dyn ProjectRunnerPreflight>,
) -> DbResult<RunnerVerification<'a>> {
    match spec.get("runner_verification") {
        None => Ok(RunnerVerification::Legacy),
        Some(v) if v == "manual" => Ok(RunnerVerification::Manual),
        Some(v) if v == "automatic" => policy
            .map(RunnerVerification::Automatic)
            .ok_or_else(|| conflict("runner_route_missing")),
        _ => Err(Failure(DomainError::BadRequest(
            "invalid_runner_verification".into(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omitted_mode_preserves_legacy_and_explicit_modes_fail_closed() {
        assert!(matches!(
            verification(&json!({}), None),
            Ok(RunnerVerification::Legacy)
        ));
        assert!(matches!(
            verification(&json!({"runner_verification":"manual"}), None),
            Ok(RunnerVerification::Manual)
        ));
        assert!(matches!(
            verification(&json!({"runner_verification":"automatic"}), None),
            Err(Failure(DomainError::Conflict(code))) if code == "runner_route_missing"
        ));
        for invalid in [Value::Null, json!("unknown"), json!(true)] {
            assert!(matches!(
                verification(&json!({"runner_verification": invalid}), None),
                Err(Failure(DomainError::BadRequest(code))) if code == "invalid_runner_verification"
            ));
        }
    }
}
