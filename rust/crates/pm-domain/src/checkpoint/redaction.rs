use super::MAX_CHECKPOINT_TEXT_BYTES;
use serde_json::Value;

pub(super) fn is_sensitive_key(key: &str) -> bool {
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

pub(super) fn sanitize_json_value(val: Value) -> Value {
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
