//! Unified structured debug checkpoint contract (`pm.checkpoint.v1`) shared across
//! Rust Host layers and Python worker/sync components.
//!
//! Strictly I/O-free: defines schema types, correlation fields, anomaly flags,
//! mandatory secret redaction, and JSONL serialization.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema version tag emitted on every checkpoint line.
pub const CHECKPOINT_SCHEMA: &str = "pm.checkpoint.v1";

/// `tracing` event target intercepted by `pm-host`'s checkpoint sink layer.
pub const CHECKPOINT_TARGET: &str = "pm_checkpoint";

/// Environment variable toggling checkpoint logging (`1` / `true` / `yes` / `on`).
pub const CHECKPOINT_ENABLED_ENV: &str = "PROOFMESH_CHECKPOINT_LOG";

/// Optional JSONL append-only file path for checkpoints (defaults to stderr when unset).
pub const CHECKPOINT_PATH_ENV: &str = "PROOFMESH_CHECKPOINT_LOG_PATH";

/// Slow stage threshold in milliseconds (default: 250 ms).
pub const CHECKPOINT_SLOW_MS_ENV: &str = "PROOFMESH_CHECKPOINT_SLOW_MS";

/// Default slow-stage threshold in milliseconds.
pub const DEFAULT_CHECKPOINT_SLOW_MS: f64 = 250.0;

/// Maximum length of redacted free-text detail fields.
pub const MAX_CHECKPOINT_TEXT_BYTES: usize = 512;

/// Standardized outcome classification for a checkpoint hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointOutcome {
    Ok,
    Conflict,
    Timeout,
    Deadlock,
    Fallback,
    Dropped,
    Error,
}

/// Structured single-line checkpoint payload (`pm.checkpoint.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointEvent {
    pub schema: String,
    pub ts_ms: u64,
    pub service: String,
    pub layer: String,
    pub flow: String,
    pub stage: String,
    pub outcome: CheckpointOutcome,
    pub elapsed_ms: f64,
    pub slow: bool,
    pub request_id: Option<String>,
    pub task_id: Option<String>,
    pub node_id: Option<String>,
    pub lease_epoch: Option<i32>,
    pub submission_id: Option<String>,
    pub job_id: Option<String>,
    pub worker_id: Option<String>,
    pub claim_id: Option<String>,
    pub outbox_key: Option<String>,
    pub member_id: Option<String>,
    pub before_state: Option<String>,
    pub after_state: Option<String>,
    pub pg_code: Option<String>,
    pub error_code: Option<String>,
    pub anomaly_flags: Vec<String>,
    pub detail: BTreeMap<String, Value>,
}

impl CheckpointEvent {
    pub fn new(
        layer: impl Into<String>,
        flow: impl Into<String>,
        stage: impl Into<String>,
    ) -> Self {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        Self {
            schema: CHECKPOINT_SCHEMA.to_string(),
            ts_ms,
            service: "pm-host".to_string(),
            layer: layer.into(),
            flow: flow.into(),
            stage: stage.into(),
            outcome: CheckpointOutcome::Ok,
            elapsed_ms: 0.0,
            slow: false,
            request_id: None,
            task_id: None,
            node_id: None,
            lease_epoch: None,
            submission_id: None,
            job_id: None,
            worker_id: None,
            claim_id: None,
            outbox_key: None,
            member_id: None,
            before_state: None,
            after_state: None,
            pg_code: None,
            error_code: None,
            anomaly_flags: Vec::new(),
            detail: BTreeMap::new(),
        }
    }

    pub fn outcome(mut self, outcome: CheckpointOutcome) -> Self {
        self.outcome = outcome;
        self
    }

    pub fn elapsed_ms(mut self, elapsed_ms: f64) -> Self {
        self.elapsed_ms = if elapsed_ms.is_finite() && elapsed_ms >= 0.0 {
            (elapsed_ms * 100.0).round() / 100.0
        } else {
            0.0
        };
        self
    }

    pub fn request_id(mut self, val: impl Into<String>) -> Self {
        self.request_id = non_empty(val.into());
        self
    }

    pub fn task_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.task_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn node_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.node_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn lease_epoch(mut self, val: Option<i32>) -> Self {
        self.lease_epoch = val;
        self
    }

    pub fn submission_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.submission_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn job_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.job_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn worker_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.worker_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn claim_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.claim_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn member_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.member_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn transition(
        mut self,
        before: Option<impl Into<String>>,
        after: Option<impl Into<String>>,
    ) -> Self {
        self.before_state = before.and_then(|v| non_empty(v.into()));
        self.after_state = after.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn pg_code(mut self, val: Option<impl Into<String>>) -> Self {
        self.pg_code = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn error_code(mut self, val: Option<impl Into<String>>) -> Self {
        self.error_code = val.and_then(|v| non_empty(redact_checkpoint_text(&v.into())));
        self
    }

    pub fn anomaly(mut self, flag: impl Into<String>) -> Self {
        let f = flag.into();
        if !f.is_empty() && !self.anomaly_flags.iter().any(|existing| existing == &f) {
            self.anomaly_flags.push(f);
        }
        self
    }

    pub fn anomaly_if(self, cond: bool, flag: impl Into<String>) -> Self {
        if cond {
            self.anomaly(flag)
        } else {
            self
        }
    }

    pub fn detail_kv(mut self, key: impl Into<String>, value: Value) -> Self {
        let key_str = key.into();
        let sanitized = if is_sensitive_key(&key_str) {
            Value::String("<REDACTED>".to_string())
        } else {
            sanitize_json_value(value)
        };
        self.detail.insert(key_str, sanitized);
        self
    }

    /// Serializes this checkpoint event into a single-line JSON string.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"schema\":\"{CHECKPOINT_SCHEMA}\",\"stage\":\"{}\",\"outcome\":\"error\",\"error_code\":\"checkpoint_serialize_failed\"}}",
                self.stage
            )
        })
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_sensitive_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "token"
            | "token_hash"
            | "session_hash"
            | "issuer_hash"
            | "password"
            | "secret"
            | "kproof"
            | "artifact"
            | "proof_body"
            | "merged_source"
            | "authorization"
            | "cookie"
    )
}

fn sanitize_json_value(val: Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_checkpoint_text(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_json_value).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_key(&k) {
                    out.insert(k, Value::String("<REDACTED>".to_string()));
                } else {
                    out.insert(k, sanitize_json_value(v));
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Scrubs credentials, DSN passwords, session tokens, and bidi control chars from log text.
pub fn redact_checkpoint_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_CHECKPOINT_TEXT_BYTES));
    // Strip control chars and Unicode bidi overrides first.
    for ch in input.chars() {
        let cp = ch as u32;
        if cp < 0x20 || (0x202A..=0x202E).contains(&cp) || (0x2066..=0x2069).contains(&cp) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }

    out = redact_bearer_token(&out);
    for prefix in [
        "pm_recovery_",
        "pm_device_",
        "pm_setup_",
        "pm_agent_",
        "pm_inst_",
        "pm_web_",
        "pm_dev_",
        "pmt_",
        "pmi_",
        "pmx_",
        "ghp_",
        "gho_",
        "github_pat_",
    ] {
        out = redact_prefix_token(&out, prefix);
    }
    out = redact_long_prefix_token(&out, "pm_", 24);
    out = redact_dsn_password(&out);

    if out.len() > MAX_CHECKPOINT_TEXT_BYTES {
        let mut end = MAX_CHECKPOINT_TEXT_BYTES.saturating_sub(14);
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("...[truncated]");
    }
    out
}

fn redact_bearer_token(text: &str) -> String {
    const NEEDLE: &[u8] = b"bearer ";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if pos + NEEDLE.len() <= bytes.len()
            && bytes[pos..pos + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE)
        {
            out.push_str(&text[pos..pos + NEEDLE.len()]);
            out.push_str("<REDACTED>");
            let after = &text[pos + NEEDLE.len()..];
            let skip = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '}')
                })
                .unwrap_or(after.len());
            pos += NEEDLE.len() + skip;
        } else {
            let ch = text[pos..].chars().next().unwrap();
            out.push(ch);
            pos += ch.len_utf8();
        }
    }
    out
}

fn redact_long_prefix_token(text: &str, prefix: &str, min_tail_len: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(prefix) {
        let after = &rest[idx + prefix.len()..];
        let skip = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            .unwrap_or(after.len());
        if skip >= min_tail_len {
            out.push_str(&rest[..idx]);
            out.push_str("<REDACTED>");
            rest = &after[skip..];
        } else {
            out.push_str(&rest[..idx + prefix.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_prefix_token(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        if prefix.ends_with(' ') {
            out.push_str(prefix);
        }
        out.push_str("<REDACTED>");
        let after = &rest[idx + prefix.len()..];
        let skip = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '}'))
            .unwrap_or(after.len());
        rest = &after[skip..];
    }
    out.push_str(rest);
    out
}

fn redact_dsn_password(text: &str) -> String {
    let mut current = text.to_string();
    for scheme in ["postgresql://", "postgres://"] {
        if !current.contains(scheme) {
            continue;
        }
        let mut buf = String::with_capacity(current.len());
        let mut cur = current.as_str();
        while let Some(idx) = cur.find(scheme) {
            buf.push_str(&cur[..idx + scheme.len()]);
            let after = &cur[idx + scheme.len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')'))
                .unwrap_or(after.len());
            let authority = &after[..end];
            if let Some(at_pos) = authority.find('@') {
                let userinfo = &authority[..at_pos];
                if let Some(colon_pos) = userinfo.find(':') {
                    buf.push_str(&userinfo[..colon_pos + 1]);
                    buf.push_str("<REDACTED>");
                    buf.push_str(&authority[at_pos..]);
                } else {
                    buf.push_str(authority);
                }
            } else {
                buf.push_str(authority);
            }
            cur = &after[end..];
        }
        buf.push_str(cur);
        current = buf;
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_dsn_and_bidi() {
        let long_pm = format!("pm_{}", "z".repeat(43));
        let raw = format!(
            "Authorization: BEARER secret123 dsn=postgresql://pm:topsecret@10.0.0.2:5432/db \
             sess=pm_web_abcdef123456 pat=pmt_987654321 agent=pm_agent_xyz123 inst=pm_inst_uvw456 \
             raw={long_pm} table=pm_projects \u{202e}hi"
        );
        let scrubbed = redact_checkpoint_text(&raw);
        for leaked in [
            "secret123",
            "topsecret",
            "abcdef123456",
            "987654321",
            "xyz123",
            "uvw456",
            &long_pm,
        ] {
            assert!(!scrubbed.contains(leaked), "leaked {leaked}: {scrubbed}");
        }
        assert!(!scrubbed.contains('\u{202e}'));
        assert!(scrubbed.contains("postgresql://pm:<REDACTED>@10.0.0.2:5432/db"));
        assert!(scrubbed.contains("table=pm_projects"));
    }

    #[test]
    fn checkpoint_event_serializes_with_sanitized_detail() {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.claim.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(12.345)
            .node_id(Some("n_1"))
            .lease_epoch(Some(2))
            .anomaly("init_deadline_uncapped")
            .anomaly("init_deadline_uncapped")
            .detail_kv("token", Value::String("raw-secret".into()))
            .detail_kv("safe", Value::Bool(true));
        let line = ev.to_json_line();
        let parsed: Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(parsed["schema"], CHECKPOINT_SCHEMA);
        assert_eq!(parsed["stage"], "mcp.claim.done");
        assert_eq!(parsed["elapsed_ms"], 12.35);
        assert_eq!(parsed["anomaly_flags"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["detail"]["token"], "<REDACTED>");
        assert_eq!(parsed["detail"]["safe"], true);
    }
}
