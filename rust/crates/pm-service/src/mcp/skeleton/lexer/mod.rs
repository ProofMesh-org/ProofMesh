mod interpolation;
mod literals;
mod scanner;

use super::is_ident_continue;
use pm_domain::DomainError;
pub(super) use scanner::scan_lean_source;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeanScanError {
    UnbalancedComment,
    UnclosedString,
    UnclosedQuotedIdent,
    ForbiddenAmbiguousInterpolation,
}

impl LeanScanError {
    pub(super) fn into_skeleton_error(self) -> DomainError {
        match self {
            Self::UnbalancedComment => {
                DomainError::BadRequest("unbalanced comment in skeleton".into())
            }
            Self::UnclosedString => {
                DomainError::BadRequest("unclosed string literal in skeleton".into())
            }
            Self::UnclosedQuotedIdent => {
                DomainError::BadRequest("unclosed quoted identifier in skeleton".into())
            }
            Self::ForbiddenAmbiguousInterpolation => DomainError::BadRequest(
                "ambiguous backtracking interpolated string is forbidden in skeleton".into(),
            ),
        }
    }

    pub(super) fn into_fragment_error(self, name: &str) -> DomainError {
        match self {
            Self::UnbalancedComment => {
                DomainError::BadRequest(format!("{name}: unbalanced comment in fragment"))
            }
            Self::UnclosedString => {
                DomainError::BadRequest(format!("{name}: unclosed string literal in fragment"))
            }
            Self::UnclosedQuotedIdent => {
                DomainError::BadRequest(format!("{name}: unclosed quoted identifier in fragment"))
            }
            Self::ForbiddenAmbiguousInterpolation => DomainError::BadRequest(format!(
                "{name}: ambiguous backtracking interpolated string is forbidden in fragment"
            )),
        }
    }
}

/// Mask Lean `-- ...` line comments and nested `/- ... -/` block comments with ASCII spaces,
/// preserving exact UTF-8 byte offsets, newlines, and string/char/guillemet literals.
pub fn visible_lean_source(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, false, false).map_err(LeanScanError::into_skeleton_error)
}

/// Mask Lean comments and string/raw-string/char literal interiors while preserving
/// exact UTF-8 byte offsets (used by `expand_skeleton` and `contains_placeholder_token`).
pub(super) fn mask_lean_comments_and_strings_bytes(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, true, false).map_err(LeanScanError::into_skeleton_error)
}

/// Mask Lean comments (`-- ...`, nested `/- ... -/`) AND string/raw-string/char literal
/// interiors with 1 ASCII space per Unicode scalar character (preserving `\n` and exact
/// Lean 4 character column offsets) for static-guard analysis.
pub fn mask_lean_comments_and_strings(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, true, true).map_err(LeanScanError::into_skeleton_error)
}

/// Detect unregistered placeholder tokens (`sorry`, `admit`, `sorryAx`) outside
/// Lean comments and string/char literals, while also checking guillemet-quoted
/// identifiers (`«sorry»`, `«admit»`, `«sorryAx»`).
pub fn contains_placeholder_token(source: &str) -> Result<bool, DomainError> {
    let masked = mask_lean_comments_and_strings_bytes(source)?;
    let mut pos = 0;
    while pos < masked.len() {
        let rest = &masked[pos..];
        if let Some(after_open) = rest.strip_prefix('«') {
            let Some(rel_close) = after_open.find('»') else {
                return Err(DomainError::BadRequest(
                    "unclosed quoted identifier in skeleton".into(),
                ));
            };
            let quoted = &after_open[..rel_close];
            if matches!(quoted, "sorry" | "admit" | "sorryAx") {
                return Ok(true);
            }
            pos += '«'.len_utf8() + rel_close + '»'.len_utf8();
            continue;
        }
        let next_guil = rest.find('«').unwrap_or(rest.len());
        let chunk = &rest[..next_guil];
        if chunk
            .split(|c: char| !is_ident_continue(c))
            .any(|tok| matches!(tok, "sorry" | "admit" | "sorryAx"))
        {
            return Ok(true);
        }
        pos += next_guil;
    }
    Ok(false)
}
