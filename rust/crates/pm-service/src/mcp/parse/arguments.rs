use pm_domain::DomainError;
use serde_json::Value;

pub(in crate::mcp) fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be a non-empty string")))
}

pub(in crate::mcp) fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(in crate::mcp) fn optional_present_str<'a>(
    args: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a string"))),
    }
}

pub(in crate::mcp) fn optional_nonempty_str<'a>(
    args: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be a non-empty string"
        ))),
    }
}

pub(in crate::mcp) fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a boolean"))),
    }
}

pub(in crate::mcp) fn optional_positive_f64(
    args: &Value,
    key: &str,
) -> Result<Option<f64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| {
                    DomainError::BadRequest(format!("{key} must be a positive finite number"))
                })?;
            Ok(Some(v))
        }
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be a positive finite number"
        ))),
    }
}

pub(in crate::mcp) fn optional_i32(args: &Value, key: &str) -> Result<Option<i32>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

pub(in crate::mcp) fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

pub(in crate::mcp) fn optional_str_list(
    args: &Value,
    key: &str,
) -> Result<Vec<String>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        DomainError::BadRequest(format!("{key} must contain non-empty strings"))
                    })
            })
            .collect(),
        Some(_) => Err(DomainError::BadRequest(format!(
            "{key} must be an array of strings"
        ))),
    }
}
