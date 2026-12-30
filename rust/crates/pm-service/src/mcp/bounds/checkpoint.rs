use super::{
    CheckpointWarning, ParsedCheckpoint, MAX_CHECKPOINT_CODE_BYTES, MAX_CHECKPOINT_NOTE_BYTES,
};
use crate::live::ModelTierCatalog;
use crate::mcp::{check_scoped_fragment, clean_peer_text, optional_present_str};
use pm_domain::DomainError;
use serde_json::{json, Value};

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

pub(in crate::mcp) fn parse_checkpoint(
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
