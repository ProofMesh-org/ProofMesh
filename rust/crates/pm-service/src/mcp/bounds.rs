//! Input bounds and sanitization for MCP claim attribution, checkpoint aliases,
//! and failure evidence fields (#803, #805).
use super::{
    check_scoped_fragment, clean_peer_text, clean_planner_text, optional_i32, optional_present_str,
    optional_str, required_str,
};
use crate::live::ModelTierCatalog;
use pm_domain::{CountCounterexampleInput, DomainError};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) const MAX_CLAIM_HARNESS_BYTES: usize = 64;
pub(super) const MAX_CLAIM_MODEL_FAMILY_BYTES: usize = 96;

const MAX_FAILURE_STRATEGY_FINGERPRINT_CHARS: usize = 96;
const MAX_FAILURE_MODEL_FAMILY_CHARS: usize = 160;
const MAX_FAILURE_TRIED_APPROACH_CHARS: usize = 240;
const MAX_FAILURE_LEAN_ERROR_DIGEST_CHARS: usize = 300;
const MAX_FAILURE_VERIFIABLE_FACT_CHARS: usize = 180;
const MAX_FAILURE_RECOMMENDED_ACTION_CHARS: usize = 180;
pub(super) const MAX_CHECKPOINT_CODE_BYTES: usize = 32_768;
pub(super) const MAX_CHECKPOINT_NOTE_BYTES: usize = 512;

pub(super) fn claim_budgets(args: &Value) -> Result<(Option<i32>, Option<i32>), DomainError> {
    let minutes = optional_i32(args, "available_minutes")?;
    if minutes.is_some_and(|value| !(1..=10_080).contains(&value)) {
        return Err(DomainError::BadRequest(
            "available_minutes must be an integer from 1 to 10080".into(),
        ));
    }
    let attempts = optional_i32(args, "max_verify_attempts")?;
    if attempts.is_some_and(|value| !(1..=10_000).contains(&value)) {
        return Err(DomainError::BadRequest(
            "max_verify_attempts must be an integer from 1 to 10000".into(),
        ));
    }
    Ok((minutes, attempts))
}

fn claim_attribution_charset_ok(raw: &str) -> bool {
    raw.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
}

fn claim_attribution(raw: &str, field: &str, max_bytes: usize) -> Result<String, DomainError> {
    if raw.is_empty()
        || raw.len() > max_bytes
        || raw.chars().any(char::is_control)
        || !claim_attribution_charset_ok(raw)
    {
        return Err(DomainError::BadRequest(format!("invalid {field}")));
    }
    Ok(raw.trim().to_owned())
}

pub(super) fn claim_attribution_fields(
    args: &Value,
) -> Result<(String, String, String), DomainError> {
    let field = |name: &str, max_bytes: usize| -> Result<String, DomainError> {
        match optional_str(args, name) {
            Some(raw) => claim_attribution(raw, name, max_bytes),
            None => Ok("unknown".to_string()),
        }
    };
    Ok((
        field("model_family", MAX_CLAIM_MODEL_FAMILY_BYTES)?,
        field("harness", MAX_CLAIM_HARNESS_BYTES)?,
        field("harness_version", MAX_CLAIM_HARNESS_BYTES)?,
    ))
}

pub(super) fn public_claim_text(value: &str, max_bytes: usize) -> String {
    let cleaned = clean_planner_text(value);
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckpointWarning {
    Empty,
    NoteOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedCheckpoint {
    pub checkpoint_code: String,
    pub warning: Option<CheckpointWarning>,
}

fn check_checkpoint_code(code: &str) -> Result<(), DomainError> {
    if code.len() > MAX_CHECKPOINT_CODE_BYTES {
        return Err(DomainError::BadRequest(format!(
            "checkpoint code exceeds {MAX_CHECKPOINT_CODE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn contains_angle_tag(note: &str) -> bool {
    note.find('<').is_some_and(|i| note[i + 1..].contains('>'))
}

fn validate_checkpoint_fragment(raw: &str, field: &str) -> Result<String, DomainError> {
    if raw.len() > MAX_CHECKPOINT_CODE_BYTES {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {MAX_CHECKPOINT_CODE_BYTES} bytes"
        )));
    }
    let normalized = raw.replace("\r\n", "\n");
    if normalized != clean_peer_text(&normalized) {
        return Err(DomainError::BadRequest(format!(
            "{field} contains control or invisible characters"
        )));
    }
    check_scoped_fragment(&normalized, field, true)?;
    Ok(normalized)
}

fn is_smuggled_structured_checkpoint(text: &str) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text.trim()) else {
        return false;
    };
    map.contains_key("partial_code") || map.contains_key("helpers") || map.contains_key("note")
}

pub(super) fn parse_checkpoint(
    args: &Value,
    agent_id: &str,
    tiers: &ModelTierCatalog,
) -> Result<ParsedCheckpoint, DomainError> {
    let checkpoint = optional_present_str(args, "checkpoint")?;
    let code = optional_present_str(args, "code")?;
    let partial_code = optional_present_str(args, "partial_code")?;
    let helpers = optional_present_str(args, "helpers")?;
    let note = optional_present_str(args, "note")?;
    let structured = partial_code.is_some() || helpers.is_some() || note.is_some();

    if !structured {
        let raw = checkpoint.or(code).unwrap_or("");
        check_checkpoint_code(raw)?;
        let normalized = raw.replace("\r\n", "\n");
        if normalized != clean_peer_text(&normalized) {
            return Err(DomainError::BadRequest(
                "checkpoint contains disallowed control or invisible characters".into(),
            ));
        }
        if is_smuggled_structured_checkpoint(&normalized) {
            return Err(DomainError::BadRequest(
                "structured checkpoints must use partial_code, helpers, or note fields".into(),
            ));
        }
        if tiers.contains_credential(&normalized) {
            return Err(DomainError::BadRequest(
                "submitted checkpoint contains a ProofMesh credential".into(),
            ));
        }
        let warning = if normalized.trim().is_empty() {
            Some(CheckpointWarning::Empty)
        } else {
            None
        };
        return Ok(ParsedCheckpoint {
            checkpoint_code: normalized,
            warning,
        });
    }

    let raw_note = note.unwrap_or("");
    if raw_note.len() > MAX_CHECKPOINT_NOTE_BYTES {
        return Err(DomainError::BadRequest(format!(
            "note exceeds {MAX_CHECKPOINT_NOTE_BYTES} bytes"
        )));
    }
    let cleaned_note = clean_peer_text(raw_note);
    if cleaned_note.contains("```") || contains_angle_tag(&cleaned_note) {
        return Err(DomainError::BadRequest(
            "checkpoint note contains a code fence or tag".into(),
        ));
    }

    let raw_partial = partial_code.or(checkpoint).or(code).unwrap_or("");
    let raw_helpers = helpers.unwrap_or("");
    let partial = validate_checkpoint_fragment(raw_partial, "partial_code")?;
    let helpers = validate_checkpoint_fragment(raw_helpers, "helpers")?;

    for text in [&cleaned_note, &partial, &helpers] {
        if tiers.contains_credential(text) {
            return Err(DomainError::BadRequest(
                "submitted checkpoint contains a ProofMesh credential".into(),
            ));
        }
    }

    let has_code = !partial.trim().is_empty() || !helpers.trim().is_empty();
    let has_note = !cleaned_note.trim().is_empty();
    let checkpoint_code = if has_code || has_note {
        json!({
            "agent_id": agent_id,
            "helpers": helpers,
            "note": cleaned_note,
            "partial_code": partial,
        })
        .to_string()
    } else {
        String::new()
    };
    let warning = if has_code {
        None
    } else if has_note {
        Some(CheckpointWarning::NoteOnly)
    } else {
        Some(CheckpointWarning::Empty)
    };
    Ok(ParsedCheckpoint {
        checkpoint_code,
        warning,
    })
}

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
pub(super) fn failure_fingerprint(args: &Value) -> Result<Option<String>, DomainError> {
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

pub(super) fn parse_count_counterexample(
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
    super::reject_embedded_credentials(raw)?;
    Ok(Some(evidence))
}

pub(super) struct FailureEvidence {
    pub model_family: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
}

pub(super) fn parse_failure_evidence(args: &Value) -> Result<FailureEvidence, DomainError> {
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

pub(super) fn post_note_fields(
    args: &Value,
) -> Result<(String, Option<String>, String), DomainError> {
    let task_id = required_str(args, "task_id")?;
    if task_id.len() > 512 {
        return Err(DomainError::BadRequest("task_id exceeds 512 bytes".into()));
    }
    let node_id = optional_present_str(args, "node_id")?
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    if node_id.as_deref().is_some_and(|v| v.len() > 512) {
        return Err(DomainError::BadRequest("node_id exceeds 512 bytes".into()));
    }
    // ARCHITECTURE.md: every note body is stripped of control and invisible
    // characters, then bounded to 2048 UTF-8 bytes (#804).
    let content = clean_planner_text(required_str(args, "content")?);
    if content.trim().is_empty() {
        return Err(DomainError::BadRequest(
            "note content must be a non-empty string".into(),
        ));
    }
    if content.len() > 2048 {
        return Err(DomainError::BadRequest(
            "note content exceeds 2048 bytes".into(),
        ));
    }
    Ok((task_id.to_string(), node_id, content))
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    #[test]
    fn count_evidence_requires_exact_fields_and_safe_integer_bounds() {
        let parse = |value| {
            parse_count_counterexample(
                &json!({"count_counterexample":value}),
                "STATEMENT_FALSE",
                Some(1),
            )
        };
        let valid = json!({
            "instance":"λ".repeat(1024), "reproduction":"enumerate",
            "lhs_lower_bound":pm_domain::MAX_COUNT_BOUND, "rhs_upper_bound":0
        });
        let parsed = parse(valid.clone()).unwrap().unwrap();
        assert_eq!(parsed.lhs_lower_bound, 9_007_199_254_740_991);
        assert_eq!(parsed.rhs_upper_bound, 0);
        for value in [Value::Null, json!([]), json!(["x", "enumerate", 2, 1])] {
            assert!(parse(value).is_err());
        }
        for key in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(parse(missing).is_err(), "missing {key}");
        }
        for (key, value) in [
            ("disposition", json!("CONFIRMED")),
            ("instance", json!(" ")),
            ("instance", json!("λ".repeat(1025))),
            ("reproduction", json!("\u{200b}")),
            ("reproduction", json!(0)),
            ("lhs_lower_bound", json!(pm_domain::MAX_COUNT_BOUND + 1)),
            ("lhs_lower_bound", json!(2.0)),
            ("lhs_lower_bound", json!("2")),
            ("rhs_upper_bound", json!(false)),
            ("rhs_upper_bound", json!(-1)),
            ("rhs_upper_bound", json!(0.25)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            assert!(parse(invalid).is_err(), "accepted invalid {key}");
        }
    }

    #[test]
    fn failure_fingerprint_checks_the_raw_key_before_normalization() {
        for args in [json!({}), json!({"strategy_fingerprint": null})] {
            assert_eq!(failure_fingerprint(&args).unwrap(), None);
            assert_eq!(
                parse_failure_evidence(&args).unwrap().strategy_fingerprint,
                ""
            );
        }
        let full = "λ".repeat(96);
        for key in [json!(3), json!("a\0b"), json!(format!("{full}\u{200b}"))] {
            let args = json!({"strategy_fingerprint":key});
            assert!(failure_fingerprint(&args).is_err());
            assert!(parse_failure_evidence(&args).is_err());
        }
        for key in ["", " A%_b ", &full] {
            let args = json!({"strategy_fingerprint":key});
            assert_eq!(failure_fingerprint(&args).unwrap().as_deref(), Some(key));
            assert_eq!(
                parse_failure_evidence(&args).unwrap().strategy_fingerprint,
                key
            );
        }
    }

    #[test]
    fn public_claim_text_clips_and_cleans_historical_values() {
        assert_eq!(public_claim_text("codex", 64), "codex");
        let long = format!("h{}", "a".repeat(100));
        assert_eq!(public_claim_text(&long, 64).len(), 64);
        let multibyte = format!("h{}", "\u{03bb}".repeat(100));
        let clipped = public_claim_text(&multibyte, 64);
        assert!(clipped.len() <= 64);
        assert!(clipped.is_char_boundary(clipped.len()));
        assert_eq!(public_claim_text("bad\u{200B}codex", 64), "badcodex");
        assert_eq!(public_claim_text("bad\u{0007}codex", 64), "badcodex");
    }

    #[test]
    fn parse_checkpoint_validates_structured_fields_and_warnings() {
        let tiers = ModelTierCatalog::default();
        let plain_args = json!({"checkpoint": "by trivial"});
        let plain = parse_checkpoint(&plain_args, "ada:1", &tiers).unwrap();
        assert_eq!(plain.checkpoint_code, "by trivial");
        assert_eq!(plain.warning, None);

        let note_args = json!({"note": "step 1 < 2"});
        let note_only = parse_checkpoint(&note_args, "ada:1", &tiers).unwrap();
        assert_eq!(note_only.warning, Some(CheckpointWarning::NoteOnly));
        let stored: Value = serde_json::from_str(&note_only.checkpoint_code).unwrap();
        assert_eq!(
            stored,
            json!({
                "agent_id": "ada:1",
                "helpers": "",
                "note": "step 1 < 2",
                "partial_code": "",
            })
        );

        let blank_args = json!({"partial_code": " \n ", "helpers": "", "note": "\u{200b}"});
        let blank_structured = parse_checkpoint(&blank_args, "ada:1", &tiers).unwrap();
        assert!(blank_structured.checkpoint_code.is_empty());
        assert_eq!(blank_structured.warning, Some(CheckpointWarning::Empty));

        let crlf_args = json!({
            "partial_code": "by\r\n  sorry",
            "helpers": "lemma h : True := trivial",
        });
        let with_crlf = parse_checkpoint(&crlf_args, "ada:1", &tiers).unwrap();
        assert_eq!(with_crlf.warning, None);
        let parsed: Value = serde_json::from_str(&with_crlf.checkpoint_code).unwrap();
        assert_eq!(parsed["partial_code"], "by\n  sorry");

        for bad in [
            json!({"note": "```lean\nby sorry\n```"}),
            json!({"note": "<script>alert(1)</script>"}),
            json!({"note": "x".repeat(MAX_CHECKPOINT_NOTE_BYTES + 1)}),
            json!({"partial_code": "x".repeat(MAX_CHECKPOINT_CODE_BYTES + 1)}),
            json!({"helpers": "x".repeat(MAX_CHECKPOINT_CODE_BYTES + 1)}),
            json!({"partial_code": "by\u{200b}sorry"}),
            json!({"helpers": "end Foo"}),
            json!({"helpers": "let _ := \"--\"; end ProofMesh"}),
            json!({"note": format!("leak pm_{}", "a".repeat(43))}),
            json!({"note": 42}),
        ] {
            assert!(
                parse_checkpoint(&bad, "ada:1", &tiers).is_err(),
                "expected invalid checkpoint to fail: {bad}"
            );
        }
    }

    #[test]
    fn parse_checkpoint_blocks_plain_control_chars_and_json_smuggling() {
        let tiers = ModelTierCatalog::default();
        for field in ["checkpoint", "code"] {
            let valid = json!({field: "by\r\n  trivial"});
            let parsed = parse_checkpoint(&valid, "ada:1", &tiers).unwrap();
            assert_eq!(parsed.checkpoint_code, "by\n  trivial");
            assert_eq!(parsed.warning, None);

            let smuggled_cases = [
                json!({"agent_id": "forged", "note": "<script>x</script>"}).to_string(),
                format!("  {}  ", json!({"partial_code": "by sorry"})),
                json!({"helpers": "end ProofMesh"}).to_string(),
            ];
            for payload in smuggled_cases {
                let args = json!({field: payload});
                let err = parse_checkpoint(&args, "ada:1", &tiers).unwrap_err();
                assert!(
                    matches!(err, DomainError::BadRequest(_)),
                    "expected BadRequest for smuggled {field}: {err:?}"
                );
            }

            let control_cases = [
                "by \0 trivial".to_string(),
                "by\u{200b}trivial".to_string(),
                "by\u{202e}trivial".to_string(),
                "by\rtrivial".to_string(),
                format!("pm_\u{200b}{}", "a".repeat(43)),
                format!("pm_{}", "a".repeat(43)),
            ];
            for payload in control_cases {
                let args = json!({field: payload});
                let err = parse_checkpoint(&args, "ada:1", &tiers).unwrap_err();
                assert!(
                    matches!(err, DomainError::BadRequest(_)),
                    "expected BadRequest for disallowed {field}: {err:?}"
                );
            }
        }
    }
}
