//! Pure-Rust Lean `have`-hole skeleton expander aligned with `proofmesh/skeleton.py`.
//!
//! Extracts 1..=8 named `have <name> : <prop> := [by] sorry` holes into closed
//! `ChildNodeSpec` definitions and rewrites only each hole's `sorry` placeholder
//! into `[exact ]<child_node_id>`, preserving comments and layout.

use pm_domain::{ChildNodeSpec, DomainError};
use std::collections::BTreeSet;

mod expansion;
mod holes;
mod lexer;
mod scope;
#[cfg(test)]
mod tests;

pub use expansion::expand_skeleton;
pub use lexer::{contains_placeholder_token, mask_lean_comments_and_strings, visible_lean_source};
pub(crate) use scope::visible_token_texts;
pub use scope::{
    check_multi_file_fragment, check_pmev_single_file_fragment, check_scoped_fragment,
};

pub(super) const MAX_SKELETON_BYTES: usize = 256 * 1024;
pub(super) const MAX_PROOF_BYTES: usize = 2 * 1024 * 1024;

pub(super) const DECL_KEYWORDS: &[&str] = &[
    "def",
    "abbrev",
    "theorem",
    "lemma",
    "instance",
    "structure",
    "inductive",
    "class",
    "open",
    "export",
    "protected",
    "mutual",
    "private",
    "scoped",
    "local",
    "noncomputable",
    "namespace",
    "section",
    "end",
    "example",
    "deriving",
    "universe",
];

pub(super) const MAX_SCOPE_FRAMES: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedSkeleton {
    pub children: Vec<ChildNodeSpec>,
    pub glue: String,
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '!' | '?')
}

fn is_ident_boundary_char(ch: char) -> bool {
    is_ident_continue(ch) || ch == '.'
}

fn contains_ident_token(text: &str, token: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(token) {
        let abs = pos + rel;
        if match_keyword_at(text, abs, token) {
            return true;
        }
        pos = abs + token.len();
    }
    false
}

fn match_keyword_at(text: &str, pos: usize, kw: &str) -> bool {
    if !text[pos..].starts_with(kw) {
        return false;
    }
    if text[..pos]
        .chars()
        .next_back()
        .is_some_and(is_ident_boundary_char)
    {
        return false;
    }
    if text[pos + kw.len()..]
        .chars()
        .next()
        .is_some_and(is_ident_boundary_char)
    {
        return false;
    }
    true
}

/// Lean 4 `FileMap.toPosition` counts every Unicode scalar value — including
/// `\t` — as exactly 1 column (never 8-column tab stops).
fn lean_column_width(s: &str) -> usize {
    s.chars().count()
}

fn line_indent_at(text: &str, pos: usize) -> usize {
    let line_start = text[..pos].rfind('\n').map_or(0, |idx| idx + 1);
    lean_column_width(&text[line_start..pos])
}

/// Reject Lean attributes (such as `@[simp]` or `@[inline]`) on newly submitted
/// child propositions without mutating stored `ctx.statement`/`dep.statement`
/// (`NB-J2-01`).
pub fn check_child_statement_attributes(stmt: &str, label: &str) -> Result<(), DomainError> {
    if stmt.contains("@[") {
        return Err(DomainError::BadRequest(format!(
            "{label} cannot contain Lean attributes (`@[...]`); move attributes into helpers or proof body"
        )));
    }
    Ok(())
}

/// Validate and deduplicate Lean module names strictly matching
/// `^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*$` (`proofmesh/service.py::module_names`).
pub fn validate_module_names(values: &[String]) -> Result<Vec<String>, DomainError> {
    let mut unique = BTreeSet::new();
    for raw in values {
        if raw.is_empty()
            || !raw.split('.').all(|seg| {
                let mut chars = seg.chars();
                chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        {
            return Err(DomainError::BadRequest("invalid imports".into()));
        }
        unique.insert(raw.clone());
    }
    Ok(unique.into_iter().collect())
}
