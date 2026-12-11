use crate::DataError;
use serde_json::{json, Value};

pub(crate) fn receipt(raw: Option<&str>) -> Result<Value, DataError> {
    let result: Value = serde_json::from_str(raw.unwrap_or("null"))
        .map_err(|e| DataError::Decode(format!("invalid replica receipt: {e}")))?;
    if !result["ok"].is_boolean() {
        return Err(DataError::Decode("missing replica verdict".into()));
    }
    Ok(result)
}

// The canonical Python verifier's verdict_key, paired with the artifact identity.
// Only accepted member receipts enter this list. Attempt digests identify individual
// deliveries and include worker-specific telemetry.
fn verdict(result: &Value) -> Value {
    json!([
        result["ok"],
        result["guard_ok"],
        result["errors"],
        result["lean_error_digest"],
        result["verifiable_fact"],
        result["diagnostic"],
        result["backend"],
        result["compiler_checked"],
        result["execution_class"],
        result["retryable"],
        result["counts_toward_job_outcome"],
        result["resource_limits"]
            .as_object()
            .cloned()
            .unwrap_or_default(),
        result["artifact_sha256"]
    ])
}

pub(crate) fn agree(replicas: &[Value]) -> bool {
    let mut verdicts = replicas.iter().map(verdict);
    let first = verdicts.next();
    verdicts.all(|vote| Some(&vote) == first.as_ref())
}
