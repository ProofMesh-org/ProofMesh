//! Account, Prover instance, Personal Access Token (`pmt_`), 3-tier role,
//! admin control, and schema migration domain types.
//!
//! Strictly I/O-free and framework-free.

mod github;
mod migrations;
mod notices;
mod prover;
mod roles;
mod tokens;

pub use github::*;
pub use migrations::*;
pub use notices::*;
pub use prover::*;
pub use roles::*;
pub use tokens::*;

use crate::DomainError;

/// Validate `member_id`: `^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$` (ASCII, trimmed).
pub fn validate_member_id(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(DomainError::BadRequest(
            "invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)"
                .into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Strip Cc control characters (keeping newlines/tabs) plus invisible bidi/zero-width/tag format characters (#410).
pub fn clean_peer_text(value: &str) -> String {
    value
        .chars()
        .filter(|&c| {
            c == '\n' || c == '\t' || !c.is_control() && !crate::is_unsafe_invisible_char(c)
        })
        .collect()
}

#[cfg(test)]
mod tests;
