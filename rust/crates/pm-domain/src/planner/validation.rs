use crate::DomainError;
use std::collections::BTreeSet;

pub const DISPATCH_PAUSE_CATEGORIES: &[&str] = &[
    "MANUAL",
    "HARD_WALL",
    "DUPLICATE_LEMMA",
    "COMPUTE_WALL",
    "MISSING_IMPORT",
];

pub const NODE_DIFFICULTIES: &[&str] = &["hard", "normal", "chore"];
pub const MODEL_TIERS: &[&str] = &["S", "A", "B", "C"];

// ---------------------------------------------------------------------------
// Pure validators (MSRV 1.80 compatible)
// ---------------------------------------------------------------------------

pub fn validate_task_priority(priority: i32) -> Result<i32, DomainError> {
    if !(1..=100).contains(&priority) {
        return Err(DomainError::BadRequest(
            "priority must be an integer from 1 to 100".into(),
        ));
    }
    Ok(priority)
}

pub fn validate_node_difficulty(difficulty: &str) -> Result<String, DomainError> {
    if !NODE_DIFFICULTIES.contains(&difficulty) {
        return Err(DomainError::BadRequest("invalid difficulty".into()));
    }
    Ok(difficulty.to_string())
}

pub fn validate_model_tier(field: &str, tier: Option<&str>) -> Result<Option<String>, DomainError> {
    match tier {
        None | Some("") => Ok(None),
        Some(t) if MODEL_TIERS.contains(&t) => Ok(Some(t.to_string())),
        Some(_) => Err(DomainError::BadRequest(format!("invalid {field}"))),
    }
}

pub fn validate_pause_category(category: &str) -> Result<String, DomainError> {
    if !DISPATCH_PAUSE_CATEGORIES.contains(&category) {
        return Err(DomainError::BadRequest("unknown pause category".into()));
    }
    Ok(category.to_string())
}

/// Validate a Lean import module name (`Mathlib`, `Conjectures.Area.Name`, etc.).
pub fn validate_import_module(name: &str) -> Result<String, DomainError> {
    let parts: Vec<&str> = name.split('.').collect();
    let valid = !parts.is_empty()
        && name.len() <= 256
        && parts.iter().all(|seg| {
            let b = seg.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphabetic()
                && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        });
    if !valid {
        return Err(DomainError::BadRequest(format!(
            "invalid Lean module import: {name}"
        )));
    }
    Ok(name.to_string())
}

/// Validate supported verifier backend (`lean` or `mock`).
pub fn validate_task_backend(backend: &str) -> Result<String, DomainError> {
    let normalized = if backend.is_empty() { "lean" } else { backend };
    if !matches!(normalized, "lean" | "mock") {
        return Err(DomainError::BadRequest(format!(
            "unsupported backend: {normalized}"
        )));
    }
    Ok(normalized.to_string())
}

/// Validate a ProofMesh Lean module name (`Conjectures.Area.Name`).
pub fn validate_module_name(name: &str) -> Result<String, DomainError> {
    let parts: Vec<&str> = name.split('.').collect();
    let valid = parts.len() >= 2
        && parts.iter().all(|seg| {
            let b = seg.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphabetic()
                && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        });
    if !valid {
        return Err(DomainError::BadRequest(
            "expected Conjectures.Area.Name".into(),
        ));
    }
    Ok(name.to_string())
}

/// Validate an ASCII member/planner identifier (`1..=32` chars).
pub fn validate_planner_member_id(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    let valid = !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    if !valid {
        return Err(DomainError::BadRequest(
            "invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)"
                .into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validate a node/task identifier (non-empty ASCII `1..=128` chars, no whitespace/control).
pub fn validate_entity_id(field: &str, raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    let valid = !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':'));
    if !valid {
        return Err(DomainError::BadRequest(format!("invalid {field}")));
    }
    Ok(trimmed.to_string())
}

/// Strip Cc control characters (keeping newlines/tabs) plus invisible bidi/zero-width/tag format characters (#410).
pub fn clean_planner_text(value: &str) -> String {
    value
        .chars()
        .filter(|&c| {
            c == '\n' || c == '\t' || !c.is_control() && !crate::is_unsafe_invisible_char(c)
        })
        .collect()
}

/// Deduplicate and normalize task tags (`<= 16` tags, `<= 64` bytes each).
pub fn compute_updated_task_tags(
    current_tags: &[String],
    new_tags: Option<&[String]>,
) -> Result<Vec<String>, DomainError> {
    let source = new_tags.unwrap_or(current_tags);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in source {
        let tag = raw.trim();
        if tag.is_empty() {
            continue;
        }
        if tag.len() > 64 {
            return Err(DomainError::BadRequest(
                "invalid tag (maximum 64 bytes)".into(),
            ));
        }
        if seen.insert(tag.to_string()) {
            out.push(tag.to_string());
        }
    }
    if out.len() > 16 {
        return Err(DomainError::BadRequest("at most 16 tags allowed".into()));
    }
    Ok(out)
}
