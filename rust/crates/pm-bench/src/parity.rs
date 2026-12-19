//! Black-box dual-run parity comparison for the phase-one hot routes (#317).
//!
//! Fetches the same route from two running Hosts (Python legacy and Rust) and
//! compares what the #326 contract pins: status, content type, JSON key set,
//! field types and values -- except for keys in [`DYNAMIC_KEYS`], whose
//! subtrees are time-series or implementation-declared and exempt from value
//! comparison (key-set and type checks still apply). Structural comparison is
//! recursive; arrays compare length and element-wise over the shared prefix.
//!
//! Skeleton scope: happy path plus the anonymous 401 branch on auth routes.
//! The 403 verifier branch and the 400 invalid-parameter branches land with
//! the token-driven run.
//!
//! @author 署名：406464 — 大肥鱼 @ DeepSeek Harness

use serde_json::Value;

/// Keys whose value subtrees are exempt from cross-Host comparison.
///
/// `version` is a per-implementation declaration (the Python `__version__` and
/// the Rust workspace version need not match), `next_cursor` is a pagination
/// cursor, and the cluster/live sub-trees are live counters that drift between
/// the two requests. Key-set and type checks still apply to exempt keys.
pub const DYNAMIC_KEYS: &[&str] = &[
    "version",
    "next_cursor",
    "runtime",
    "online",
    "outcomes",
    "recent_activity",
    "tasks_summary",
    "model_tiers_summary",
];

/// Token role used to issue one contract probe request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeToken {
    Anonymous,
    Member,
    Verifier,
}

/// One contract probe branch outside the happy-path route table: the
/// invalid-parameter 400s and the verifier 403 on `/api/tasks`, all pinned by
/// the #326 contract suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub path: &'static str,
    pub token: ProbeToken,
    pub expect: u16,
}

/// Probe branches pinned by the #326 contract suite.
pub const PROBES: &[Probe] = &[
    Probe {
        path: "/api/site-notices?unread=invalid",
        token: ProbeToken::Anonymous,
        expect: 400,
    },
    Probe {
        path: "/api/tasks?ready_only=invalid",
        token: ProbeToken::Member,
        expect: 400,
    },
    Probe {
        path: "/api/tasks",
        token: ProbeToken::Verifier,
        expect: 403,
    },
];

/// One Host's observed response for one route request.
#[derive(Debug)]
pub struct View {
    /// False when sending the request or reading the response body failed.
    pub reachable: bool,
    /// Transport failure text when [`View::reachable`] is false.
    pub unreachable_reason: Option<String>,
    pub status: u16,
    pub content_type: Option<String>,
    /// Parsed JSON body; `Value::Null` when unavailable.
    pub body: Value,
    /// True when the status was 200, the content type was JSON and the body
    /// parsed.
    pub body_ok: bool,
    /// Response ETag header when present.
    pub etag: Option<String>,
    /// True when a configured credential string appeared in the raw body.
    pub leaked: bool,
}

impl View {
    /// Marker for a transport failure, including a failed body read.
    pub fn unreachable(reason: impl Into<String>) -> Self {
        Self {
            reachable: false,
            unreachable_reason: Some(reason.into()),
            status: 0,
            content_type: None,
            body: Value::Null,
            body_ok: false,
            etag: None,
            leaked: false,
        }
    }

    /// Marker for a parsed 200 JSON body (test and driver convenience).
    pub fn json(body: Value) -> Self {
        Self {
            reachable: true,
            unreachable_reason: None,
            status: 200,
            content_type: Some("application/json".to_string()),
            body,
            body_ok: true,
            etag: None,
            leaked: false,
        }
    }
}

/// ETag header format pinned by the #326 contract: optional `W/` prefix then
/// a quoted token with no quotes, CR or LF inside.
pub fn etag_format_ok(etag: &str) -> bool {
    let rest = etag.strip_prefix("W/").unwrap_or(etag);
    rest.len() >= 2
        && rest.starts_with('"')
        && rest.ends_with('"')
        && !rest[1..rest.len() - 1].contains(['"', '\r', '\n'])
}

/// True when any non-empty secret token string appears in the raw body bytes.
pub fn body_leaks(body: &[u8], secrets: &[String]) -> bool {
    secrets
        .iter()
        .filter(|s| !s.is_empty() && s.len() <= body.len())
        .any(|s| body.windows(s.len()).any(|w| w == s.as_bytes()))
}

/// What kind of parity broke.
#[derive(Debug, PartialEq, Eq)]
pub enum DiffKind {
    Unreachable,
    Status,
    ContentType,
    KeySet,
    Type,
    Value,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParityDiff {
    pub kind: DiffKind,
    pub detail: String,
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_dynamic(key: &str) -> bool {
    DYNAMIC_KEYS.contains(&key)
}

fn diff_value(path: &str, a: &Value, b: &Value, out: &mut Vec<ParityDiff>) {
    match (a, b) {
        (Value::Object(am), Value::Object(bm)) => diff_object(path, am, bm, out),
        (Value::Array(aa), Value::Array(ab)) => diff_array(path, aa, ab, out),
        _ => {
            if a != b {
                out.push(ParityDiff {
                    kind: DiffKind::Value,
                    detail: format!("{path}: {a} vs {b}"),
                });
            }
        }
    }
}

fn diff_array(path: &str, a: &[Value], b: &[Value], out: &mut Vec<ParityDiff>) {
    if a.len() != b.len() {
        out.push(ParityDiff {
            kind: DiffKind::Value,
            detail: format!("{path}: length {} vs {}", a.len(), b.len()),
        });
    }
    for (index, (av, bv)) in a.iter().zip(b.iter()).enumerate() {
        diff_value(&format!("{path}[{index}]"), av, bv, out);
    }
}

fn diff_object(
    path: &str,
    a: &serde_json::Map<String, Value>,
    b: &serde_json::Map<String, Value>,
    out: &mut Vec<ParityDiff>,
) {
    for key in a.keys() {
        if !b.contains_key(key) {
            out.push(ParityDiff {
                kind: DiffKind::KeySet,
                detail: format!("{path}{key} missing on rust Host"),
            });
        }
    }
    for key in b.keys() {
        if !a.contains_key(key) {
            out.push(ParityDiff {
                kind: DiffKind::KeySet,
                detail: format!("{path}{key} missing on python Host"),
            });
        }
    }
    for (key, av) in a {
        let Some(bv) = b.get(key) else { continue };
        let child = format!("{path}{key}");
        if type_name(av) != type_name(bv) {
            out.push(ParityDiff {
                kind: DiffKind::Type,
                detail: format!("{child}: {} vs {}", type_name(av), type_name(bv)),
            });
            continue;
        }
        if is_dynamic(key) {
            continue;
        }
        diff_value(&child, av, bv, out);
    }
}

/// Compare two Host views of one route; an empty result means parity holds.
///
/// Unreachable responses and differing HTTP statuses are terminal: no body
/// comparison follows. A Content-Type mismatch is reported but not terminal,
/// so body drift in the same response (for example JSON key-set, type or value
/// differences) is still reported instead of being masked by the header diff.
pub fn compare_views(a: &View, b: &View) -> Vec<ParityDiff> {
    let mut out = Vec::new();
    if !a.reachable || !b.reachable {
        let mut detail = Vec::new();
        if !a.reachable {
            detail.push(format!(
                "python Host unreachable: {}",
                a.unreachable_reason.as_deref().unwrap_or("-")
            ));
        }
        if !b.reachable {
            detail.push(format!(
                "rust Host unreachable: {}",
                b.unreachable_reason.as_deref().unwrap_or("-")
            ));
        }
        out.push(ParityDiff {
            kind: DiffKind::Unreachable,
            detail: detail.join("; "),
        });
        return out;
    }
    if a.status != b.status {
        out.push(ParityDiff {
            kind: DiffKind::Status,
            detail: format!("{} vs {}", a.status, b.status),
        });
        return out;
    }
    if a.content_type != b.content_type {
        // Header drift must not hide body drift (#317): record it and fall
        // through to the body comparison below.
        out.push(ParityDiff {
            kind: DiffKind::ContentType,
            detail: format!("{:?} vs {:?}", a.content_type, b.content_type),
        });
    }
    match (a.body_ok, b.body_ok) {
        (true, true) => diff_value("", &a.body, &b.body, &mut out),
        (true, false) | (false, true) => out.push(ParityDiff {
            kind: DiffKind::Value,
            detail: format!("body parseable on one side only ({})", a.body_ok),
        }),
        (false, false) => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_table_pins_contract_branches() {
        assert_eq!(PROBES.len(), 3);
        assert!(PROBES.iter().all(|p| p.expect == 400 || p.expect == 403));
        assert!(PROBES
            .iter()
            .any(|p| p.path.contains("unread=invalid") && p.expect == 400));
        assert!(PROBES
            .iter()
            .any(|p| p.path.contains("ready_only=invalid") && p.token == ProbeToken::Member));
        assert!(PROBES
            .iter()
            .any(|p| p.token == ProbeToken::Verifier && p.expect == 403));
    }

    #[test]
    fn identical_views_parity() {
        let v = View::json(json!({"a": 1, "b": {"c": [1, 2]}}));
        assert_eq!(compare_views(&v, &v), vec![]);
    }

    #[test]
    fn status_and_content_type_diffs() {
        let a = View::json(json!({}));
        let mut b = View::json(json!({}));
        b.status = 500;
        assert_eq!(compare_views(&a, &b)[0].kind, DiffKind::Status);
        let mut c = View::json(json!({}));
        c.content_type = Some("text/html".to_string());
        assert_eq!(compare_views(&a, &c)[0].kind, DiffKind::ContentType);
    }

    #[test]
    fn content_type_diff_does_not_mask_json_diffs() {
        // #317: a stale Content-Type charset difference used to end the
        // comparison early and hide JSON drift in the very same response.
        let mut py = View::json(json!({"a": 1, "b": 2}));
        py.content_type = Some("application/json".to_string());
        let mut rs = View::json(json!({"a": 9, "c": 2}));
        rs.content_type = Some("application/json; charset=utf-8".to_string());

        let diffs = compare_views(&py, &rs);

        // The header diff is still the first entry, but it is not terminal.
        assert_eq!(diffs[0].kind, DiffKind::ContentType);
        assert_eq!(diffs.len(), 4);
        assert!(diffs
            .iter()
            .any(|d| d.kind == DiffKind::KeySet && d.detail == "b missing on rust Host"));
        assert!(diffs
            .iter()
            .any(|d| d.kind == DiffKind::KeySet && d.detail == "c missing on python Host"));
        assert!(diffs
            .iter()
            .any(|d| d.kind == DiffKind::Value && d.detail == "a: 1 vs 9"));
    }

    #[test]
    fn key_set_and_type_diffs() {
        let a = View::json(json!({"a": 1, "b": 2}));
        let b = View::json(json!({"a": 1, "c": 2}));
        let diffs = compare_views(&a, &b);
        assert_eq!(diffs.len(), 2);
        assert!(diffs.iter().all(|d| d.kind == DiffKind::KeySet));
        let c = View::json(json!({"a": "1", "b": 2}));
        assert_eq!(compare_views(&a, &c)[0].kind, DiffKind::Type);
    }

    #[test]
    fn value_diff_on_plain_key() {
        let a = View::json(json!({"ok": true}));
        let b = View::json(json!({"ok": false}));
        assert_eq!(compare_views(&a, &b)[0].kind, DiffKind::Value);
    }

    #[test]
    fn dynamic_keys_exempt_from_value_but_not_type() {
        let a = View::json(json!({"version": "1.0", "online": {"total_nodes": 1}}));
        let b = View::json(json!({"version": "2.0", "online": {"total_nodes": 9}}));
        assert_eq!(compare_views(&a, &b), vec![]);
        let c = View::json(json!({"version": 1, "online": {"total_nodes": 1}}));
        assert_eq!(compare_views(&a, &c)[0].kind, DiffKind::Type);
    }

    #[test]
    fn array_length_and_element_diffs() {
        let a = View::json(json!([{"task_id": "t1"}]));
        let b = View::json(json!([{"task_id": "t1"}, {"task_id": "t2"}]));
        let diffs = compare_views(&a, &b);
        assert!(diffs
            .iter()
            .any(|d| d.kind == DiffKind::Value && d.detail.contains("length")));
        let c = View::json(json!([{"task_id": "t9"}]));
        assert!(compare_views(&a, &c)
            .iter()
            .any(|d| d.kind == DiffKind::Value));
    }

    #[test]
    fn unreachable_reports_which_side() {
        let a = View::unreachable("connection refused");
        let b = View::json(json!({}));
        let diffs = compare_views(&a, &b);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].kind, DiffKind::Unreachable);
        assert!(diffs[0].detail.contains("connection refused"));
    }

    #[test]
    fn two_failed_body_reads_break_parity() {
        let py = View::unreachable("body read failed");
        let rs = View::unreachable("body read failed");
        let diffs = compare_views(&py, &rs);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].kind, DiffKind::Unreachable);
    }

    #[test]
    fn etag_format_follows_contract_pattern() {
        assert!(etag_format_ok("\"abc\""));
        assert!(etag_format_ok("W/\"abc\""));
        assert!(etag_format_ok("\"\""));
        assert!(!etag_format_ok("abc"));
        assert!(!etag_format_ok("W/abc"));
        assert!(!etag_format_ok("\"a\"b\""));
        assert!(!etag_format_ok("\"a\nb\""));
    }

    #[test]
    fn body_leaks_detects_embedded_tokens() {
        let secrets = vec!["pm_secret_member".to_string(), String::new()];
        assert!(body_leaks(br#"{"a":"pm_secret_member"}"#, &secrets));
        assert!(!body_leaks(br#"{"a":"pm_other"}"#, &secrets));
        assert!(!body_leaks(b"", &secrets));
    }
}
