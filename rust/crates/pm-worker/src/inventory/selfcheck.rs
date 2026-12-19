//! Validation and serialization of caller-supplied probe measurements.
use super::{ascii_text, lower_hex};
use crate::Error;
use serde_json::{json, Value};

/// A caller-supplied probe report. Keep the same 32-digit lowercase hex
/// instance ID for the process lifetime. The initial result is absent.
pub struct SelfCheck<'a> {
    pub instance: &'a str,
    pub sandbox: &'a str,
    pub interval_seconds: f64,
    pub start: bool,
    pub result: Option<&'a Value>,
}

impl SelfCheck<'_> {
    pub(super) fn add_to(&self, caps: &mut Value) -> Result<(), Error> {
        if !lower_hex(self.instance, 32)
            || !matches!(self.sandbox, "none" | "bwrap" | "docker")
            || !(self.interval_seconds > 0.0 && self.interval_seconds <= 86_400.0)
        {
            return Err(Error::InvalidInventory);
        }
        if self
            .result
            .is_some_and(|value| !value.is_null() && !valid_result(value))
        {
            return Err(Error::InvalidInventory);
        }
        caps["selfcheck"] =
            json!({"interval_seconds": self.interval_seconds, "result": self.result});
        caps["selfcheck_sandbox"] = json!(self.sandbox);
        caps["selfcheck_instance"] = json!(self.instance);
        if self.start {
            caps["selfcheck_start"] = json!(true);
        }
        Ok(())
    }
}

fn valid_result(result: &Value) -> bool {
    let Some(checks) = result["checks"].as_object() else {
        return false;
    };
    result.as_object().is_some_and(|obj| obj.len() == 2)
        && result["id"].as_str().is_some_and(|id| lower_hex(id, 32))
        && !checks.is_empty()
        && checks.iter().all(|(path, check)| {
            matches!(path.as_str(), "L1" | "L1_MATHLIB" | "L2" | "CERTIFICATE")
                && valid_measurement(check)
        })
}

// The Host requires exactly these six fields, including explicit nulls.
// Only the Host can evaluate a measurement against its challenge.
fn valid_measurement(check: &Value) -> bool {
    let optional = |key: &str, valid: fn(&str) -> bool| {
        check
            .get(key)
            .is_some_and(|v| v.is_null() || v.as_str().is_some_and(valid))
    };
    check.as_object().is_some_and(|obj| obj.len() == 6)
        && check["duration_ms"].as_i64().is_some_and(|ms| ms >= 0)
        && optional("local_environment_id", |id| {
            id.strip_prefix("sha256:").is_some_and(|s| lower_hex(s, 64))
        })
        && optional("lean_version", |version| ascii_text(version, 80, b".+-"))
        && optional("reported_toolchain", |s| ascii_text(s, 120, b".+/:_-"))
        && match check["ok"].as_bool() {
            Some(true) => check.get("execution_class") == Some(&Value::Null),
            Some(false) => matches!(
                check["execution_class"].as_str(),
                Some("ENV_FAULT" | "RESOURCE_LIMIT" | "TRANSPORT")
            ),
            None => false,
        }
}
