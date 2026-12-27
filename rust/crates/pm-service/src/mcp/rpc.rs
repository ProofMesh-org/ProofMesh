//! JSON-RPC 2.0 envelope builders, digests, and native tool error conversions.

use super::McpOutcome;
use pm_domain::DomainError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> McpOutcome {
    McpOutcome::Reply(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    }))
}

pub(super) fn rpc_ok(id: Value, result: Value) -> McpOutcome {
    McpOutcome::Reply(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
}

pub(super) fn tool_ok(id: Value, payload: &Value) -> McpOutcome {
    let is_error = payload
        .as_object()
        .and_then(|o| o.get("ok"))
        .and_then(Value::as_bool)
        == Some(false);
    rpc_ok(
        id,
        json!({
            "content": [{"type": "text", "text": payload.to_string()}],
            "isError": is_error,
        }),
    )
}

pub(super) fn tool_error(id: Value, message: impl Into<String>) -> McpOutcome {
    rpc_ok(
        id,
        json!({
            "content": [{"type": "text", "text": message.into()}],
            "isError": true,
        }),
    )
}

pub(super) fn valid_rpc_id(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

pub(super) fn canonical_digest(operation: &str, args: &Value) -> String {
    let payload = json!({"op": operation, "args": args}).to_string();
    hex::encode(Sha256::digest(payload.as_bytes()))
}

fn escape_json_ascii(compact_json: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(compact_json.len());
    for ch in compact_json.chars() {
        if (ch as u32) < 0x7f {
            out.push(ch);
        } else {
            let mut buf = [0_u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                let _ = write!(&mut out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Compute a submission payload digest byte-for-byte identical to Python
/// `Submission.from_request` (`json.dumps(payload, sort_keys=True, separators=(",", ":"))`).
pub fn submission_payload_digest(payload: &Value) -> String {
    let encoded = escape_json_ascii(&payload.to_string());
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

pub(super) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[derive(Debug)]
pub(super) enum NativeToolError {
    Rpc(i64, String),
    Domain(DomainError),
}

pub(super) fn native_error_to_domain(err: NativeToolError) -> DomainError {
    match err {
        NativeToolError::Domain(d) => d,
        NativeToolError::Rpc(-32003, msg) => DomainError::Forbidden(msg),
        NativeToolError::Rpc(_, msg) => DomainError::BadRequest(msg),
    }
}

impl From<DomainError> for NativeToolError {
    fn from(value: DomainError) -> Self {
        Self::Domain(value)
    }
}

impl From<(i64, String)> for NativeToolError {
    fn from((code, msg): (i64, String)) -> Self {
        Self::Rpc(code, msg)
    }
}
